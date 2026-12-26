use std::path::Path;

use codex_plus_core::dream_skin_library::{
    DreamSkinThemeDraft, DreamSkinThemeKind, create_dream_skin_theme_from_image,
    delete_dream_skin_theme, delete_dream_skin_theme_with_settings, list_dream_skin_themes,
    load_stored_dream_skin_theme, prepare_dream_skin_activation, prepare_instance_theme_snapshot,
    rename_dream_skin_theme, rename_dream_skin_theme_with_settings,
    restore_builtin_dream_skin_theme, save_dream_skin_theme, save_dream_skin_theme_with_settings,
};
use codex_plus_core::settings::{BackendSettings, DreamSkinThemeConfig, SettingsStore};

fn write_test_png(path: &Path) {
    std::fs::write(
        path,
        include_bytes!("../../../../assets/inject/dream-skin-default.png"),
    )
    .unwrap();
}

fn write_theme_pack(state_dir: &Path, directory_id: &str, config_id: &str, name: &str) {
    let dir = state_dir.join("dream-skin/themes").join(directory_id);
    std::fs::create_dir_all(&dir).unwrap();
    let mut theme = DreamSkinThemeConfig::default();
    theme.id = config_id.into();
    theme.name = name.into();
    std::fs::write(
        dir.join("theme.json"),
        serde_json::to_vec_pretty(&theme).unwrap(),
    )
    .unwrap();
    write_test_png(&dir.join("image.png"));
}

fn stored_test_draft(state_dir: &Path, id: &str, name: &str) -> DreamSkinThemeDraft {
    let image = state_dir.join(format!("{id}.png"));
    write_test_png(&image);
    let mut config = DreamSkinThemeConfig::default();
    config.id = id.into();
    config.name = name.into();
    DreamSkinThemeDraft {
        config,
        image_path: image.to_string_lossy().into_owned(),
        builtin: false,
    }
}

#[test]
fn instance_theme_snapshot_remaps_image_css_and_stored_theme_without_sharing() {
    let source = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let draft = stored_test_draft(source.path(), "selected-theme", "Selected");
    let activation = prepare_dream_skin_activation(source.path(), &draft).unwrap();
    let source_css = source.path().join("dream-skin/theme/current.css");
    let css = "[data-ds-part=\"composer\"] { background-color: #112233; }";
    std::fs::write(&source_css, css).unwrap();
    let settings = BackendSettings {
        codex_app_dream_skin_theme_config: activation.config,
        codex_app_dream_skin_image_path: activation.active_image_path.clone(),
        ..Default::default()
    };
    let snapshot =
        prepare_instance_theme_snapshot(source.path(), target.path(), &settings).unwrap();
    let image = std::path::PathBuf::from(&snapshot.active_image_path);
    assert!(codex_plus_core::dream_skin::is_managed_dream_skin_image(
        &image,
        target.path()
    ));
    assert_eq!(
        std::fs::read(&image).unwrap(),
        std::fs::read(&activation.active_image_path).unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(image.with_file_name("current.css")).unwrap(),
        css
    );
    let stored = load_stored_dream_skin_theme(target.path(), "selected-theme").unwrap();
    assert_eq!(stored.config, snapshot.config);
    std::fs::write(&source_css, "changed").unwrap();
    std::fs::write(&activation.active_image_path, "changed").unwrap();
    assert_eq!(
        std::fs::read_to_string(image.with_file_name("current.css")).unwrap(),
        css
    );
    assert_ne!(std::fs::read(&image).unwrap(), b"changed");
    assert!(prepare_instance_theme_snapshot(source.path(), target.path(), &settings).is_err());
    assert_eq!(
        std::fs::read_to_string(image.with_file_name("current.css")).unwrap(),
        css
    );
}

