use codex_plus_core::dream_skin::{
    import_dream_skin_image, is_managed_dream_skin_image, sync_dream_skin_base_theme_in_home,
};
use codex_plus_core::settings::{BackendSettings, DreamSkinThemeConfig, SettingsStore};

#[test]
fn backend_settings_default_to_native_appearance_and_neutral_template() {
    let settings = BackendSettings::default();
    assert!(!settings.codex_app_dream_skin_enabled);
    assert!(settings.codex_app_dream_skin_image_path.is_empty());
    assert_eq!(settings.codex_app_dream_skin_theme_config.id, "dream-neutral");
    assert_eq!(settings.codex_app_dream_skin_theme_config.name, "Dream Skin");
    assert!(settings.codex_app_dream_skin_theme_config.extra_fields.get("image").is_none());
    let theme = settings.codex_app_dream_skin_theme_config;

    assert_eq!(theme.schema_version, 1);
    assert!(theme.style_preset.is_empty());
    assert_eq!(theme.brand_subtitle, "CODEX DREAM SKIN");
    if cfg!(windows) {
        assert_eq!(theme.tagline, "把柔光与玫瑰带进今天的工作台。");
        assert!(theme.colors.is_none());
        assert_eq!(theme.extra_fields["appearance"], "auto");
        assert_eq!(theme.extra_fields["art"]["safeArea"], "left");
    } else {
        assert_eq!(theme.tagline, "把喜欢的画面变成可交互的 Codex 工作台。");
        assert_eq!(theme.colors.as_ref().unwrap().accent, "#E25563");
        assert_eq!(theme.extra_fields["promoSub"], "passion8.cc");
    }
    assert!(!settings.codex_app_dream_skin_paused);
}

#[test]
fn legacy_theme_choice_and_custom_media_survive_an_upgrade() {
    for id in ["preset-arina-hashimoto", "custom-1784123441349", "my-custom"] {
        let saved = serde_json::json!({
            "codexAppDreamSkinEnabled": true,
            "codexAppDreamSkinThemeConfig": {"id": id, "name": "Saved", "image": "kept.png"},
            "codexAppDreamSkinImagePath": "saved/current.png"
        });
        let settings: BackendSettings = serde_json::from_value(saved).unwrap();
        assert!(settings.codex_app_dream_skin_enabled);
        assert_eq!(settings.codex_app_dream_skin_image_path, "saved/current.png");
        let config = settings.codex_app_dream_skin_theme_config;
        assert_eq!(config.id, id);
        assert_eq!(config.name, "Saved");
        assert_eq!(config.extra_fields["image"], "kept.png");
    }
}

#[test]
fn target_theme_fields_survive_deserialize_and_serialize() {
    let source = serde_json::json!({
        "schemaVersion": 1,
        "id": "target-theme",
        "name": "Target Theme",
        "brandSubtitle": "TARGET",
        "tagline": "Target tagline",
        "projectPrefix": "project · ",
        "projectLabel": "Select project",
        "statusText": "ONLINE",
        "quote": "EXACT",
        "image": "background.webp",
        "appearance": "dark",
        "art": {
            "focusX": 0.72,
            "focusY": 0.45,
            "safeArea": "left",
            "taskMode": "ambient"
        },
        "palette": { "accent": "#123456", "custom": "keep" },
        "promoTitle": "Sponsor",
        "promoSub": "sponsor.example",
        "promoUrl": "https://sponsor.example",
        "customTargetField": { "nested": true }
    });

    let theme: DreamSkinThemeConfig = serde_json::from_value(source.clone()).unwrap();
    let saved = serde_json::to_value(theme).unwrap();

    for key in [
        "image",
        "appearance",
        "art",
        "palette",
        "promoTitle",
        "promoSub",
        "promoUrl",
        "customTargetField",
    ] {
        assert_eq!(saved[key], source[key], "target field changed: {key}");
    }
    assert!(saved.get("colors").is_none());
    assert!(saved.get("stylePreset").is_none());
}

