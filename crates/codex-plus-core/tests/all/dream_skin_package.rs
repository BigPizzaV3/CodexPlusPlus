use std::io::{Cursor, Write};

use codex_plus_core::dream_skin_library::{
    DreamSkinThemeDraft, activate_dream_skin_theme_with_settings, load_stored_dream_skin_theme,
    prepare_dream_skin_activation, rename_dream_skin_theme_with_settings,
    save_dream_skin_theme_with_settings, save_validated_dream_skin_package,
};
use codex_plus_core::settings::SettingsStore;
use codex_plus_core::dream_skin_package::{
    DREAM_SKIN_PACKAGE_CLIENT_VERSION, compile_safe_css, validate_and_read_package,
};
use serde_json::json;
use sha2::{Digest, Sha256};

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn package_bytes(platform: &str, css: &[u8], image_hash: Option<String>) -> Vec<u8> {
    package_bytes_with_prefix(platform, css, image_hash, "")
}

fn package_bytes_with_prefix(
    platform: &str,
    css: &[u8],
    image_hash: Option<String>,
    prefix: &str,
) -> Vec<u8> {
    package_bytes_with_min_client_version(platform, css, image_hash, prefix, "0.0.0")
}

fn package_bytes_with_min_client_version(
    platform: &str,
    css: &[u8],
    image_hash: Option<String>,
    prefix: &str,
    min_client_version: &str,
) -> Vec<u8> {
    let theme = serde_json::to_vec(&json!({
        "schemaVersion": 1,
        "id": "community.theme",
        "name": "Community Theme",
        "image": "background.png",
        "appearance": "dark",
        "art": { "focusX": 0.5, "focusY": 0.5, "safeArea": "none", "taskMode": "ambient" },
        "colors": {
            "background": "#111111", "panel": "#222222", "panelAlt": "#333333",
            "accent": "#44AA88", "accentAlt": "#55BB99", "secondary": "#667788",
            "highlight": "#77CCAA", "text": "#F5F5F5", "muted": "#AAAAAA", "line": "#444444"
        }
    }))
    .unwrap();
    let image = include_bytes!("../../../../assets/inject/dream-skin-default.png");
    let manifest = serde_json::to_vec(&json!({
        "packageVersion": 1,
        "themeId": "community.theme",
        "version": "1.2.3",
        "skinApiVersion": 1,
        "minClientVersion": min_client_version,
        "platforms": [platform],
        "capabilities": ["background", "tokens", "safe-css"],
        "publisher": { "id": "tester", "displayName": "Tester" },
        "license": "MIT",
        "provenance": { "aiGenerated": false, "summary": "Test fixture" },
        "files": [
            { "path": "theme.json", "mediaType": "application/json", "bytes": theme.len(), "sha256": sha256(&theme) },
            { "path": "background.png", "mediaType": "image/png", "bytes": image.len(), "sha256": image_hash.unwrap_or_else(|| sha256(image)) },
            { "path": "theme.css", "mediaType": "text/css", "bytes": css.len(), "sha256": sha256(css) }
        ],
        "createdAt": "2026-08-10T00:00:00Z"
    }))
    .unwrap();

    let mut archive = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut archive);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in [
            ("manifest.json", manifest.as_slice()),
            ("theme.json", theme.as_slice()),
            ("theme.css", css),
            ("background.png", image.as_slice()),
        ] {
            writer
                .start_file(format!("{prefix}{name}"), options)
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
    }
    archive.into_inner()
}

#[test]
fn package_compatibility_uses_dream_skin_version_instead_of_product_version() {
    let css = br#"[data-ds-part="root"] { color: #ffffff; }"#;
    let supported = package_bytes_with_min_client_version(
        "macos",
        css,
        None,
        "",
        DREAM_SKIN_PACKAGE_CLIENT_VERSION,
    );
    assert!(validate_and_read_package(&supported, "macos").is_ok());

    // 上游 v1.5.21 的包能导入（#3050），再往上的未来引擎版本仍要拒绝。
    let v1_5_21 = package_bytes_with_min_client_version("macos", css, None, "", "1.5.21");
    assert!(validate_and_read_package(&v1_5_21, "macos").is_ok());

    for minimum in ["1.5.22", "26.805.11740"] {
        let bytes = package_bytes_with_min_client_version("macos", css, None, "", minimum);
        let error = validate_and_read_package(&bytes, "macos")
            .unwrap_err()
            .to_string();
        assert!(error.contains(minimum));
        assert!(error.contains(DREAM_SKIN_PACKAGE_CLIENT_VERSION));
        assert!(error.contains("Dream Skin 引擎版本"));
    }
}