#[test]
fn instance_theme_snapshot_rejects_unsafe_css_before_publishing() {
    let source = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let draft = stored_test_draft(source.path(), "selected-theme", "Selected");
    let activation = prepare_dream_skin_activation(source.path(), &draft).unwrap();
    std::fs::write(
        source.path().join("dream-skin/theme/current.css"),
        "@import url(https://example.com/evil.css);",
    )
    .unwrap();
    let settings = BackendSettings {
        codex_app_dream_skin_theme_config: activation.config,
        codex_app_dream_skin_image_path: activation.active_image_path,
        ..Default::default()
    };
    assert!(prepare_instance_theme_snapshot(source.path(), target.path(), &settings).is_err());
    assert!(!target.path().join("dream-skin").exists());
    assert!(prepare_instance_theme_snapshot(source.path(), source.path(), &settings).is_err());
}

#[test]
fn library_always_lists_builtin_theme_first() {
    let temp = tempfile::tempdir().unwrap();
    let settings = BackendSettings::default();

    let library = list_dream_skin_themes(temp.path(), &settings).unwrap();

    assert_eq!(library.themes[0].kind, DreamSkinThemeKind::Builtin);
    assert_eq!(library.themes[0].name, "Dream Skin");
    assert_eq!(library.themes[0].id, "dream-neutral");
    assert!(library.themes[0].builtin);
}

#[test]
fn library_scans_valid_theme_directory() {
    let temp = tempfile::tempdir().unwrap();
    write_theme_pack(temp.path(), "night-desk", "night-desk", "Night Desk");

    let library = list_dream_skin_themes(temp.path(), &BackendSettings::default()).unwrap();

    assert!(library.themes.iter().any(|item| item.id == "night-desk"));
}

#[test]
fn scan_ignores_invalid_ids_and_mismatched_theme_json() {
    let temp = tempfile::tempdir().unwrap();
    write_theme_pack(temp.path(), "Bad-ID", "Bad-ID", "Invalid");
    write_theme_pack(temp.path(), "valid-id", "other-id", "Mismatch");

    let library = list_dream_skin_themes(temp.path(), &BackendSettings::default()).unwrap();

    assert_eq!(library.themes.len(), 1);
}

#[test]
fn legacy_active_settings_are_exposed_as_unsaved() {
    let temp = tempfile::tempdir().unwrap();
    let mut settings = BackendSettings::default();
    settings.codex_app_dream_skin_theme_config.id = "legacy-custom".into();
    settings.codex_app_dream_skin_theme_config.name = "Legacy Custom".into();

    let library = list_dream_skin_themes(temp.path(), &settings).unwrap();

    let active = library.themes.iter().find(|item| item.active).unwrap();
    assert_eq!(active.kind, DreamSkinThemeKind::ActiveUnsaved);
    assert_eq!(active.name, "Legacy Custom");
}

#[test]
fn creates_theme_from_image_with_unique_stable_id() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("Night Desk.png");
    write_test_png(&source);

    let first = create_dream_skin_theme_from_image(&source, temp.path()).unwrap();
    let second = create_dream_skin_theme_from_image(&source, temp.path()).unwrap();

    assert_eq!(first.config.id, "night-desk");
    assert_eq!(second.config.id, "night-desk-2");
    assert!(Path::new(&first.image_path).is_file());
}

