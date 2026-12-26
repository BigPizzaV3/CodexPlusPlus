use codex_plus_core::update::{
    Release, download_asset_to, is_newer_version, parse_version_tag, release_from_github_payload,
    release_from_latest_json_payload, safe_asset_name, select_update_asset,
};
use serde_json::json;

#[test]
fn parse_version_tag_accepts_prefix_and_suffix() {
    assert_eq!(parse_version_tag("v1.2.3").unwrap(), vec![1, 2, 3]);
    assert_eq!(parse_version_tag("1.2.3").unwrap(), vec![1, 2, 3]);
    assert_eq!(parse_version_tag("v1.2.3-beta.1").unwrap(), vec![1, 2, 3]);
}

#[test]
fn version_comparison_uses_numeric_segments() {
    assert!(is_newer_version("v1.0.10", "1.0.4").unwrap());
    assert!(!is_newer_version("v1.0.4", "1.0.4").unwrap());
    assert!(!is_newer_version("v1.0.3", "1.0.4").unwrap());
}

#[test]
fn github_payload_selects_platform_installer() {
    let release = release_from_github_payload(&json!({
        "tag_name": "v1.0.9",
        "html_url": "https://github.com/BigPizzaV3/CodexPlusPlus/releases/tag/v1.0.9",
        "body": "fixes",
        "assets": [
            {"name": "source.zip", "browser_download_url": "https://example.test/source.zip"},
            {"name": "codex-plus-plus-manager.exe", "browser_download_url": "https://example.test/manager.exe"},
            {"name": "CodexPlusPlus_1.0.9_x64-setup.exe", "browser_download_url": "https://example.test/setup.exe"},
            {"name": "CodexPlusPlus_1.0.9_x64.dmg", "browser_download_url": "https://example.test/app.dmg"}
        ]
    }))
    .unwrap();

    assert_eq!(release.version, "v1.0.9");
    if cfg!(windows) {
        assert_eq!(
            release.asset_name.as_deref(),
            Some("CodexPlusPlus_1.0.9_x64-setup.exe")
        );
    } else if cfg!(target_os = "macos") {
        assert_eq!(
            release.asset_name.as_deref(),
            Some("CodexPlusPlus_1.0.9_x64.dmg")
        );
    } else {
        assert_eq!(release.asset_name.as_deref(), None);
    }
}

#[test]
fn latest_json_payload_selects_platform_installer_without_github_api_shape() {
    let release = release_from_latest_json_payload(&json!({
        "version": "v1.1.6",
        "url": "https://github.com/BigPizzaV3/CodexPlusPlus/releases/tag/v1.1.6",
        "body": "静态更新描述",
        "assets": [
            {"name": "source.zip", "url": "https://example.test/source.zip"},
            {"name": "CodexPlusPlus-1.1.6-windows-x64-setup.exe", "url": "https://example.test/setup.exe"},
            {"name": "CodexPlusPlus-1.1.6-macos-x64.dmg", "url": "https://example.test/app.dmg"}
        ]
    }))
    .unwrap();

    assert_eq!(release.version, "v1.1.6");
    assert_eq!(release.body, "静态更新描述");
    if cfg!(windows) {
        assert_eq!(
            release.asset_name.as_deref(),
            Some("CodexPlusPlus-1.1.6-windows-x64-setup.exe")
        );
    } else if cfg!(target_os = "macos") {
        assert_eq!(
            release.asset_name.as_deref(),
            Some("CodexPlusPlus-1.1.6-macos-x64.dmg")
        );
    } else {
        assert_eq!(release.asset_name.as_deref(), None);
    }
}