#[test]
fn validates_real_dream_skin_package_shape() {
    let css = br#"[data-ds-part="root"] { color: var(--ds-theme-color-text); }"#;
    let package = validate_and_read_package(&package_bytes("macos", css, None), "macos").unwrap();

    assert_eq!(package.manifest.theme_id, "community.theme");
    assert_eq!(package.image_name, "background.png");
    assert_eq!(package.css.as_bytes(), css);
}

#[test]
fn validates_package_inside_one_top_level_directory() {
    let css = br#"[data-ds-part="root"] { color: var(--ds-theme-color-text); }"#;
    let package = validate_and_read_package(
        &package_bytes_with_prefix("macos", css, None, "studio-theme/"),
        "macos",
    )
    .unwrap();

    assert_eq!(package.manifest.theme_id, "community.theme");
    assert_eq!(package.image_name, "background.png");
}

#[test]
fn rejects_wrong_platform_and_payload_hash() {
    let css = br#"[data-ds-part="root"] { color: #ffffff; }"#;
    assert!(
        validate_and_read_package(&package_bytes("windows", css, None), "macos")
            .unwrap_err()
            .to_string()
            .contains("不支持当前平台")
    );
    assert!(
        validate_and_read_package(&package_bytes("macos", css, Some("0".repeat(64))), "macos")
            .unwrap_err()
            .to_string()
            .contains("SHA-256")
    );
}

#[test]
fn compiles_safe_css_into_controlled_cascade() {
    let compiled = compile_safe_css(
        "[data-ds-part=\"sidebar\"] { background-color: #ffffff; border-radius: 12px; }",
    )
    .unwrap();

    assert!(compiled.starts_with("@layer dreamskin-community"));
    assert!(compiled.contains("background-color: #ffffff !important;"));
    assert!(compiled.contains("border-radius: 12px !important;"));
    assert!(compiled.contains("background-image: none !important;"));
}

#[test]
fn dialog_backdrop_filter_skips_anchored_popover_hosts() {
    // #3228：悬浮卡片的 0×0 popover 宿主带 backdrop-filter 会让卡片落到窗口左上角。
    let compiled = compile_safe_css(
        "[data-ds-part=\"dialog\"] { border-radius: 22px; backdrop-filter: blur(10px); }\n\
         [data-ds-part=\"sidebar\"] { backdrop-filter: blur(8px); }",
    )
    .unwrap();
    let guarded = "  [data-ds-part=\"dialog\"]:not([popover]:not([data-anchor-positioning])) {\n    \
                   backdrop-filter: blur(10px) !important;\n  }\n";

    assert!(compiled.contains(guarded), "{compiled}");
    assert_eq!(compiled.matches("backdrop-filter: blur(10px)").count(), 1);
    assert!(compiled.contains(
        "  [data-ds-part=\"dialog\"] {\n    border-radius: 22px !important;\n  }\n"
    ));
    assert!(compiled.contains("backdrop-filter: blur(8px) !important;"));

    let only_blur =
        compile_safe_css("[data-ds-part=\"dialog\"]:hover { backdrop-filter: blur(6px); }")
            .unwrap();
    assert!(!only_blur.contains("[data-ds-part=\"dialog\"]:hover {"));
    assert!(only_blur.contains(
        "[data-ds-part=\"dialog\"]:hover:not([popover]:not([data-anchor-positioning])) {"
    ));
}

#[test]
fn safe_css_matches_the_dreamskin_value_policy() {
    for css in [
        "[data-ds-part=\"main\"], [data-ds-part=\"sidebar\"] { color: #fff; }",
        "[data-ds-part=\"main\"] { color: var(--ds-theme-color-accent, red); }",
        "[data-ds-part=\"main\"] { opacity: 0; }",
        "[data-ds-part=\"main\"] { border-width: 99px; }",
        "[data-ds-part=\"main\"] { color: #fff; color: #000; }",
    ] {
        assert!(compile_safe_css(css).is_err(), "accepted unsafe CSS: {css}");
    }

    let root = compile_safe_css(
        "[data-ds-part=\"root\"] { color: var(--ds-theme-color-text); font-size: 14px; }",
    )
    .unwrap();
    assert!(root.contains("[data-ds-part=\"root\"] body"));

    let toolbar =
        compile_safe_css("[data-ds-part=\"composer-toolbar\"] { color: #ffffff; }").unwrap();
    assert!(toolbar.contains("button:not([class~=\"bg-token-foreground\"]"));
}