#[test]
fn local_video_roundtrips_through_library_activation_and_instance_snapshot() {
    let state = tempfile::tempdir().unwrap();
    for (extension, header) in [
        ("webm", &b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm"[..]),
        ("mp4", &b"\x00\x00\x00\x14ftypisom\0\0\0\0mp42"[..]),
    ] {
        let source = state.path().join(format!("clip-{extension}.{extension}"));
        std::fs::write(&source, header).unwrap();
        let draft = create_dream_skin_theme_from_image(&source, state.path()).unwrap();
        let stored = load_stored_dream_skin_theme(state.path(), &draft.config.id).unwrap();
        assert_eq!(std::fs::read(&stored.image_path).unwrap(), header);
        let activation = prepare_dream_skin_activation(state.path(), &stored).unwrap();
        let settings = BackendSettings {
            codex_app_dream_skin_theme_config: activation.config,
            codex_app_dream_skin_image_path: activation.active_image_path,
            ..Default::default()
        };
        let target = tempfile::tempdir().unwrap();
        let copy = prepare_instance_theme_snapshot(state.path(), target.path(), &settings).unwrap();
        assert_eq!(std::fs::read(copy.active_image_path).unwrap(), header);
        std::fs::write(&stored.image_path, b"not video").unwrap();
        assert!(prepare_dream_skin_activation(state.path(), &stored).is_err());
    }
}

#[test]
fn video_import_rejects_wrong_container_and_over_limit() {
    let state = tempfile::tempdir().unwrap();
    let spoof = state.path().join("image.mp4");
    write_test_png(&spoof);
    assert!(create_dream_skin_theme_from_image(&spoof, state.path()).is_err());
    let large = state.path().join("large.webm");
    std::fs::File::create(&large).unwrap().set_len(16 * 1024 * 1024 + 1).unwrap();
    assert!(create_dream_skin_theme_from_image(&large, state.path()).is_err());
}

#[test]
fn saving_and_renaming_never_changes_theme_id() {
    let temp = tempfile::tempdir().unwrap();
    let draft = stored_test_draft(temp.path(), "stable-id", "Before");
    save_dream_skin_theme(temp.path(), &draft).unwrap();

    let renamed = rename_dream_skin_theme(temp.path(), "stable-id", "After").unwrap();

    assert_eq!(renamed.id, "stable-id");
    let stored = load_stored_dream_skin_theme(temp.path(), "stable-id").unwrap();
    assert_eq!(stored.config.name, "After");
}

#[test]
fn save_rejects_path_traversal_id() {
    let temp = tempfile::tempdir().unwrap();
    let mut draft = stored_test_draft(temp.path(), "safe", "Safe");
    draft.config.id = "../escape".into();

    let error = save_dream_skin_theme(temp.path(), &draft).unwrap_err();

    assert!(error.to_string().contains("theme id"));
    assert!(!temp.path().join("dream-skin/escape").exists());
}

#[test]
fn failed_update_preserves_existing_theme_pack() {
    let temp = tempfile::tempdir().unwrap();
    let original = stored_test_draft(temp.path(), "stable-id", "Before");
    save_dream_skin_theme(temp.path(), &original).unwrap();
    let mut broken = original.clone();
    broken.config.name = "After".into();
    broken.image_path = temp
        .path()
        .join("missing.png")
        .to_string_lossy()
        .into_owned();

    assert!(save_dream_skin_theme(temp.path(), &broken).is_err());
    let stored = load_stored_dream_skin_theme(temp.path(), "stable-id").unwrap();
    assert_eq!(stored.config.name, "Before");
}

#[test]
fn delete_rejects_builtin_current_and_unknown_files() {
    let temp = tempfile::tempdir().unwrap();
    let draft = stored_test_draft(temp.path(), "current", "Current");
    save_dream_skin_theme(temp.path(), &draft).unwrap();
    let dir = temp.path().join("dream-skin/themes/current");

    assert!(delete_dream_skin_theme(temp.path(), "builtin", Some("current")).is_err());
    assert!(delete_dream_skin_theme(temp.path(), "current", Some("current")).is_err());

    std::fs::write(dir.join("keep.txt"), b"unknown").unwrap();
    assert!(delete_dream_skin_theme(temp.path(), "current", None).is_err());
    assert!(dir.join("keep.txt").exists());
}

#[test]
fn unreadable_settings_block_deletion_of_the_active_theme() {
    let temp = tempfile::tempdir().unwrap();
    let draft = stored_test_draft(temp.path(), "selected", "Selected");
    save_dream_skin_theme(temp.path(), &draft).unwrap();
    let path = temp.path().join("settings.json");
    let store = SettingsStore::new(path.clone());
    let mut settings = store.load().unwrap();
    settings.codex_app_dream_skin_enabled = true;
    settings.codex_app_dream_skin_theme_config = draft.config.clone();
    store.save(&settings).unwrap();
    assert!(delete_dream_skin_theme_with_settings(temp.path(), &store, "selected").is_err());
    std::fs::write(&path, b"{").unwrap();
    assert!(delete_dream_skin_theme_with_settings(temp.path(), &store, "selected").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"{");
    let stored = load_stored_dream_skin_theme(temp.path(), "selected").unwrap();
    assert_eq!(stored.config.name, "Selected");
    assert!(Path::new(&stored.image_path).is_file());
}

#[test]
fn prepare_activation_does_not_replace_current_image_on_failure() {
    let temp = tempfile::tempdir().unwrap();
    let active_dir = temp.path().join("dream-skin/theme");
    std::fs::create_dir_all(&active_dir).unwrap();
    std::fs::write(active_dir.join("current.png"), b"before").unwrap();
    let mut draft = stored_test_draft(temp.path(), "missing", "Missing");
    draft.image_path = temp
        .path()
        .join("does-not-exist.png")
        .to_string_lossy()
        .into_owned();

    let error = prepare_dream_skin_activation(temp.path(), &draft).unwrap_err();

    assert!(error.to_string().contains("does-not-exist.png"));
    assert_eq!(
        std::fs::read(active_dir.join("current.png")).unwrap(),
        b"before"
    );
}

#[test]
fn prepare_activation_copies_theme_into_current_slot() {
    let temp = tempfile::tempdir().unwrap();
    let draft = stored_test_draft(temp.path(), "ready", "Ready");

    let activation = prepare_dream_skin_activation(temp.path(), &draft).unwrap();

    assert_eq!(activation.config.id, "ready");
    assert!(Path::new(&activation.active_image_path).is_file());
    assert!(
        Path::new(&activation.active_image_path).starts_with(temp.path().join("dream-skin/theme"))
    );
}

#[test]
fn save_rejects_css_injection_in_color_fields() {
    let temp = tempfile::tempdir().unwrap();
    let mut draft = stored_test_draft(temp.path(), "unsafe-color", "Unsafe Color");
    draft
        .config
        .colors
        .get_or_insert_with(codex_plus_core::settings::DreamSkinColors::default)
        .accent = "red; background:url(file:///secret)".into();

    let error = save_dream_skin_theme(temp.path(), &draft).unwrap_err();

    assert!(error.to_string().contains("theme color"));
    assert!(!temp.path().join("dream-skin/themes/unsafe-color").exists());
}

#[test]
fn save_rejects_invalid_style_preset() {
    let temp = tempfile::tempdir().unwrap();
    let mut draft = stored_test_draft(temp.path(), "unsafe-style", "Unsafe Style");
    draft.config.style_preset = "../../outside".into();

    let error = save_dream_skin_theme(temp.path(), &draft).unwrap_err();

    assert!(error.to_string().contains("style preset"));
    assert!(!temp.path().join("dream-skin/themes/unsafe-style").exists());
}

#[test]
fn activated_stored_theme_is_not_reported_as_modified() {
    let temp = tempfile::tempdir().unwrap();
    let draft = stored_test_draft(temp.path(), "stable", "Stable");
    save_dream_skin_theme(temp.path(), &draft).unwrap();
    let stored = load_stored_dream_skin_theme(temp.path(), "stable").unwrap();
    let activation = prepare_dream_skin_activation(temp.path(), &stored).unwrap();
    let mut settings = BackendSettings::default();
    settings.codex_app_dream_skin_theme_config = activation.config;
    settings.codex_app_dream_skin_image_path = activation.active_image_path;

    let library = list_dream_skin_themes(temp.path(), &settings).unwrap();
    let active = library.themes.iter().find(|item| item.active).unwrap();

    assert_eq!(active.id, "stable");
    assert!(!active.modified);
}

#[test]
fn scan_ignores_symbolic_link_theme_directory() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("external-theme");
    std::fs::create_dir_all(&target).unwrap();
    let themes = temp.path().join("dream-skin/themes");
    std::fs::create_dir_all(&themes).unwrap();
    let link = themes.join("linked-theme");
    if create_directory_symlink(&target, &link).is_err() {
        return;
    }

    let library = list_dream_skin_themes(temp.path(), &BackendSettings::default()).unwrap();

    assert!(!library.themes.iter().any(|item| item.id == "linked-theme"));
}

