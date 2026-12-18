// 「请求避震」（协议代理自动重试）设置：默认值、旧 settings.json 的读入与保留、部分更新白名单与落盘夹取。
//
// 与旧的容量自动重试设置测试同样，这里刻意同时覆盖 `store.save()`（管理器整份保存）
// 和 `store.update()`（注入层 `/settings/set` 的部分更新白名单）：漏登记
// merge_known_setting_fields 的键会 HTTP 200 但值不变，必须由测试守住。
use codex_plus_core::settings::{BackendSettings, SettingsStore};
use serde_json::json;

#[test]
fn proxy_auto_retry_defaults_to_off_and_missing_keys_stay_off() {
    // #3336：2.9.0 移除后恢复，默认关闭；其余参数保持 2.8.0 的默认值。
    let defaults = BackendSettings::default();
    assert!(!defaults.protocol_proxy_auto_retry);
    assert_eq!(defaults.protocol_proxy_auto_retry_max_attempts, 5);
    assert_eq!(defaults.protocol_proxy_auto_retry_interval_seconds, 2);
    assert_eq!(defaults.protocol_proxy_auto_retry_total_wait_seconds, 120);
    assert_eq!(defaults.protocol_proxy_auto_retry_mode, "streaming");
    assert_eq!(defaults.protocol_proxy_auto_retry_commit_delay_ms, 1000);
    let raw = serde_json::to_value(&defaults).unwrap();
    assert_eq!(raw["protocolProxyAutoRetry"], json!(false));
    assert_eq!(raw["protocolProxyAutoRetryMaxAttempts"], json!(5));
    assert_eq!(raw["protocolProxyAutoRetryIntervalSeconds"], json!(2));
    assert_eq!(raw["protocolProxyAutoRetryTotalWaitSeconds"], json!(120));
    assert_eq!(raw["protocolProxyAutoRetryCommitDelayMs"], json!(1000));

    // 没有这些键的 settings.json（新装，或 2.9.0 保存时已经丢掉）：补默认值，开关是关的。
    let settings: BackendSettings = serde_json::from_value(json!({
        "enhancementsEnabled": true,
        "codexAppThreadIdBadge": true,
    }))
    .unwrap();
    assert!(!settings.protocol_proxy_auto_retry);
    assert_eq!(settings.protocol_proxy_auto_retry_max_attempts, 5);
    assert_eq!(settings.protocol_proxy_auto_retry_interval_seconds, 2);
    assert_eq!(settings.protocol_proxy_auto_retry_total_wait_seconds, 120);
    assert_eq!(settings.protocol_proxy_auto_retry_mode, "streaming");
    assert_eq!(settings.protocol_proxy_auto_retry_commit_delay_ms, 1000);
    assert!(settings.codex_app_thread_id_badge);
}

#[test]
fn old_settings_with_auto_retry_keys_are_read_and_kept_on_save() {
    // 旧配置缺少等待上限时补默认值；已存在的重试设置整份保存、部分更新后仍保留。
    let old = r#"{"providerSyncEnabled":false,"protocolProxyAutoRetry":true,"protocolProxyAutoRetryMaxAttempts":3,"protocolProxyAutoRetryIntervalSeconds":4,"protocolProxyAutoRetryStatusCodes":[429,503],"protocolProxyAutoRetryMode":"buffered","protocolProxyAutoRetryCommitDelayMs":1500,"customField":1}"#;
    let assert_kept = |saved: &serde_json::Value| {
        assert_eq!(saved["protocolProxyAutoRetry"], json!(true), "{saved}");
        assert_eq!(saved["protocolProxyAutoRetryMaxAttempts"], json!(3));
        assert_eq!(saved["protocolProxyAutoRetryIntervalSeconds"], json!(4));
        assert_eq!(saved["protocolProxyAutoRetryStatusCodes"], json!([429, 503]));
        assert_eq!(saved["protocolProxyAutoRetryMode"], json!("buffered"));
        assert_eq!(saved["protocolProxyAutoRetryCommitDelayMs"], json!(1500));
        assert_eq!(saved["customField"], json!(1));
    };
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let store = SettingsStore::new(path.clone());
    std::fs::write(&path, old).unwrap();
    let loaded = store.load().unwrap();
    assert!(loaded.protocol_proxy_auto_retry);
    assert_eq!(loaded.protocol_proxy_auto_retry_max_attempts, 3);
    assert_eq!(loaded.protocol_proxy_auto_retry_status_codes, vec![429, 503]);
    assert_eq!(loaded.protocol_proxy_auto_retry_mode, "buffered");
    store.save(&loaded).unwrap();
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_kept(&saved);
    assert_eq!(saved["protocolProxyAutoRetryTotalWaitSeconds"], json!(120));

    // 只改别的键的部分更新也不能把它们丢掉。
    std::fs::write(&path, old).unwrap();
    store.update(json!({ "providerSyncEnabled": true })).unwrap();
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["providerSyncEnabled"], json!(true));
    assert_kept(&saved);
    assert_eq!(
        store
            .load()
            .unwrap()
            .protocol_proxy_auto_retry_total_wait_seconds,
        120
    );
}