#[test]
fn legacy_theme_name_migrates_without_losing_other_settings() {
    let temp = tempfile::tempdir().unwrap();
    let settings_path = temp.path().join("settings.json");
    std::fs::write(
        &settings_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "codexAppDreamSkinEnabled": true,
            "codexAppDreamSkinTheme": "miku",
            "relayTestModel": "keep-me"
        }))
        .unwrap(),
    )
    .unwrap();

    let settings = SettingsStore::new(settings_path).load().unwrap();

    assert!(settings.codex_app_dream_skin_enabled);
    assert_eq!(settings.codex_app_dream_skin_theme_config.id, "miku");
    assert_eq!(settings.relay_test_model, "keep-me");
}

#[test]
fn imports_supported_image_into_managed_theme_directory() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source.png");
    let image = include_bytes!("../../../../assets/inject/dream-skin-default.png");
    std::fs::write(&source, image).unwrap();

    let imported = import_dream_skin_image(&source, temp.path()).unwrap();

    assert!(imported.starts_with(temp.path().join("dream-skin/theme")));
    #[cfg(target_os = "macos")]
    let expected_file_name = Some("current.jpg");
    #[cfg(not(target_os = "macos"))]
    let expected_file_name = Some("current.png");
    assert_eq!(
        imported.file_name().and_then(|name| name.to_str()),
        expected_file_name
    );
    #[cfg(not(target_os = "macos"))]
    assert_eq!(std::fs::read(&imported).unwrap(), image);
    #[cfg(target_os = "macos")]
    assert!(!std::fs::read(&imported).unwrap().is_empty());
    assert!(is_managed_dream_skin_image(&imported, temp.path()));
}

#[test]
fn rejects_source_larger_than_fifty_mebibytes() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("too-large.png");
    let file = std::fs::File::create(&source).unwrap();
    file.set_len(50 * 1024 * 1024 + 1).unwrap();

    let error = import_dream_skin_image(&source, temp.path()).unwrap_err();

    assert!(error.to_string().contains("50 MiB"));
}

#[cfg(not(target_os = "macos"))]
#[test]
fn rejects_prepared_image_larger_than_sixteen_mebibytes() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("prepared-too-large.png");
    let file = std::fs::File::create(&source).unwrap();
    file.set_len(16 * 1024 * 1024 + 1).unwrap();

    let error = import_dream_skin_image(&source, temp.path()).unwrap_err();

    assert!(error.to_string().contains("16 MiB"));
}

#[test]
fn failed_import_preserves_existing_managed_image() {
    let temp = tempfile::tempdir().unwrap();
    let managed_dir = temp.path().join("dream-skin/theme");
    std::fs::create_dir_all(&managed_dir).unwrap();
    let current = managed_dir.join("current.png");
    std::fs::write(&current, b"keep-current").unwrap();
    let unsupported = temp.path().join("source.svg");
    std::fs::write(&unsupported, b"<svg/>").unwrap();

    let error = import_dream_skin_image(&unsupported, temp.path()).unwrap_err();

    assert!(error.to_string().contains("unsupported"));
    assert_eq!(std::fs::read(current).unwrap(), b"keep-current");
}

#[test]
fn base_theme_apply_and_restore_preserve_unrelated_config() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        r##"model = "gpt-5"