#[cfg(windows)]
fn create_directory_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(target, link)
}

#[cfg(unix)]
fn create_directory_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[test]
fn editing_builtin_replaces_in_place_and_hands_over_active_theme() {
    let temp = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    store
        .update(serde_json::json!({
            "codexAppDreamSkinEnabled": true,
            "codexAppDreamSkinPaused": false,
        }))
        .unwrap();

    let mut edited_config = DreamSkinThemeConfig::default();
    edited_config.tagline = "就地修改后的标语".into();
    let draft = DreamSkinThemeDraft {
        config: edited_config,
        image_path: String::new(),
        builtin: true,
    };

    let outcome =
        save_dream_skin_theme_with_settings(temp.path(), &store, &draft, true).unwrap();

    assert_eq!(outcome.library.themes.len(), 1);
    assert!(outcome.library.builtin_hidden);
    let only = &outcome.library.themes[0];
    assert_eq!(only.kind, DreamSkinThemeKind::Stored);
    assert!(!only.builtin);
    assert_eq!(only.name, "Dream Skin");
    assert_ne!(only.id, DreamSkinThemeConfig::default().id);
    assert_eq!(only.id, outcome.summary.id);
    assert!(only.active);
    assert!(only.modified);

    let saved_settings = store.load().unwrap();
    assert!(saved_settings.codex_app_dream_skin_builtin_hidden);
    assert_eq!(saved_settings.codex_app_dream_skin_theme_config.id, only.id);
    let stored = load_stored_dream_skin_theme(temp.path(), &only.id).unwrap();
    assert_eq!(stored.config.tagline, "就地修改后的标语");
}

