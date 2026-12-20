use codex_plus_core::assets::injection_script_with_settings;
use codex_plus_core::settings::{BackendSettings, SettingsStore};
use serde_json::{Value, json};

const RETIRED_KEYS: &[&str] = &[
    "codexAppFastStartup",
    "codexAppNativeMenuLocalization",
    "codexAppZedRemoteOpen",
    "zedRemoteOpenStrategy",
    "zedRemoteProjectRegistryEnabled",
    "zedRemoteSyncToZedSettings",
    "codexAppUpstreamWorktreeCreate",
];

fn old_settings() -> Value {
    json!({
        "codexAppFastStartup": true,
        "codexAppForceChineseLocale": true, "codexAppNativeMenuLocalization": true,
        "codexAppZedRemoteOpen": true, "zedRemoteOpenStrategy": "addToFocusedWorkspace",
        "zedRemoteProjectRegistryEnabled": true, "zedRemoteSyncToZedSettings": true,
        "codexAppUpstreamWorktreeCreate": true, "codexAppNativeMenuPlacement": true,
        "codexAppStepwiseEnabled": true, "dictation": {"enabled": true},
        "preservedUnknownSetting": "keep",
    })
}

#[test]
fn retired_features_are_ignored_when_loading_old_settings() {
    let settings: BackendSettings = serde_json::from_value(old_settings()).unwrap();
    let serialized = serde_json::to_value(&settings).unwrap();
    for key in RETIRED_KEYS {
        assert!(serialized.get(*key).is_none(), "{key}");
    }
    assert!(settings.codex_app_native_menu_placement);
    assert!(settings.codex_app_stepwise_enabled);
    assert!(settings.dictation.enabled);
}

#[test]
fn updates_discard_retired_fields_and_preserve_other_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    std::fs::write(&path, serde_json::to_vec(&old_settings()).unwrap()).unwrap();
    let store = SettingsStore::new(path.clone());
    let updated = store.update(old_settings()).unwrap();
    let raw: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for key in RETIRED_KEYS {
        assert!(raw.get(*key).is_none(), "{key}");
    }
    assert_eq!(raw["preservedUnknownSetting"], "keep");
    assert!(updated.codex_app_native_menu_placement);
    assert!(updated.codex_app_stepwise_enabled);
    assert!(updated.dictation.enabled);
}

#[test]
fn force_chinese_locale_defaults_to_off() {
    let settings = BackendSettings::default();
    assert_eq!(settings.codex_app_force_chinese_locale, "off");

    let json = serde_json::to_value(&settings).expect("serialize default settings");
    assert_eq!(
        json.get("codexAppForceChineseLocale")
            .and_then(|v| v.as_str()),
        Some("off"),
        "default BackendSettings JSON should include codexAppForceChineseLocale = \"off\""
    );
    assert!(
        json.get("codexAppFastStartup").is_none(),
        "fast startup stays retired"
    );
}

#[test]
fn force_chinese_locale_missing_from_old_json_defaults_to_off() {
    let json = serde_json::json!({
        "codexAppPath": "",
        "enhancementsEnabled": true,
    });

    let parsed: BackendSettings = serde_json::from_value(json)
        .expect("old settings JSON without codexAppForceChineseLocale should still load");
    assert_eq!(
        parsed.codex_app_force_chinese_locale, "off",
        "用户从没设过这个选项，升级后不该被替他们改成强制语言"
    );
}

#[test]
fn force_chinese_locale_migrates_legacy_bool_and_whitelists_strings() {
    // 旧版布尔：true → zh-CN（当年的行为就是强制简中）、false → off。
    let legacy_on: BackendSettings = serde_json::from_value(json!({
        "codexAppForceChineseLocale": true
    }))
    .expect("legacy bool true should migrate");
    assert_eq!(legacy_on.codex_app_force_chinese_locale, "zh-CN");
    let legacy_off: BackendSettings = serde_json::from_value(json!({
        "codexAppForceChineseLocale": false
    }))
    .expect("legacy bool false should migrate");
    assert_eq!(legacy_off.codex_app_force_chinese_locale, "off");

    // 白名单之外的字符串一律回 off。
    for bad in ["zh-HK", "zh", "", "SYSTEM", "tw"] {
        let parsed: BackendSettings = serde_json::from_value(json!({
            "codexAppForceChineseLocale": bad
        }))
        .unwrap();
        assert_eq!(parsed.codex_app_force_chinese_locale, "off", "bad value {bad:?}");
    }

    // 字串值域各自原样保留。
    for good in ["off", "system", "zh-CN", "zh-TW"] {
        let parsed: BackendSettings = serde_json::from_value(json!({
            "codexAppForceChineseLocale": good
        }))
        .unwrap();
        assert_eq!(parsed.codex_app_force_chinese_locale, good);
    }
}