[desktop]
appearanceTheme = "dark"
appearanceLightCodeThemeId = "custom-light"
appearanceLightChromeTheme = { accent = "#112233", opaqueWindows = false }
keep = "before"
"##,
    )
    .unwrap();

    let theme = DreamSkinThemeConfig::default();

    sync_dream_skin_base_theme_in_home(&home, &state, true, &theme).unwrap();
    let backup: serde_json::Value = serde_json::from_slice(
        &std::fs::read(state.join("dream-skin-base-theme-backup.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(backup["schemaVersion"], 2);
    let applied = std::fs::read_to_string(home.join("config.toml")).unwrap();
    let applied_doc = applied.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(
        applied_doc["desktop"]["appearanceTheme"].as_str(),
        Some("dark")
    );
    assert!(applied.contains("appearanceLightCodeThemeId = \"custom-light\""));
    assert!(applied.contains("accent = \"#112233\""));
    assert!(applied.contains("opaqueWindows = false"));
    assert!(applied.contains("keep = \"before\""));

    std::fs::write(
        home.join("config.toml"),
        applied.replace("keep = \"before\"", "keep = \"after\""),
    )
    .unwrap();
    sync_dream_skin_base_theme_in_home(&home, &state, false, &theme).unwrap();

    let restored = std::fs::read_to_string(home.join("config.toml")).unwrap();
    let restored_doc = restored.parse::<toml_edit::DocumentMut>().unwrap();
    let desktop = restored_doc["desktop"].as_table().unwrap();
    assert_eq!(desktop["appearanceTheme"].as_str(), Some("dark"));
    assert_eq!(
        desktop["appearanceLightCodeThemeId"].as_str(),
        Some("custom-light")
    );
    let chrome = desktop["appearanceLightChromeTheme"]
        .as_inline_table()
        .unwrap();
    assert_eq!(chrome["accent"].as_str(), Some("#112233"));
    assert_eq!(chrome["opaqueWindows"].as_bool(), Some(false));
    assert!(restored.contains("keep = \"after\""));
    assert!(!state.join("dream-skin-base-theme-backup.json").exists());
}

#[test]
fn base_theme_accepts_an_equivalent_legacy_backup_path() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[desktop]\nappearanceTheme = \"dark\"\n",
    )
    .unwrap();

    let theme = DreamSkinThemeConfig::default();
    sync_dream_skin_base_theme_in_home(&home, &state, true, &theme).unwrap();
    let backup_path = state.join("dream-skin-base-theme-backup.json");
    let mut backup: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&backup_path).unwrap()).unwrap();
    backup["configPath"] = serde_json::Value::String(
        home.join(".")
            .join("config.toml")
            .to_string_lossy()
            .to_string(),
    );
    std::fs::write(&backup_path, serde_json::to_vec_pretty(&backup).unwrap()).unwrap();

    sync_dream_skin_base_theme_in_home(&home, &state, false, &theme).unwrap();

    assert!(!backup_path.exists());
}

#[test]
fn base_theme_isolates_a_stale_backup_and_creates_one_for_the_current_config() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[desktop]\nappearanceTheme = \"dark\"\n",
    )
    .unwrap();
    let stale = serde_json::json!({
        "schemaVersion": 2,
        "configPath": temp.path().join("missing-home/config.toml").to_string_lossy(),
        "desktopExisted": true,
        "values": { "appearanceTheme": "\"light\"" }
    });
    let backup_path = state.join("dream-skin-base-theme-backup.json");
    std::fs::write(&backup_path, serde_json::to_vec_pretty(&stale).unwrap()).unwrap();

    sync_dream_skin_base_theme_in_home(&home, &state, true, &DreamSkinThemeConfig::default())
        .unwrap();

    assert!(backup_path.exists());
    let current: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&backup_path).unwrap()).unwrap();
    assert_ne!(current["configPath"], stale["configPath"]);
    let stale_count = std::fs::read_dir(&state)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("dream-skin-base-theme-backup.stale-")
        })
        .count();
    assert_eq!(stale_count, 1);
}

#[test]
fn base_theme_disable_isolates_a_stale_backup_without_changing_current_config() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let current_config = "[desktop]\nappearanceTheme = \"dark\"\n";
    std::fs::write(home.join("config.toml"), current_config).unwrap();
    let stale = serde_json::json!({
        "schemaVersion": 2,
        "configPath": temp.path().join("missing-home/config.toml").to_string_lossy(),
        "desktopExisted": true,
        "values": { "appearanceTheme": "\"light\"" }
    });
    let backup_path = state.join("dream-skin-base-theme-backup.json");
    std::fs::write(&backup_path, serde_json::to_vec_pretty(&stale).unwrap()).unwrap();

    sync_dream_skin_base_theme_in_home(&home, &state, false, &DreamSkinThemeConfig::default())
        .unwrap();

    assert!(!backup_path.exists());
    assert_eq!(
        std::fs::read_to_string(home.join("config.toml")).unwrap(),
        current_config
    );
    assert_eq!(
        std::fs::read_dir(&state)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with("dream-skin-base-theme-backup.stale-"))
            .count(),
        1
    );
}