#[test]
fn shell_layout_css_is_opt_in_and_windows_scoped() {
    let unchanged = compile_safe_css("[data-ds-part=\"sidebar\"] { color: #fff; }").unwrap();
    assert!(!unchanged.contains("@layer theme {"));
    assert!(!unchanged.contains("margin-top"));

    let aligned = compile_safe_css(
        "[data-ds-part=\"sidebar\"] { margin-top: 0; }\n\
         [data-ds-part=\"header\"] { margin-inline-end: 0; height: 52px; }",
    )
    .unwrap();
    let custom = compile_safe_css(
        "[data-ds-part=\"sidebar\"] { margin-top: 6px; color: #fff; }\n\
         [data-ds-part=\"header\"] { margin-inline-end: 12px; height: 64px; }",
    )
    .unwrap();
    let (appearance, layout) = custom.split_once("@layer theme {\n").unwrap();
    assert!(appearance.contains("color: #fff !important;"));
    assert!(!appearance.contains("margin-top"));
    assert!(!appearance.contains("height:"));
    assert!(layout.contains(
        "html[data-dream-skin=\"active\"][data-codex-os=\"win32\"] [data-ds-part=\"sidebar\"]"
    ));
    assert!(layout.contains("margin-top: 6px !important;"));
    assert!(layout.contains("margin-inline-end: 12px !important;"));
    assert!(layout.contains("height: 64px !important;"));

    // 可选导出实际编译结果，供 Chromium 回归验证原生 important 的层叠与切换恢复。
    if let Some(path) = std::env::var_os("CODEX_THEME_LAYOUT_CSS_OUTPUT") {
        std::fs::write(
            path,
            serde_json::to_vec(&json!({
                "unchanged": unchanged,
                "aligned": aligned,
                "custom": custom,
            }))
            .unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn shell_layout_css_validates_parts_units_and_bounds() {
    for css in [
        "[data-ds-part=\"sidebar\"] { margin-top: 0px; }",
        "[data-ds-part=\"sidebar\"] { margin-top: 64px; }",
        "[data-ds-part=\"header\"] { margin-inline-end: 0; height: 32px; }",
        "[data-ds-part=\"header\"] { margin-inline-end: 64px; height: 128px; }",
    ] {
        assert!(compile_safe_css(css).is_ok(), "rejected layout CSS: {css}");
    }
    for css in [
        "[data-ds-part=\"root\"] { height: 52px; }",
        "[data-ds-part=\"composer\"] { height: 52px; }",
        "[data-ds-part=\"header\"] { margin-top: 8px; }",
        "[data-ds-part=\"sidebar\"] { margin-inline-end: 8px; }",
        "[data-ds-part=\"sidebar\"] { margin-top: -8px; }",
        "[data-ds-part=\"sidebar\"] { margin-top: 65px; }",
        "[data-ds-part=\"header\"] { margin-inline-end: 8%; }",
        "[data-ds-part=\"header\"] { height: 0; }",
        "[data-ds-part=\"header\"] { height: 31px; }",
        "[data-ds-part=\"header\"] { height: 129px; }",
        "[data-ds-part=\"header\"] { height: calc(50px + 2px); }",
        "[data-ds-part=\"header\"] { height: var(--native-height); }",
        "[data-ds-part=\"sidebar\"] { margin-top: 0 !important; }",
    ] {
        assert!(compile_safe_css(css).is_err(), "accepted invalid layout CSS: {css}");
    }
}

#[test]
fn installed_package_preserves_and_activates_shell_layout_css() {
    let temp = tempfile::tempdir().unwrap();
    let css = br#"[data-ds-part="sidebar"] { margin-top: 6px; }
[data-ds-part="header"] { margin-inline-end: 12px; height: 64px; }"#;
    let package = validate_and_read_package(&package_bytes("windows", css, None), "windows").unwrap();
    save_validated_dream_skin_package(temp.path(), &package).unwrap();
    let stored = load_stored_dream_skin_theme(temp.path(), "community.theme").unwrap();
    prepare_dream_skin_activation(temp.path(), &stored).unwrap();
    assert_eq!(
        std::fs::read(temp.path().join("dream-skin/theme/current.css")).unwrap(),
        css
    );
}

#[test]
fn installed_package_preserves_and_activates_safe_css() {
    let temp = tempfile::tempdir().unwrap();
    let css = br#"[data-ds-part="message"] { border-color: #44aa88; }"#;
    let package = validate_and_read_package(&package_bytes("macos", css, None), "macos").unwrap();

    save_validated_dream_skin_package(temp.path(), &package).unwrap();
    let stored = load_stored_dream_skin_theme(temp.path(), "community.theme").unwrap();
    prepare_dream_skin_activation(temp.path(), &stored).unwrap();

    assert_eq!(
        std::fs::read(temp.path().join("dream-skin/theme/current.css")).unwrap(),
        css
    );
}

#[test]
fn editing_an_installed_theme_keeps_its_package_attachments() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let store = SettingsStore::new(root.join("settings.json"));
    let css = br#"[data-ds-part="message"] { border-color: #44aa88; }"#;
    let package = validate_and_read_package(&package_bytes("macos", css, None), "macos").unwrap();
    save_validated_dream_skin_package(root, &package).unwrap();
    let directory = root.join("dream-skin/themes/community.theme");
    std::fs::write(directory.join("LICENSE.txt"), b"MIT").unwrap();
    let attachments = || {
        ["manifest.json", "theme.css", "LICENSE.txt"]
            .map(|name| std::fs::read(directory.join(name)).unwrap())
    };
    let original = attachments();

    rename_dream_skin_theme_with_settings(root, &store, "community.theme", "Renamed").unwrap();
    assert_eq!(attachments(), original);
    let mut draft = load_stored_dream_skin_theme(root, "community.theme").unwrap();
    assert_eq!(draft.config.name, "Renamed");
    draft.config.tagline = "Updated".into();
    save_dream_skin_theme_with_settings(root, &store, &draft, false).unwrap();
    assert_eq!(attachments(), original);
    let saved = load_stored_dream_skin_theme(root, "community.theme").unwrap();
    assert_eq!(saved.config.tagline, "Updated");
    prepare_dream_skin_activation(root, &saved).unwrap();
    assert_eq!(std::fs::read(root.join("dream-skin/theme/current.css")).unwrap(), css);
}

#[test]
fn failed_activation_preserves_the_old_image_css_and_settings_together() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let store = SettingsStore::new(root.join("settings.json"));
    let css = br#"[data-ds-part="message"] { border-color: #44aa88; }"#;
    let package = validate_and_read_package(&package_bytes("macos", css, None), "macos").unwrap();
    save_validated_dream_skin_package(root, &package).unwrap();
    let draft = load_stored_dream_skin_theme(root, "community.theme").unwrap();
    let source_css = root.join("dream-skin/themes/community.theme/theme.css");
    let active = root.join("dream-skin/theme");
    std::fs::create_dir_all(&active).unwrap();
    std::fs::write(active.join("current.png"), b"old image").unwrap();
    std::fs::write(active.join("current.css"), b"old css").unwrap();
    let stale = store.load().unwrap();
    store.save(&stale).unwrap();
    let current = store.load().unwrap();
    let before = std::fs::read(root.join("settings.json")).unwrap();
    let verify = || {
        assert_eq!(std::fs::read(active.join("current.png")).unwrap(), b"old image");
        assert_eq!(std::fs::read(active.join("current.css")).unwrap(), b"old css");
        assert_eq!(std::fs::read(root.join("settings.json")).unwrap(), before);
    };

    std::fs::write(&source_css, "incomplete {").unwrap();
    assert!(activate_dream_skin_theme_with_settings(root, &store, &current, &draft).is_err());
    verify();
    std::fs::write(&source_css, css).unwrap();
    assert!(activate_dream_skin_theme_with_settings(root, &store, &stale, &draft).is_err());
    verify();
    std::fs::write(active.join("keep.txt"), b"unmanaged").unwrap();
    assert!(activate_dream_skin_theme_with_settings(root, &store, &current, &draft).is_err());
    verify();
    std::fs::remove_file(active.join("keep.txt")).unwrap();
    let saved = activate_dream_skin_theme_with_settings(root, &store, &current, &draft).unwrap();
    assert_eq!(saved.settings_revision, store.load().unwrap().settings_revision);
    assert_eq!(saved.codex_app_dream_skin_theme_config.id, "community.theme");
    assert_eq!(std::fs::read(active.join("current.css")).unwrap(), css);
    assert_eq!(std::fs::read(&saved.codex_app_dream_skin_image_path).unwrap(),
               std::fs::read(&draft.image_path).unwrap());
}

#[test]
fn reapplying_active_package_preserves_safe_css() {
    let temp = tempfile::tempdir().unwrap();
    let css = br#"[data-ds-part="composer"] { backdrop-filter: blur(20px); }"#;
    let package =
        validate_and_read_package(&package_bytes("windows", css, None), "windows").unwrap();
    save_validated_dream_skin_package(temp.path(), &package).unwrap();
    let stored = load_stored_dream_skin_theme(temp.path(), "community.theme").unwrap();
    let activation = prepare_dream_skin_activation(temp.path(), &stored).unwrap();
    let active = DreamSkinThemeDraft {
        config: activation.config,
        image_path: activation.active_image_path,
        builtin: false,
    };

    prepare_dream_skin_activation(temp.path(), &active).unwrap();
    assert_eq!(
        std::fs::read(temp.path().join("dream-skin/theme/current.css")).unwrap(),
        css
    );
}

#[test]
fn active_package_recovers_missing_safe_css_from_stored_theme() {
    let temp = tempfile::tempdir().unwrap();
    let css = br#"[data-ds-part="composer"] { backdrop-filter: blur(20px); }"#;
    let package =
        validate_and_read_package(&package_bytes("windows", css, None), "windows").unwrap();
    save_validated_dream_skin_package(temp.path(), &package).unwrap();
    let stored = load_stored_dream_skin_theme(temp.path(), "community.theme").unwrap();
    let active_image = codex_plus_core::dream_skin::import_dream_skin_image(
        std::path::Path::new(&stored.image_path),
        temp.path(),
    )
    .unwrap();
    let active = DreamSkinThemeDraft {
        config: stored.config,
        image_path: active_image.to_string_lossy().into_owned(),
        builtin: false,
    };

    prepare_dream_skin_activation(temp.path(), &active).unwrap();
    assert_eq!(
        std::fs::read(temp.path().join("dream-skin/theme/current.css")).unwrap(),
        css
    );
}

#[test]
fn switching_to_image_only_theme_clears_previous_safe_css() {
    let temp = tempfile::tempdir().unwrap();
    let css = br#"[data-ds-part="composer"] { backdrop-filter: blur(20px); }"#;
    let package =
        validate_and_read_package(&package_bytes("windows", css, None), "windows").unwrap();
    save_validated_dream_skin_package(temp.path(), &package).unwrap();
    let mut plain = load_stored_dream_skin_theme(temp.path(), "community.theme").unwrap();
    prepare_dream_skin_activation(temp.path(), &plain).unwrap();
    let image = temp.path().join("plain.png");
    std::fs::copy(&plain.image_path, &image).unwrap();
    plain.config.id = "plain.image".to_string();
    plain.image_path = image.to_string_lossy().into_owned();

    let activation = prepare_dream_skin_activation(temp.path(), &plain).unwrap();
    assert!(!temp.path().join("dream-skin/theme/current.css").exists());
    plain.config = activation.config;
    plain.image_path = activation.active_image_path;
    prepare_dream_skin_activation(temp.path(), &plain).unwrap();
    assert!(!temp.path().join("dream-skin/theme/current.css").exists());
}

#[test]
fn validates_external_dreamskin_fixture_when_provided() {
    let Ok(path) = std::env::var("DREAM_SKIN_REAL_PACKAGE") else {
        return;
    };
    let bytes = std::fs::read(path).unwrap();
    let package = validate_and_read_package(&bytes, "macos").unwrap();
    assert!(
        package
            .manifest
            .capabilities
            .iter()
            .any(|item| item == "safe-css")
    );
}