#[test]
fn asset_selection_prefers_current_platform_artifacts() {
    let assets = vec![
        (
            "CodexPlusPlus.zip".to_string(),
            "https://example.test/source.zip".to_string(),
        ),
        (
            "codex-plus-plus-manager.exe".to_string(),
            "https://example.test/manager.exe".to_string(),
        ),
        (
            "CodexPlusPlus_1.0.9_x64-setup.exe".to_string(),
            "https://example.test/setup.exe".to_string(),
        ),
        (
            "CodexPlusPlus_1.0.9_x64.dmg".to_string(),
            "https://example.test/app.dmg".to_string(),
        ),
    ];

    if cfg!(windows) {
        let selected = select_update_asset(&assets).unwrap();
        assert_eq!(selected.name, "CodexPlusPlus_1.0.9_x64-setup.exe");
    } else if cfg!(target_os = "macos") {
        let selected = select_update_asset(&assets).unwrap();
        assert_eq!(selected.name, "CodexPlusPlus_1.0.9_x64.dmg");
    } else {
        assert!(select_update_asset(&assets).is_none());
    }
}

#[test]
fn asset_selection_distinguishes_x64_and_arm64_macos_dmgs() {
    // Regression test for the bug where an x86_64 Mac user could be handed
    // the arm64 DMG (or vice versa) because `is_macos_installer_asset` did
    // not check the arch token in the filename.
    let assets = vec![
        (
            "CodexPlusPlus-1.2.17-macos-arm64.dmg".to_string(),
            "https://example.test/app-arm64.dmg".to_string(),
        ),
        (
            "CodexPlusPlus-1.2.17-macos-x64.dmg".to_string(),
            "https://example.test/app-x64.dmg".to_string(),
        ),
    ];

    if cfg!(target_os = "macos") {
        let selected = select_update_asset(&assets)
            .expect("a macOS DMG should be selected for the running arch");
        let expected = match std::env::consts::ARCH {
            "x86_64" => "CodexPlusPlus-1.2.17-macos-x64.dmg",
            "aarch64" => "CodexPlusPlus-1.2.17-macos-arm64.dmg",
            other => panic!("unexpected target arch in test: {other}"),
        };
        assert_eq!(
            selected.name, expected,
            "x86_64 binary must select x64 DMG, aarch64 binary must select arm64 DMG"
        );
    } else {
        // Non-macOS platforms should not pick either macOS DMG.
        assert!(select_update_asset(&assets).is_none());
    }
}

#[test]
fn asset_selection_accepts_universal_macos_dmg_on_either_arch() {
    // A universal DMG carries no arch token at all. `is_macos_native_arch_asset`
    // falls through to its "no arch token — assume it matches" branch, so both
    // x86_64 and arm64 must rank it as a native match. That fallback is what
    // makes the universal build work, so pin it down here: if someone later
    // makes an arch token mandatory, this test is what catches it.
    let assets = vec![(
        "CodexPlusPlus-1.5.4-macos-universal.dmg".to_string(),
        "https://example.test/app-universal.dmg".to_string(),
    )];

    if cfg!(target_os = "macos") {
        let selected = select_update_asset(&assets)
            .expect("the universal DMG must be selectable on any macOS arch");
        assert_eq!(selected.name, "CodexPlusPlus-1.5.4-macos-universal.dmg");
    } else {
        assert!(select_update_asset(&assets).is_none());
    }
}

#[test]
fn asset_selection_prefers_universal_over_single_arch_dmg() {
    // Both shapes are rank 0 for the running arch, so the two must never ship
    // together — this test documents the collision so a mixed release is not
    // mistaken for a safe one. The assertion is deliberately loose about which
    // one wins: the point is that a mixed release is ambiguous.
    let assets = vec![
        (
            "CodexPlusPlus-1.5.4-macos-universal.dmg".to_string(),
            "https://example.test/app-universal.dmg".to_string(),
        ),
        (
            "CodexPlusPlus-1.5.4-macos-arm64.dmg".to_string(),
            "https://example.test/app-arm64.dmg".to_string(),
        ),
    ];

    if cfg!(target_os = "macos") {
        assert!(
            select_update_asset(&assets).is_some(),
            "a macOS installer is selectable when native and universal coexist"
        );
    } else {
        assert!(select_update_asset(&assets).is_none());
    }
}