#[test]
fn partial_updates_accept_legacy_locale_flags_and_ignore_invalid_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let store = SettingsStore::new(path.clone());

    for (input, expected) in [
        (json!("zh-TW"), "zh-TW"),
        (json!("unsupported"), "zh-TW"),
        (Value::Null, "zh-TW"),
        (json!(true), "zh-CN"),
        (json!(false), "off"),
        (json!("system"), "system"),
    ] {
        let updated = store
            .update(json!({"codexAppForceChineseLocale": input}))
            .unwrap();
        assert_eq!(updated.codex_app_force_chinese_locale, expected, "{input}");
        let raw: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["codexAppForceChineseLocale"], expected, "{input}");
    }
}

#[test]
fn force_chinese_locale_strings_round_trip_through_json() {
    for value in ["off", "system", "zh-CN", "zh-TW"] {
        let mut settings = BackendSettings::default();
        settings.codex_app_force_chinese_locale = value.to_string();

        let json = serde_json::to_value(&settings).expect("serialize");
        assert_eq!(
            json.get("codexAppForceChineseLocale")
                .and_then(|v| v.as_str()),
            Some(value)
        );

        let parsed: BackendSettings =
            serde_json::from_value(json).expect("deserialize codexAppForceChineseLocale");
        assert_eq!(parsed.codex_app_force_chinese_locale, value);
    }
}

#[test]
fn force_chinese_locale_config_follows_the_select() {
    let mut settings = BackendSettings::default();
    settings.codex_app_force_chinese_locale = "off".to_string();
    assert_eq!(
        codex_plus_core::assets::force_chinese_locale_config(&settings),
        json!({ "enabled": false, "locale": null })
    );

    // 跟随系统：开着强制但 locale 为 null（写入 localeOverride = null）。
    settings.codex_app_force_chinese_locale = "system".to_string();
    assert_eq!(
        codex_plus_core::assets::force_chinese_locale_config(&settings),
        json!({ "enabled": true, "locale": null })
    );

    settings.codex_app_force_chinese_locale = "zh-CN".to_string();
    assert_eq!(
        codex_plus_core::assets::force_chinese_locale_config(&settings),
        json!({ "enabled": true, "locale": "zh-CN" })
    );

    settings.codex_app_force_chinese_locale = "zh-TW".to_string();
    assert_eq!(
        codex_plus_core::assets::force_chinese_locale_config(&settings),
        json!({ "enabled": true, "locale": "zh-TW" })
    );

    // 归一化后的异常值按 off 处理（normalize 是私有函数，这里直接测公开的归一化函数）。
    assert_eq!(
        codex_plus_core::settings::normalize_force_chinese_locale("bogus"),
        "off"
    );
}

#[test]
fn force_chinese_locale_legacy_bool_migrates_to_zh_cn_in_injection() {
    // 旧设置里的 true 迁移成 zh-CN，注入产物不变（还是当年那份简中强制配置）。
    let settings: BackendSettings = serde_json::from_value(old_settings()).unwrap();
    assert_eq!(settings.codex_app_force_chinese_locale, "zh-CN");
    let script = injection_script_with_settings(0, &settings);
    assert!(script.contains("window.__CODEX_PLUS_FORCE_CHINESE_LOCALE__ = {\"enabled\":true,\"locale\":\"zh-CN\"}"));
    assert!(script.contains("installCodexPlusForceChineseLocale"));
    // 撤下后没有回来：清理 shim 和快速启动都不得再出现在产物里。
    assert!(!script.contains("restoreCodexPlusManagedLocale"));
    assert!(!script.contains("__CODEX_PLUS_FAST_STARTUP__"));
    assert!(!script.contains("__codexPlusFastStartupInstalled"));
    assert!(!script.contains("statsigTimeoutMs"));
}

#[test]
fn force_chinese_locale_zh_tw_is_injected_with_zh_tw_locale() {
    let mut settings = BackendSettings::default();
    settings.codex_app_force_chinese_locale = "zh-TW".to_string();
    let script = injection_script_with_settings(0, &settings);
    assert!(script.contains("window.__CODEX_PLUS_FORCE_CHINESE_LOCALE__ = {\"enabled\":true,\"locale\":\"zh-TW\"}"));

    settings.codex_app_force_chinese_locale = "system".to_string();
    let script = injection_script_with_settings(0, &settings);
    assert!(script.contains("window.__CODEX_PLUS_FORCE_CHINESE_LOCALE__ = {\"enabled\":true,\"locale\":null}"));
}

#[test]
fn force_chinese_locale_is_injected_and_fast_startup_is_not() {
    let settings: BackendSettings = serde_json::from_value(old_settings()).unwrap();
    let script = injection_script_with_settings(0, &settings);
    assert!(script.contains("window.__CODEX_PLUS_FORCE_CHINESE_LOCALE__ = {\"enabled\":true,\"locale\":\"zh-CN\"}"));
    assert!(script.contains("installCodexPlusForceChineseLocale"));
    // 撤下后没有回来：清理 shim 和快速启动都不得再出现在产物里。
    assert!(!script.contains("restoreCodexPlusManagedLocale"));
    assert!(!script.contains("__CODEX_PLUS_FAST_STARTUP__"));
    assert!(!script.contains("__codexPlusFastStartupInstalled"));
    assert!(!script.contains("statsigTimeoutMs"));
}