#[test]
fn editing_non_active_builtin_replaces_in_place_without_stealing_active_theme() {
    let temp = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    let other = stored_test_draft(temp.path(), "sakura", "Sakura");
    save_dream_skin_theme(temp.path(), &other).unwrap();
    let activation = prepare_dream_skin_activation(temp.path(), &other).unwrap();
    store
        .update(serde_json::json!({
            "codexAppDreamSkinEnabled": true,
            "codexAppDreamSkinThemeConfig": serde_json::to_value(&activation.config).unwrap(),
            "codexAppDreamSkinImagePath": activation.active_image_path,
        }))
        .unwrap();

    let mut edited_config = DreamSkinThemeConfig::default();
    edited_config.tagline = "备用版本".into();
    let draft = DreamSkinThemeDraft {
        config: edited_config,
        image_path: String::new(),
        builtin: true,
    };

    let outcome =
        save_dream_skin_theme_with_settings(temp.path(), &store, &draft, true).unwrap();

    assert_eq!(outcome.library.themes.len(), 2);
    assert!(!outcome.library.themes.iter().any(|item| item.builtin));
    assert!(outcome.library.builtin_hidden);
    let active = outcome
        .library
        .themes
        .iter()
        .find(|item| item.active)
        .unwrap();
    assert_eq!(active.id, "sakura");
    assert!(outcome.library.themes.iter().any(|item| item.id == outcome.summary.id && !item.active));
}