#[test]
fn base_theme_rejects_a_backup_for_an_existing_other_config() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let other_home = temp.path().join("other-home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&other_home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(home.join("config.toml"), "model = \"current\"\n").unwrap();
    std::fs::write(other_home.join("config.toml"), "model = \"other\"\n").unwrap();
    let backup = serde_json::json!({
        "schemaVersion": 2,
        "configPath": other_home.join("config.toml").to_string_lossy(),
        "desktopExisted": false,
        "values": {}
    });
    let backup_path = state.join("dream-skin-base-theme-backup.json");
    std::fs::write(&backup_path, serde_json::to_vec_pretty(&backup).unwrap()).unwrap();

    let error =
        sync_dream_skin_base_theme_in_home(&home, &state, true, &DreamSkinThemeConfig::default())
            .unwrap_err();

    assert!(error.to_string().contains("different config.toml"));
    assert!(backup_path.exists());
    assert_eq!(
        std::fs::read_to_string(home.join("config.toml")).unwrap(),
        "model = \"current\"\n"
    );
}

#[test]
fn base_theme_restores_current_codex_nested_chrome_theme() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        r##"model = "gpt-5"

[desktop]
appearanceTheme = "dark"
appearanceLightCodeThemeId = "custom-light"
keep = "before"

[desktop.appearanceLightChromeTheme]
accent = "#339cff"
contrast = 100
opaqueWindows = false

[desktop.appearanceLightChromeTheme.fonts]
code = "Berkeley Mono"
ui = "Inter"

[desktop.appearanceLightChromeTheme.semanticColors]
diffAdded = "#123456"
diffRemoved = "#654321"
"##,
    )
    .unwrap();

    let theme = DreamSkinThemeConfig::default();
    sync_dream_skin_base_theme_in_home(&home, &state, true, &theme).unwrap();
    sync_dream_skin_base_theme_in_home(&home, &state, false, &theme).unwrap();

    let restored = std::fs::read_to_string(home.join("config.toml")).unwrap();
    let restored_doc = restored.parse::<toml_edit::DocumentMut>().unwrap();
    let chrome = restored_doc["desktop"]["appearanceLightChromeTheme"]
        .as_table()
        .unwrap();
    assert_eq!(chrome["accent"].as_str(), Some("#339cff"));
    assert_eq!(chrome["contrast"].as_integer(), Some(100));
    assert_eq!(chrome["opaqueWindows"].as_bool(), Some(false));
    assert_eq!(chrome["fonts"]["code"].as_str(), Some("Berkeley Mono"));
    assert_eq!(chrome["fonts"]["ui"].as_str(), Some("Inter"));
    assert_eq!(
        chrome["semanticColors"]["diffAdded"].as_str(),
        Some("#123456")
    );
    assert_eq!(
        chrome["semanticColors"]["diffRemoved"].as_str(),
        Some("#654321")
    );
    assert_eq!(restored_doc["desktop"]["keep"].as_str(), Some("before"));
}

#[test]
fn base_theme_recovers_regular_table_from_legacy_backup() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let config_path = home.join("config.toml");
    let original = r##"[desktop]
appearanceTheme = "dark"
appearanceLightCodeThemeId = "custom-light"

[desktop.appearanceLightChromeTheme]
accent = "#339cff"
contrast = 100

[desktop.appearanceLightChromeTheme.fonts]
code = "Berkeley Mono"