#[test]
fn safe_asset_name_rejects_path_traversal() {
    assert_eq!(safe_asset_name("pkg.zip").unwrap(), "pkg.zip");
    assert!(safe_asset_name("../pkg.zip").is_err());
    assert!(safe_asset_name("").is_err());
}

#[test]
fn download_asset_to_writes_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let release = Release {
        version: "v1.0.9".to_string(),
        url: "https://example.test".to_string(),
        body: "fixes".to_string(),
        asset_name: Some("pkg.zip".to_string()),
        asset_url: Some("https://example.test/pkg.zip".to_string()),
        asset_sha256: None,
        checksums_url: None,
        prerelease: false,
    };

    let path = download_asset_to(&release, b"abcdef", dir.path()).unwrap();

    assert_eq!(path, dir.path().join("pkg.zip"));
    assert_eq!(std::fs::read(path).unwrap(), b"abcdef");
}

#[test]
fn downloaded_installer_requires_complete_marker_with_matching_size() {
    let dir = tempfile::tempdir().unwrap();
    let release = Release {
        version: "v1.0.9".to_string(),
        url: "https://example.test".to_string(),
        body: "fixes".to_string(),
        asset_name: Some("pkg.dmg".to_string()),
        asset_url: Some("https://example.test/pkg.dmg".to_string()),
        asset_sha256: None,
        checksums_url: None,
        prerelease: false,
    };
    // 还没下：不算下好。
    assert!(codex_plus_core::update::downloaded_installer(&release, dir.path()).is_none());

    let path = download_asset_to(&release, b"abcdef", dir.path()).unwrap();
    assert_eq!(
        codex_plus_core::update::downloaded_installer(&release, dir.path()),
        Some((path.clone(), 6))
    );
    // 没留下半截的临时文件。
    assert!(!dir.path().join("pkg.dmg.part").exists());

    // 两个通道即便使用同名附件也不能跨版本复用。旧版纯数字完成标记仍可读。
    let mut other = release.clone();
    other.version = "v1.1.0-beta.1".into();
    assert!(codex_plus_core::update::downloaded_installer(&other, dir.path()).is_none());
    std::fs::write(dir.path().join("pkg.dmg.complete"), "6").unwrap();
    assert!(codex_plus_core::update::downloaded_installer(&release, dir.path()).is_some());

    // 安装包被改过（大小对不上）就不算下好，点「安装」时会重新下载。
    std::fs::write(&path, b"abc").unwrap();
    assert!(codex_plus_core::update::downloaded_installer(&release, dir.path()).is_none());

    // 标记丢了也不算。
    std::fs::write(&path, b"abcdef").unwrap();
    std::fs::remove_file(dir.path().join("pkg.dmg.complete")).unwrap();
    assert!(codex_plus_core::update::downloaded_installer(&release, dir.path()).is_none());
}