#[test]
fn renaming_builtin_replaces_in_place_and_hands_over_active_theme() {
    let temp = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    store
        .update(serde_json::json!({
            "codexAppDreamSkinEnabled": true,
            "codexAppDreamSkinPaused": false,
        }))
        .unwrap();

    let outcome = rename_dream_skin_theme_with_settings(
        temp.path(),
        &store,
        &DreamSkinThemeConfig::default().id,
        "我的柔光",
    )
    .unwrap();

    assert_eq!(outcome.library.themes.len(), 1);
    assert!(outcome.library.builtin_hidden);
    let only = &outcome.library.themes[0];
    assert_eq!(only.kind, DreamSkinThemeKind::Stored);
    assert!(!only.builtin);
    assert_eq!(only.name, "我的柔光");
    assert!(only.active);
    assert!(!only.modified);
    let saved_settings = store.load().unwrap();
    assert_eq!(saved_settings.codex_app_dream_skin_theme_config.id, only.id);
    assert_eq!(saved_settings.codex_app_dream_skin_theme_config.name, "我的柔光");

    // 重命名正在使用的 stored 主题也不应误报为已修改。
    let renamed_again =
        rename_dream_skin_theme_with_settings(temp.path(), &store, &only.id, "极光工作台").unwrap();
    let active = &renamed_again.library.themes[0];
    assert_eq!(active.id, only.id);
    assert_eq!(active.name, "极光工作台");
    assert!(active.active);
    assert!(!active.modified);
}

#[test]
fn delete_builtin_allowed_when_disabled_or_paused_and_blocked_when_in_use() {
    let temp = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));

    // 全新用户未启用皮肤，默认配置等于内置主题（active=true），必须允许删除。
    let library = delete_dream_skin_theme_with_settings(
        temp.path(),
        &store,
        &DreamSkinThemeConfig::default().id,
    )
    .unwrap();
    assert!(library.themes.is_empty());
    assert!(library.builtin_hidden);
    assert!(store.load().unwrap().codex_app_dream_skin_builtin_hidden);

    // 恢复后再测暂停态：同样允许删除。
    let restored = restore_builtin_dream_skin_theme(temp.path(), &store).unwrap();
    assert_eq!(restored.themes.len(), 1);
    assert!(!restored.builtin_hidden);
    store
        .update(serde_json::json!({
            "codexAppDreamSkinEnabled": true,
            "codexAppDreamSkinPaused": true,
        }))
        .unwrap();
    let paused_deleted =
        delete_dream_skin_theme_with_settings(temp.path(), &store, "builtin").unwrap();
    assert!(paused_deleted.themes.is_empty());
    assert!(paused_deleted.builtin_hidden);

    // 恢复并启用且未暂停（正在使用内置主题）：禁止删除。
    restore_builtin_dream_skin_theme(temp.path(), &store).unwrap();
    store
        .update(serde_json::json!({
            "codexAppDreamSkinEnabled": true,
            "codexAppDreamSkinPaused": false,
        }))
        .unwrap();
    assert!(
        delete_dream_skin_theme_with_settings(
            temp.path(),
            &store,
            &DreamSkinThemeConfig::default().id
        )
        .is_err()
    );

    // 切换到另一个 stored 主题后，内置主题允许删，而正在使用的 stored 主题禁止删。
    let other = stored_test_draft(temp.path(), "night-owl", "Night Owl");
    save_dream_skin_theme(temp.path(), &other).unwrap();
    let activation = prepare_dream_skin_activation(temp.path(), &other).unwrap();
    store
        .update(serde_json::json!({
            "codexAppDreamSkinThemeConfig": serde_json::to_value(&activation.config).unwrap(),
            "codexAppDreamSkinImagePath": activation.active_image_path,
        }))
        .unwrap();
    let after_delete_builtin =
        delete_dream_skin_theme_with_settings(temp.path(), &store, "dream-neutral").unwrap();
    assert_eq!(after_delete_builtin.themes.len(), 1);
    assert_eq!(after_delete_builtin.themes[0].id, "night-owl");
    assert!(after_delete_builtin.builtin_hidden);
    assert!(delete_dream_skin_theme_with_settings(temp.path(), &store, "night-owl").is_err());

    // 关闭皮肤后删除上次选中的 stored 主题：应成功且不冒出 active-unsaved。
    store
        .update(serde_json::json!({ "codexAppDreamSkinEnabled": false }))
        .unwrap();
    let after_delete_stored =
        delete_dream_skin_theme_with_settings(temp.path(), &store, "night-owl").unwrap();
    assert!(after_delete_stored.themes.is_empty());
    assert!(after_delete_stored.builtin_hidden);
}