[desktop.appearanceLightChromeTheme.semanticColors]
diffAdded = "#123456"
"##;
    let original_doc = original.parse::<toml_edit::DocumentMut>().unwrap();
    let legacy_chrome = original_doc["desktop"]["appearanceLightChromeTheme"].to_string();
    std::fs::write(
        &config_path,
        r##"[desktop]
appearanceTheme = "dark"
appearanceLightCodeThemeId = "codex"
appearanceLightChromeTheme = { accent = "#B65CFF" }
"##,
    )
    .unwrap();
    let backup = serde_json::json!({
        "schemaVersion": 1,
        "configPath": config_path.to_string_lossy(),
        "desktopExisted": true,
        "values": {
            "appearanceTheme": "\"dark\"",
            "appearanceLightCodeThemeId": "\"custom-light\"",
            "appearanceLightChromeTheme": legacy_chrome
        }
    });
    std::fs::write(
        state.join("dream-skin-base-theme-backup.json"),
        serde_json::to_vec_pretty(&backup).unwrap(),
    )
    .unwrap();

    sync_dream_skin_base_theme_in_home(&home, &state, false, &DreamSkinThemeConfig::default())
        .unwrap();

    let restored = std::fs::read_to_string(config_path).unwrap();
    let restored_doc = restored.parse::<toml_edit::DocumentMut>().unwrap();
    let chrome = restored_doc["desktop"]["appearanceLightChromeTheme"]
        .as_table()
        .unwrap();
    assert_eq!(
        restored_doc["desktop"]["appearanceTheme"].as_str(),
        Some("dark")
    );
    assert_eq!(
        restored_doc["desktop"]["appearanceLightCodeThemeId"].as_str(),
        Some("custom-light")
    );
    assert_eq!(chrome["accent"].as_str(), Some("#339cff"));
    assert_eq!(chrome["contrast"].as_integer(), Some(100));
    assert!(!state.join("dream-skin-base-theme-backup.json").exists());
}

#[test]
fn snow_base_theme_matches_the_target_project_and_switching_back_restores_appearance() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[desktop]\nappearanceTheme = \"dark\"\n",
    )
    .unwrap();
    let snow = DreamSkinThemeConfig {
        id: "codex-snow-skin".to_string(),
        style_preset: "codex-snow".to_string(),
        ..Default::default()
    };

    sync_dream_skin_base_theme_in_home(&home, &state, true, &snow).unwrap();
    let snow_config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(snow_config.contains("appearanceTheme = \"light\""));
    assert!(snow_config.contains("accent = \"#1F7FE8\""));
    assert!(snow_config.contains("ink = \"#10263F\""));
    assert!(snow_config.contains("surface = \"#F7FCFF\""));

    sync_dream_skin_base_theme_in_home(&home, &state, true, &DreamSkinThemeConfig::default())
        .unwrap();
    let dream_config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    let dream_doc = dream_config.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(
        dream_doc["desktop"]["appearanceTheme"].as_str(),
        Some("dark")
    );
    assert!(
        dream_doc["desktop"]
            .get("appearanceLightChromeTheme")
            .is_none()
    );
}

#[test]
fn glass_vision_base_theme_matches_the_target_project() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.toml"), "[desktop]\n").unwrap();
    let glass = DreamSkinThemeConfig {
        id: "glass-vision".to_string(),
        style_preset: "glass-vision".to_string(),
        ..Default::default()
    };

    sync_dream_skin_base_theme_in_home(&home, &state, true, &glass).unwrap();
    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(config.contains("appearanceTheme = \"light\""));
    assert!(config.contains("accent = \"#4B91D8\""));
    assert!(config.contains("contrast = 54"));
    assert!(config.contains("opaqueWindows = false"));
    assert!(config.contains("surface = \"#EAF7FF\""));
}

#[test]
fn base_theme_applies_explicit_appearance_and_palette_accent() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[desktop]\nappearanceTheme = \"light\"\n",
    )
    .unwrap();
    let mut theme = DreamSkinThemeConfig::default();
    theme.extra_fields.insert(
        "appearance".to_string(),
        serde_json::Value::String("dark".to_string()),
    );
    theme.extra_fields.insert(
        "palette".to_string(),
        serde_json::json!({ "accent": "#123456" }),
    );

    sync_dream_skin_base_theme_in_home(&home, &state, true, &theme).unwrap();

    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    let document = config.parse::<toml_edit::DocumentMut>().unwrap();
    assert_eq!(
        document["desktop"]["appearanceTheme"].as_str(),
        Some("dark")
    );
    assert_eq!(
        document["desktop"]["appearanceLightChromeTheme"]["accent"].as_str(),
        Some("#123456")
    );
}