#[test]
fn proxy_auto_retry_round_trips_through_partial_updates() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let store = SettingsStore::new(path.clone());

    let mut settings = BackendSettings::default();
    settings.protocol_proxy_auto_retry = false;
    settings.protocol_proxy_auto_retry_max_attempts = 3;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;
    settings.protocol_proxy_auto_retry_total_wait_seconds = 240;
    settings.protocol_proxy_auto_retry_commit_delay_ms = 2500;
    store.save(&settings).unwrap();
    let loaded = store.load().unwrap();
    assert!(!loaded.protocol_proxy_auto_retry);
    assert_eq!(loaded.protocol_proxy_auto_retry_max_attempts, 3);
    assert_eq!(loaded.protocol_proxy_auto_retry_interval_seconds, 0);
    assert_eq!(loaded.protocol_proxy_auto_retry_total_wait_seconds, 240);
    assert_eq!(loaded.protocol_proxy_auto_retry_commit_delay_ms, 2500);

    // 四个键都要真正写进去，证明 merge 白名单里都有。
    store
        .update(json!({
            "protocolProxyAutoRetry": true,
            "protocolProxyAutoRetryMaxAttempts": 7,
            "protocolProxyAutoRetryIntervalSeconds": 9,
            "protocolProxyAutoRetryTotalWaitSeconds": 300,
            "protocolProxyAutoRetryMode": "buffered",
            "protocolProxyAutoRetryCommitDelayMs": 0,
        }))
        .unwrap();
    let updated = store.load().unwrap();
    assert!(updated.protocol_proxy_auto_retry);
    assert_eq!(updated.protocol_proxy_auto_retry_max_attempts, 7);
    assert_eq!(updated.protocol_proxy_auto_retry_interval_seconds, 9);
    assert_eq!(updated.protocol_proxy_auto_retry_total_wait_seconds, 300);
    assert_eq!(updated.protocol_proxy_auto_retry_mode, "buffered");
    assert_eq!(updated.protocol_proxy_auto_retry_commit_delay_ms, 0);

    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["protocolProxyAutoRetry"], json!(true));
    assert_eq!(raw["protocolProxyAutoRetryMaxAttempts"], json!(7));
    assert_eq!(raw["protocolProxyAutoRetryIntervalSeconds"], json!(9));
    assert_eq!(raw["protocolProxyAutoRetryTotalWaitSeconds"], json!(300));
    assert_eq!(raw["protocolProxyAutoRetryMode"], json!("buffered"));
    assert_eq!(raw["protocolProxyAutoRetryCommitDelayMs"], json!(0));
    // 只改这三个键不该动到别的字段。
    assert!(raw["codexAppThreadScrollRestore"].as_bool().unwrap());
}