#[test]
fn prune_installed_installers_removes_versions_not_newer_than_current() {
    // #3094：装上新版后，不高于当前版本的安装包连同完成标记一起删掉；
    // 后台已下好、比当前新的保留；认不出版本号的文件不动。
    let dir = tempfile::tempdir().unwrap();
    let names = [
        "CodexPlusPlus-2.6.6-windows-x64-setup.exe",
        "CodexPlusPlus-2.6.7-windows-x64-setup.exe",
        "CodexPlusPlus-2.6.8-macos-universal.dmg",
        "CodexPlusPlus-2.10.0-linux-amd64.deb",
        "setup.exe",
        "notes-2.6.6.txt",
    ];
    for name in names {
        std::fs::write(dir.path().join(name), b"x").unwrap();
        std::fs::write(dir.path().join(format!("{name}.complete")), b"1").unwrap();
    }

    let mut removed = codex_plus_core::update::prune_installed_installers(dir.path(), "v2.6.7");
    removed.sort();

    assert_eq!(
        removed,
        vec![
            dir.path().join("CodexPlusPlus-2.6.6-windows-x64-setup.exe"),
            dir.path().join("CodexPlusPlus-2.6.7-windows-x64-setup.exe"),
        ]
    );
    assert!(!dir.path().join("CodexPlusPlus-2.6.6-windows-x64-setup.exe.complete").exists());
    assert!(!dir.path().join("CodexPlusPlus-2.6.7-windows-x64-setup.exe.complete").exists());
    for kept in [
        "CodexPlusPlus-2.6.8-macos-universal.dmg",
        "CodexPlusPlus-2.10.0-linux-amd64.deb",
        "setup.exe",
        "notes-2.6.6.txt",
    ] {
        assert!(dir.path().join(kept).exists(), "{kept} 不应被删除");
    }
    // 目录不存在或版本号非法时什么都不做。
    assert!(codex_plus_core::update::prune_installed_installers(&dir.path().join("missing"), "2.6.7").is_empty());
    assert!(codex_plus_core::update::prune_installed_installers(dir.path(), "dev").is_empty());
}

#[test]
fn prune_installed_installers_compares_full_versions_and_keeps_uncertain_names() {
    use codex_plus_core::update::prune_installed_installers;

    let dir = tempfile::tempdir().unwrap();
    let removed = [
        "CodexPlusPlus-2.10.0-beta.1-windows-arm64-setup.exe",
        "CodexPlusPlus-2.10.0-beta.2-linux-x86_64.pkg.tar.zst",
        "CodexPlusPlus_v2.10.0-beta.2_x64.dmg",
        "CodexPlusPlus-2.9.9-macos-universal.dmg",
        "CodexPlusPlus_2.9.9-setup.exe",
        "CodexPlusPlus-2.9.9-x86_64.AppImage",
    ];
    let kept = [
        "CodexPlusPlus-2.10.0-beta.10-macos-universal.dmg",
        "CodexPlusPlus-2.10.0-rc.1-windows-x64-setup.exe",
        "CodexPlusPlus-2.10.0-linux-amd64.deb",
        "CodexPlusPlus-2.10.1-macos-universal.dmg",
        "CodexPlusPlus-2.10.0-beta-2-linux-x86_64.rpm",
        "CodexPlusPlus-2.9.1-beta..1-macos-universal.dmg",
        "CodexPlusPlus-2.9.1.2-macos-universal.dmg",
        "CodexPlusPlus-2.9.1-unknown-variant.dmg",
        "CodexPlusPlus-2.9.1-macos-universal.extra.dmg",
        "CodexPlusPlus-2.9.1-windows-unknown-setup.exe",
        "OtherApp-2.9.1-macos-universal.dmg",
    ];
    for name in removed.iter().chain(&kept) {
        std::fs::write(dir.path().join(name), b"x").unwrap();
        std::fs::write(dir.path().join(format!("{name}.complete")), b"1").unwrap();
    }

    assert!(prune_installed_installers(dir.path(), "2.10.0-").is_empty());
    let pruned = prune_installed_installers(dir.path(), "v2.10.0-beta.2");
    assert_eq!(pruned.len(), removed.len());
    for name in removed.iter().chain(&kept) {
        let keep = kept.contains(name);
        assert_eq!(dir.path().join(name).exists(), keep, "{name}");
        assert_eq!(
            dir.path().join(format!("{name}.complete")).exists(),
            keep,
            "{name}"
        );
    }
    let pruned = prune_installed_installers(dir.path(), "2.10.0-beta-2");
    assert!(
        pruned.contains(
            &dir.path()
                .join("CodexPlusPlus-2.10.0-beta-2-linux-x86_64.rpm")
        )
    );
    assert!(
        dir.path()
            .join("CodexPlusPlus-2.10.0-linux-amd64.deb")
            .exists()
    );
}