#[test]
fn hidden_builtin_suppresses_unsaved_when_disabled_but_shows_when_enabled_and_active() {
    let temp = tempfile::tempdir().unwrap();
    let mut settings = BackendSettings::default();
    settings.codex_app_dream_skin_builtin_hidden = true;

    // 皮肤未启用：空列表，不冒出 active-unsaved。
    let disabled = list_dream_skin_themes(temp.path(), &settings).unwrap();
    assert!(disabled.themes.is_empty());
    assert!(disabled.builtin_hidden);

    // 皮肤已启用且正在使用内置默认配置：照常显示内置主题。
    settings.codex_app_dream_skin_enabled = true;
    settings.codex_app_dream_skin_paused = false;
    let enabled = list_dream_skin_themes(temp.path(), &settings).unwrap();
    assert_eq!(enabled.themes.len(), 1);
    assert_eq!(enabled.themes[0].kind, DreamSkinThemeKind::Builtin);
    assert!(enabled.themes[0].active);
    assert!(!enabled.builtin_hidden);
}

#[test]
fn hidden_builtin_sorts_all_stored_themes_and_restores_cleanly() {
    let temp = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    write_theme_pack(temp.path(), "zulu", "zulu", "Zulu");
    write_theme_pack(temp.path(), "alpha", "alpha", "Alpha");
    store
        .update(serde_json::json!({ "codexAppDreamSkinBuiltinHidden": true }))
        .unwrap();

    let hidden = list_dream_skin_themes(temp.path(), &store.load().unwrap()).unwrap();
    let names: Vec<&str> = hidden.themes.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(names, vec!["Alpha", "Zulu"]);
    assert!(hidden.builtin_hidden);

    let restored = restore_builtin_dream_skin_theme(temp.path(), &store).unwrap();
    let restored_names: Vec<&str> = restored.themes.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(restored_names, vec!["Dream Skin", "Alpha", "Zulu"]);
    assert!(!restored.builtin_hidden);
}

#[test]
fn legacy_settings_without_builtin_hidden_deserialize_false_and_reserved_ids_rejected() {
    let legacy: BackendSettings = serde_json::from_str("{}").unwrap();
    assert!(!legacy.codex_app_dream_skin_builtin_hidden);

    let temp = tempfile::tempdir().unwrap();
    let mut reserved = stored_test_draft(temp.path(), "dream-neutral", "Reserved");
    assert!(save_dream_skin_theme(temp.path(), &reserved).is_err());
    reserved.config.id = "builtin".into();
    assert!(save_dream_skin_theme(temp.path(), &reserved).is_err());
}

#[test]
fn stale_default_active_image_does_not_spawn_unsaved_theme() {
    let temp = tempfile::tempdir().unwrap();
    let mut settings = BackendSettings::default();
    settings.codex_app_dream_skin_enabled = true;
    settings.codex_app_dream_skin_image_path = temp.path().join("gone.png").to_string_lossy().into();

    let library = list_dream_skin_themes(temp.path(), &settings).unwrap();

    let builtin = library.themes.iter().find(|item| item.builtin).unwrap();
    assert!(builtin.active);
    assert!(!library.themes.iter().any(|item| item.kind == DreamSkinThemeKind::ActiveUnsaved));
}

#[test]
fn activation_recovers_missing_image_from_stored_theme() {
    let temp = tempfile::tempdir().unwrap();
    let stored = stored_test_draft(temp.path(), "night-desk", "Night Desk");
    save_dream_skin_theme(temp.path(), &stored).unwrap();
    let stale = DreamSkinThemeDraft {
        config: stored.config.clone(),
        image_path: temp.path().join("dream-skin/theme/current.missing").to_string_lossy().into(),
        builtin: false,
    };

    let activation = prepare_dream_skin_activation(temp.path(), &stale).unwrap();

    assert!(Path::new(&activation.active_image_path).is_file());
    assert!(activation.active_image_path.contains("current."));
}