#[test]
fn proxy_auto_retry_ranges_are_clamped_on_load_and_update() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let mut raw = serde_json::to_value(BackendSettings::default()).unwrap();
    raw["protocolProxyAutoRetryMaxAttempts"] = json!(999);
    raw["protocolProxyAutoRetryIntervalSeconds"] = json!(999);
    raw["protocolProxyAutoRetryTotalWaitSeconds"] = json!(9999);
    raw["protocolProxyAutoRetryCommitDelayMs"] = json!(99999);
    std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();

    let store = SettingsStore::new(path.clone());
    let loaded = store.load().unwrap();
    assert_eq!(loaded.protocol_proxy_auto_retry_max_attempts, 20);
    assert_eq!(loaded.protocol_proxy_auto_retry_interval_seconds, 30);
    assert_eq!(loaded.protocol_proxy_auto_retry_total_wait_seconds, 3600);
    assert_eq!(loaded.protocol_proxy_auto_retry_commit_delay_ms, 10000);

    let updated = store
        .update(json!({
            "protocolProxyAutoRetryMaxAttempts": 1000,
            "protocolProxyAutoRetryIntervalSeconds": 1000,
            "protocolProxyAutoRetryTotalWaitSeconds": 0,
            "protocolProxyAutoRetryCommitDelayMs": 100000,
        }))
        .unwrap();
    assert_eq!(updated.protocol_proxy_auto_retry_max_attempts, 20);
    assert_eq!(updated.protocol_proxy_auto_retry_interval_seconds, 30);
    assert_eq!(updated.protocol_proxy_auto_retry_total_wait_seconds, 1);
    assert_eq!(updated.protocol_proxy_auto_retry_commit_delay_ms, 10000);

    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["protocolProxyAutoRetryMaxAttempts"], json!(20));
    assert_eq!(raw["protocolProxyAutoRetryIntervalSeconds"], json!(30));
    assert_eq!(raw["protocolProxyAutoRetryTotalWaitSeconds"], json!(1));
    assert_eq!(raw["protocolProxyAutoRetryCommitDelayMs"], json!(10000));
}

#[test]
fn legacy_streaming_mode_is_preserved_and_unknown_modes_fall_back() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let store = SettingsStore::new(path);

    store
        .update(json!({"protocolProxyAutoRetryMode": "streaming-legacy"}))
        .unwrap();
    assert_eq!(
        store.load().unwrap().protocol_proxy_auto_retry_mode,
        "streaming-legacy"
    );

    // 未知/旧值一律回落到默认的新流式模式，不能写坏配置。
    store
        .update(json!({"protocolProxyAutoRetryMode": "bogus"}))
        .unwrap();
    assert_eq!(
        store.load().unwrap().protocol_proxy_auto_retry_mode,
        "streaming"
    );
}

#[test]
fn proxy_auto_retry_status_codes_default_empty_and_normalize() {
    // 默认不重试任何 HTTP 状态码，旧 settings.json 升级后行为不变。
    assert!(BackendSettings::default()
        .protocol_proxy_auto_retry_status_codes
        .is_empty());
    let old: BackendSettings = serde_json::from_value(json!({})).unwrap();
    assert!(old.protocol_proxy_auto_retry_status_codes.is_empty());

    // 手改的坏值逐项丢弃，不能让整份设置读失败。
    let parsed: BackendSettings = serde_json::from_value(json!({
        "protocolProxyAutoRetryStatusCodes": [503, "429", 429, 200, 99999, -1, "abc", null],
    }))
    .unwrap();
    assert_eq!(parsed.protocol_proxy_auto_retry_status_codes, vec![429, 503]);
    let not_array: BackendSettings = serde_json::from_value(json!({
        "protocolProxyAutoRetryStatusCodes": "429",
    }))
    .unwrap();
    assert!(not_array.protocol_proxy_auto_retry_status_codes.is_empty());

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let store = SettingsStore::new(path.clone());
    let mut settings = BackendSettings::default();
    settings.protocol_proxy_auto_retry_status_codes = vec![502, 429, 429, 302];
    store.save(&settings).unwrap();
    assert_eq!(
        store.load().unwrap().protocol_proxy_auto_retry_status_codes,
        vec![429, 502]
    );

    // /settings/set 部分更新也要登记这个键，并且同样归一化。
    store
        .update(json!({"protocolProxyAutoRetryStatusCodes": [504, 500, 100]}))
        .unwrap();
    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["protocolProxyAutoRetryStatusCodes"], json!([500, 504]));
    store
        .update(json!({"protocolProxyAutoRetryStatusCodes": []}))
        .unwrap();
    assert!(store
        .load()
        .unwrap()
        .protocol_proxy_auto_retry_status_codes
        .is_empty());
}