#[test]
fn non_fixed_preset_without_accent_preserves_native_chrome_theme() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[desktop]\nappearanceLightCodeThemeId = \"native\"\nappearanceLightChromeTheme = { accent = \"#112233\" }\n",
    )
    .unwrap();
    let mut theme = DreamSkinThemeConfig::default();
    theme.id = "preset-cyber-neon".to_string();
    theme.style_preset = "cyber-neon".to_string();

    sync_dream_skin_base_theme_in_home(&home, &state, true, &theme).unwrap();

    let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(config.contains("appearanceLightCodeThemeId = \"native\""));
    assert!(config.contains("accent = \"#112233\""));
    assert!(!config.contains("#B65CFF"));
}

#[test]
fn base_theme_restore_removes_generated_desktop_table() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.toml"), "model = \"gpt-5\"\n").unwrap();

    let theme = DreamSkinThemeConfig::default();
    sync_dream_skin_base_theme_in_home(&home, &state, true, &theme).unwrap();
    sync_dream_skin_base_theme_in_home(&home, &state, false, &theme).unwrap();

    let restored = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert_eq!(restored, "model = \"gpt-5\"\n");
}

#[test]
fn dream_skin_api_bootstrap_marks_parts_without_rescanning_on_streaming() {
    use codex_plus_core::assets::injection_script_with_settings;

    let mut settings = BackendSettings::default();
    settings.codex_app_dream_skin_enabled = true;
    let script = injection_script_with_settings(57321, &settings);
    let marker = script
        .find("data-ds-part")
        .expect("dream skin bootstrap should mark skin parts");
    let start = script[..marker]
        .rfind("(() => {")
        .expect("dream skin bootstrap IIFE start");
    let end = script[marker..]
        .find("})();")
        .expect("dream skin bootstrap IIFE end")
        + marker
        + "})();".len();
    let bootstrap = &script[start..end];

    assert!(bootstrap.contains("window.__CODEX_PLUS_DREAM_SKIN_API_OBSERVER__"));
    // 回归 issue #2181：流式输出不能触发皮肤挂载点全量重扫。
    // 需要防抖、幂等打标，且纯文本节点增删（流式输出的全部形态）被直接跳过。
    assert!(
        bootstrap.contains("markTimer"),
        "mark() should be debounced so streaming cannot trigger it per mutation batch"
    );
    assert!(
        bootstrap.contains("nodeType === 3"),
        "text-node-only mutation batches should be skipped entirely"
    );
    assert!(
        !bootstrap.contains("MutationObserver(() => mark())"),
        "observer must filter mutation records before marking"
    );
}

// #3233：「壁纸透出」存在 Codex++ 设置里，默认不设（跟随主题），手改坏了也不能让设置读不出来。
#[test]
fn dream_skin_user_transparency_defaults_unset_and_normalizes() {
    let settings = BackendSettings::default();
    assert_eq!(settings.codex_app_dream_skin_user_transparency, None);
    assert!(
        serde_json::to_value(&settings).unwrap().get("codexAppDreamSkinUserTransparency").is_none(),
        "没设时不往 settings.json 写这个键"
    );
    for (raw, expected) in [
        (serde_json::json!(40), Some(40)),
        (serde_json::json!(37.6), Some(38)),
        (serde_json::json!(150), Some(100)),
        (serde_json::json!(-5), Some(0)),
        (serde_json::json!(null), None),
        (serde_json::json!("50"), None),
    ] {
        let parsed: BackendSettings =
            serde_json::from_value(serde_json::json!({ "codexAppDreamSkinUserTransparency": raw })).unwrap();
        assert_eq!(parsed.codex_app_dream_skin_user_transparency, expected, "{raw}");
    }
}