#[test]
fn activation_with_missing_image_falls_back_to_builtin_config() {
    let temp = tempfile::tempdir().unwrap();
    let stale = DreamSkinThemeDraft {
        config: DreamSkinThemeConfig::default(),
        image_path: temp.path().join("dream-skin/theme/current.missing").to_string_lossy().into(),
        builtin: false,
    };

    let activation = prepare_dream_skin_activation(temp.path(), &stale).unwrap();

    assert!(activation.active_image_path.is_empty());
    assert!(!temp.path().join("dream-skin/theme").exists());
}

#[test]
fn activation_with_missing_custom_image_reports_clear_error() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = DreamSkinThemeConfig::default();
    config.id = "orphan-theme".into();
    config.name = "Orphan".into();
    let stale = DreamSkinThemeDraft {
        config,
        image_path: temp.path().join("no-such-image.png").to_string_lossy().into(),
        builtin: false,
    };

    let error = prepare_dream_skin_activation(temp.path(), &stale).unwrap_err();

    assert!(error.to_string().contains("image is missing"));
}

#[test]
fn external_missing_image_errors_even_when_stored_theme_exists() {
    let temp = tempfile::tempdir().unwrap();
    let stored = stored_test_draft(temp.path(), "night-desk", "Night Desk");
    save_dream_skin_theme(temp.path(), &stored).unwrap();
    let stale = DreamSkinThemeDraft {
        config: stored.config.clone(),
        image_path: temp.path().join("chosen-but-gone.png").to_string_lossy().into(),
        builtin: false,
    };

    let error = prepare_dream_skin_activation(temp.path(), &stale).unwrap_err();

    assert!(error.to_string().contains("chosen-but-gone.png"));
    // 外部路径失效不得静默改用存档图片，托管 current.* 槽位保持不变。
    let slots: Vec<_> = std::fs::read_dir(temp.path().join("dream-skin/theme"))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    assert!(slots.iter().all(|name| name == "themes"));
}

#[test]
fn empty_image_path_error_message_has_no_trailing_space() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = DreamSkinThemeConfig::default();
    config.id = "empty-path-theme".into();
    config.name = "Empty Path".into();
    let stale = DreamSkinThemeDraft {
        config,
        image_path: String::new(),
        builtin: false,
    };

    let error = prepare_dream_skin_activation(temp.path(), &stale).unwrap_err();

    assert!(error.to_string().ends_with("is missing"));
}

#[test]
fn stale_builtin_image_path_blocks_delete_and_handover_edit() {
    let temp = tempfile::tempdir().unwrap();
    let store = SettingsStore::new(temp.path().join("settings.json"));
    store
        .update(serde_json::json!({
            "codexAppDreamSkinEnabled": true,
            "codexAppDreamSkinThemeConfig": DreamSkinThemeConfig::default(),
            "codexAppDreamSkinImagePath": temp.path().join("gone.png").to_string_lossy(),
        }))
        .unwrap();

    // 失效路径下仍视为正在使用内置主题：删除必须被拒绝。
    let error = delete_dream_skin_theme_with_settings(temp.path(), &store, "builtin").unwrap_err();
    assert!(error.to_string().contains("cannot be deleted"));
    let reloaded = store.load().unwrap();
    assert!(!reloaded.codex_app_dream_skin_builtin_hidden);

    // 就地重命名内置主题：新主题接替当前主题身份。
    let renamed = rename_dream_skin_theme_with_settings(temp.path(), &store, "builtin", "Renamed").unwrap();
    let active = renamed
        .library
        .themes
        .iter()
        .find(|item| item.active)
        .unwrap();
    assert_eq!(active.name, "Renamed");
    let after = store.load().unwrap();
    assert_eq!(after.codex_app_dream_skin_theme_config.id, active.id);
    assert_ne!(
        after.codex_app_dream_skin_theme_config.id,
        DreamSkinThemeConfig::default().id
    );
}