#[test]
fn dream_skin_user_transparency_updates_and_clears_through_settings_store() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let store = SettingsStore::new(path.clone());
    let saved = || -> serde_json::Value { serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap() };

    let settings = store.update(serde_json::json!({ "codexAppDreamSkinUserTransparency": 45 })).unwrap();
    assert_eq!(settings.codex_app_dream_skin_user_transparency, Some(45));
    assert_eq!(saved()["codexAppDreamSkinUserTransparency"], 45);
    // 不是数字的补丁不动原值；越界数字按 0–100 收。
    store.update(serde_json::json!({ "codexAppDreamSkinUserTransparency": "abc" })).unwrap();
    assert_eq!(store.load().unwrap().codex_app_dream_skin_user_transparency, Some(45));
    store.update(serde_json::json!({ "codexAppDreamSkinUserTransparency": 400 })).unwrap();
    assert_eq!(store.load().unwrap().codex_app_dream_skin_user_transparency, Some(100));
    // 别的设置改动不碰它；完整表单保存原样带着它。
    store.update(serde_json::json!({ "codexAppDreamSkinPaused": true })).unwrap();
    let mut loaded = store.load().unwrap();
    assert_eq!(loaded.codex_app_dream_skin_user_transparency, Some(100));
    loaded.codex_app_dream_skin_paused = false;
    store.save(&loaded).unwrap();
    assert_eq!(store.load().unwrap().codex_app_dream_skin_user_transparency, Some(100));
    // null 清回跟随主题，键从文件里去掉；完整保存 None 也一样清掉，不会被当成未知字段补回。
    store.update(serde_json::json!({ "codexAppDreamSkinUserTransparency": null })).unwrap();
    assert_eq!(store.load().unwrap().codex_app_dream_skin_user_transparency, None);
    assert!(saved().get("codexAppDreamSkinUserTransparency").is_none());
    store.update(serde_json::json!({ "codexAppDreamSkinUserTransparency": 20 })).unwrap();
    let mut loaded = store.load().unwrap();
    loaded.codex_app_dream_skin_user_transparency = None;
    store.save(&loaded).unwrap();
    assert!(saved().get("codexAppDreamSkinUserTransparency").is_none());
}

#[test]
fn sync_base_theme_reports_whether_config_file_actually_changed() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("codex-home");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.toml"), "model = \"gpt-5\"\n").unwrap();

    // 1. 还没有备份时恢复基础主题：不改文件，应返回 false。
    let restored_empty = sync_dream_skin_base_theme_in_home(
        &home,
        &state,
        false,
        &DreamSkinThemeConfig::default(),
    )
    .unwrap();
    assert!(!restored_empty, "无备份可恢复时 config.toml 未变化，应返回 false");

    // 2. 启用默认原生主题（无 appearance/accent 覆盖）：不改 config.toml，应返回 false。
    let applied_default = sync_dream_skin_base_theme_in_home(
        &home,
        &state,
        true,
        &DreamSkinThemeConfig::default(),
    )
    .unwrap();
    assert!(!applied_default, "默认主题未改动 config.toml 时应返回 false");
    let restored_default = sync_dream_skin_base_theme_in_home(
        &home,
        &state,
        false,
        &DreamSkinThemeConfig::default(),
    )
    .unwrap();
    assert!(!restored_default, "恢复未改动的默认主题时应返回 false");

    // 3. 启用会修改 config.toml 的主题（如 codex-snow）：首次应用返回 true，重复应用返回 false，恢复返回 true。
    let snow = DreamSkinThemeConfig {
        id: "codex-snow-skin".to_string(),
        style_preset: "codex-snow".to_string(),
        ..Default::default()
    };
    let applied_snow = sync_dream_skin_base_theme_in_home(&home, &state, true, &snow).unwrap();
    assert!(applied_snow, "首次应用雪境主题改写了 config.toml，应返回 true");
    let reapplied_snow = sync_dream_skin_base_theme_in_home(&home, &state, true, &snow).unwrap();
    assert!(!reapplied_snow, "重复应用相同雪境主题未改变 config.toml，应返回 false");
    let restored_snow = sync_dream_skin_base_theme_in_home(&home, &state, false, &snow).unwrap();
    assert!(restored_snow, "恢复被改写的 config.toml 应返回 true");

    // 4. 非 Windows 平台上的 sync_default_dream_skin_base_theme 是空操作，返回 false。
    #[cfg(not(windows))]
    {
        assert!(
            !codex_plus_core::dream_skin::sync_default_dream_skin_base_theme(true, &snow).unwrap(),
            "非 Windows 上同步基础主题是空操作，应返回 false"
        );
        assert!(
            !codex_plus_core::dream_skin::sync_default_dream_skin_base_theme(false, &snow).unwrap(),
            "非 Windows 上恢复基础主题是空操作，应返回 false"
        );
    }
}
