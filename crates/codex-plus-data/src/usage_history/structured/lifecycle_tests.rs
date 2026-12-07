use super::*;

pub(super) static SERIAL: Mutex<()> = Mutex::new(());

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Query) {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    fs::create_dir_all(home.join("sessions")).unwrap();
    let home = fs::canonicalize(home).unwrap();
    let settings = root.path().join("settings.json");
    fs::write(
        &settings,
        r#"{"usageHistoryEnabled":true,"relayProfiles":[]}"#,
    )
    .unwrap();
    let options = Query::parse(&json!({}), Local::now().date_naive()).unwrap();
    (root, home, settings, options)
}

fn settled(home: &Path, settings: &Path, options: &Query) -> Value {
    settled_request(home, settings, options, &json!({}))
}

pub(super) fn settled_request(
    home: &Path,
    settings: &Path,
    options: &Query,
    request: &Value,
) -> Value {
    let mode = request["tokenSnapshot"] == true && !options.include_activity;
    for _ in 0..1000 {
        let response = query_with_settings(home, options, request, settings.to_owned());
        if response["scan"]["processing"] == false {
            if response["complete"] == true {
                return response;
            }
            // 采集器并发写缓存时允许本轮 partial，等待重试后的完整快照。
            if let Some(cache) = homes().lock().unwrap().get(&(home.to_owned(), mode)) {
                cache.lock().unwrap().refreshed = None;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!(
        "isolated index did not settle: {}",
        query_with_settings(home, options, request, settings.to_owned())
    );
}

#[test]
fn disabled_query_creates_no_index_or_cache() {
    let _serial = SERIAL.lock().unwrap();
    let (root, home, settings, options) = fixture();
    fs::write(&settings, r#"{"usageHistoryEnabled":false}"#).unwrap();
    let response = query_with_settings(&home, &options, &json!({}), settings);
    assert_eq!(response["enabled"], false);
    assert!(
        !homes()
            .lock()
            .unwrap()
            .keys()
            .any(|(path, _)| path == &home)
    );
    assert!(!root.path().join("usage-history").exists());
}

#[test]
fn execution_query_uses_the_same_permission_and_background_index() {
    let _serial = SERIAL.lock().unwrap();
    let (root, home, settings, options) = fixture();
    let now = Local::now().timestamp_millis();
    let request = json!({"startAt":now-1000,"endAt":now+1000});
    let key = (home.clone(), false);
    fs::write(&settings, r#"{"usageHistoryEnabled":false}"#).unwrap();
    let response = query_executions_with_settings(&home, &request, settings.clone());
    assert_eq!(response["enabled"], false);
    assert!(!homes().lock().unwrap().contains_key(&key));
    assert!(!root.path().join("usage-history").exists());

    fs::write(
        &settings,
        r#"{"usageHistoryEnabled":true,"relayProfiles":[]}"#,
    )
    .unwrap();
    let _ = query_executions_with_settings(&home, &request, settings.clone());
    let cache = homes().lock().unwrap()[&key].clone();
    assert_eq!(settled(&home, &settings, &options)["complete"], true);
    let persistent_key = (home.clone(), true);
    let persistent = json!({"tokenSnapshot":true});
    assert_eq!(
        settled_request(&home, &settings, &options, &persistent)["tokenReader"],
        "sqlite"
    );
    let persistent_cache = homes().lock().unwrap()[&persistent_key].clone();
    let response = query_executions_with_settings(&home, &request, settings);
    assert_eq!(response["status"], "ok");
    assert_eq!(response["items"], json!([]));
    assert_eq!(response["summary"]["total"], 0);
    {
        let homes = homes().lock().unwrap();
        assert!(Arc::ptr_eq(&cache, &homes[&key]));
        assert!(Arc::ptr_eq(&persistent_cache, &homes[&persistent_key]));
    }
    clear(&home);
}

#[test]
fn execution_detail_reuses_list_version_but_not_its_permission() {
    let _serial = SERIAL.lock().unwrap();
    let (_root, home, settings, options) = fixture();
    let now = Local::now();
    let session = "00000000-0000-4000-8000-000000000001";
    let row = |kind, payload| json!({"type":kind,"timestamp":now.to_rfc3339(),"payload":payload});
    let rows = [
        row("session_meta", json!({"id":session})),
        row("response_item", json!({"type":"function_call","call_id":"one","name":"query","arguments":"content-example"})),
        row("response_item", json!({"type":"function_call_output","call_id":"one","output":"result-example"})),
    ];
    fs::write(
        home.join("sessions/rollout-detail-fixture.jsonl"),
        rows.iter().map(|row| format!("{row}\n")).collect::<String>(),
    ).unwrap();
    let list_request = json!({"startAt":now.timestamp_millis()-1000,"endAt":now.timestamp_millis()+1000});
    assert_eq!(settled(&home, &settings, &options)["complete"], true);
    let page = query_executions_with_settings(&home, &list_request, settings.clone());
    assert_eq!(page["items"][0]["id"], "one");
    assert!(!page.to_string().contains("content-example"));
    let request = json!({"sessionId":session,"id":"one","revision":page["revision"]});
    assert_eq!(execution_detail::query(&home, &settings, &request)["permission"], "execution-detail");
    fs::write(&settings, r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true}"#).unwrap();
    let response = execution_detail::query(&home, &settings, &request);
    assert_eq!(response["status"], "ok", "{response}");
    assert_eq!(response["detail"]["input"], "content-example");
    assert_eq!(response["detail"]["output"], json!(["result-example"]));
    let mut forged = request.clone();
    forged["path"] = json!("outside.jsonl");
    assert_eq!(execution_detail::query(&home, &settings, &forged)["status"], "unavailable");
    fs::write(&settings, r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":false}"#).unwrap();
    let response = execution_detail::query(&home, &settings, &request);
    assert_eq!(response["permission"], "execution-detail");
    assert!(response.get("detail").is_none());
    fs::write(&settings, r#"{"usageHistoryEnabled":false,"usageExecutionDetailEnabled":true}"#).unwrap();
    assert_eq!(execution_detail::query(&home, &settings, &request)["permission"], "history");
    clear(&home);
}

#[test]
fn idle_expiry_releases_index_and_clear_joins_inflight_worker() {
    let _serial = SERIAL.lock().unwrap();
    let (_root, home, settings, options) = fixture();
    assert_eq!(settled(&home, &settings, &options)["complete"], true);
    let key = (home.clone(), false);
    let cache = homes().lock().unwrap()[&key].clone();
    let weak = Arc::downgrade(&cache);
    cache.lock().unwrap().touched = Instant::now() - IDLE_TIMEOUT - Duration::from_secs(1);
    assert!(evict_idle(&key, &cache));
    drop(cache);
    assert!(weak.upgrade().is_none());
    assert!(collectors().lock().unwrap().contains_key(&home));
    let _ = query_with_settings(&home, &options, &json!({}), settings);
    clear(&home);
    assert!(
        !homes()
            .lock()
            .unwrap()
            .keys()
            .any(|(path, _)| path == &home)
    );
    assert!(!collectors().lock().unwrap().contains_key(&home));
}

#[test]
fn enabled_recording_captures_without_a_history_query_and_stops_when_disabled() {
    use fs2::FileExt;
    use std::io::Write;

    let _serial = SERIAL.lock().unwrap();
    let _request_log = codex_plus_core::request_log::request_log_test_guard();
    let (root, home, settings, options) = fixture();
    let request_log = root.path().join("requests.jsonl");
    let request = |id: &str| {
        let at = Local::now().timestamp_millis();
        json!({"id":id,"threadId":"00000000-0000-4000-8000-000000000001",
            "model":"provider/model","upstreamModel":"model","relayId":"provider","relayName":"Provider",
            "success":true,"state":"success","statusCode":200,"timestampMs":at,"startedAtMs":at-100,
            "attempts":1,"autoRetries":0,"finalResponseEvidence":"final-response-v1","finalResponseId":id,
            "usage":{"inputTokens":100,"outputTokens":10,"cachedTokens":20,"cachedTokensKnown":true}})
    };
    fs::write(&request_log, format!("{}\n", request("before-query"))).unwrap();
    codex_plus_core::request_log::set_request_log_path_for_tests(Some(request_log.clone()));
    let started = sync_provider_capture(&home, &settings);
    codex_plus_core::request_log::set_request_log_path_for_tests(None);
    started.unwrap();
    assert!(
        !homes()
            .lock()
            .unwrap()
            .keys()
            .any(|(path, _)| path == &home)
    );
    let storage = provider_cache::storage_dir(&home, &settings);
    let captured = |id: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if storage.join("usage-provider-cache.sqlite").exists() {
                let db = rusqlite::Connection::open_with_flags(
                    storage.join("usage-provider-cache.sqlite"),
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .unwrap();
                let found = db.query_row(
                    "SELECT count(*) FROM completed_proxy_requests r
                     JOIN completed_proxy_request_extra e USING(id)
                     WHERE r.id=?1 AND json_extract(r.data,'$.relayId')='provider'
                     AND json_extract(e.data,'$.final_response_id')=?1
                     AND json_extract(e.data,'$.cached_tokens_known')=1",
                    [id],
                    |row| row.get::<_, i64>(0),
                );
                if matches!(found, Ok(1)) {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "request {id} was not captured");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    captured("before-query");
    let lock = File::open(storage.join("usage-provider-collector.lock")).unwrap();
    assert!(lock.try_lock_exclusive().is_err());
    sync_provider_capture(&home, &settings).unwrap();
    assert!(lock.try_lock_exclusive().is_err());
    assert_eq!(settled(&home, &settings, &options)["complete"], true);
    let key = (home.clone(), false);
    let cache = homes().lock().unwrap()[&key].clone();
    cache.lock().unwrap().touched = Instant::now() - IDLE_TIMEOUT - Duration::from_secs(1);
    assert!(evict_idle(&key, &cache));
    let mut log = fs::OpenOptions::new()
        .append(true)
        .open(&request_log)
        .unwrap();
    writeln!(log, "{}", request("after-idle")).unwrap();
    drop(log);
    captured("after-idle");
    fs::write(&settings, r#"{"usageHistoryEnabled":false}"#).unwrap();
    sync_provider_capture(&home, &settings).unwrap();
    assert!(!collectors().lock().unwrap().contains_key(&home));
    lock.try_lock_exclusive().unwrap();
}

#[test]
fn cursor_and_activity_payloads_require_explicit_opt_in() {
    let _serial = SERIAL.lock().unwrap();
    let (_root, home, settings, options) = fixture();
    let response = settled(&home, &settings, &options);
    assert_eq!(response["accountingVersion"], 2);
    assert!(response.get("sessionCursors").is_none());
    assert!(response.get("activityRecords").is_none());
    let request = json!({"includeActivity":true,"includeSessionCursors":true});
    let options = Query::parse(&request, Local::now().date_naive()).unwrap();
    let response = query_with_settings(&home, &options, &request, settings);
    assert!(response["activityRecords"].is_array());
    assert!(response["sessionCursors"].is_array());
    clear(&home);
}

#[test]
fn invalid_scope_and_half_open_time_bounds_are_rejected() {
    let _serial = SERIAL.lock().unwrap();
    let (_root, home, settings, options) = fixture();
    for request in [
        json!({"scopeSessionId":"not-a-session"}),
        json!({"startAt":20}),
        json!({"startAt":20,"endAt":10}),
    ] {
        assert_eq!(
            query_with_settings(&home, &options, &request, settings.clone())["status"],
            "unavailable"
        );
    }
    assert!(
        !homes()
            .lock()
            .unwrap()
            .keys()
            .any(|(path, _)| path == &home)
    );
}

#[test]
fn reader_modes_share_their_home_slot_and_only_idle_homes_are_evicted() {
    let _serial = SERIAL.lock().unwrap();
    let (_first, home_a, settings_a, options) = fixture();
    let (_second, home_b, settings_b, _) = fixture();
    let (_third, home_c, settings_c, _) = fixture();
    let persistent = json!({"tokenSnapshot":true});
    let legacy = json!({"includeActivity":true});
    let activity = Query::parse(&legacy, Local::now().date_naive()).unwrap();
    assert_eq!(
        settled_request(&home_a, &settings_a, &options, &persistent)["tokenReader"],
        "sqlite"
    );
    assert_eq!(
        settled_request(&home_a, &settings_a, &activity, &legacy)["tokenReader"],
        "legacy"
    );
    let (a_sqlite, a_legacy) = {
        let caches = homes().lock().unwrap();
        (
            caches[&(home_a.clone(), true)].clone(),
            caches[&(home_a.clone(), false)].clone(),
        )
    };
    // 模拟第一个 Home 的两个读取器正在扫描，第二个 Home 仍须能建立自己的缓存。
    a_sqlite.lock().unwrap().active = true;
    a_legacy.lock().unwrap().active = true;
    assert_eq!(
        settled_request(&home_b, &settings_b, &options, &persistent)["tokenReader"],
        "sqlite"
    );
    assert_eq!(
        settled_request(&home_b, &settings_b, &activity, &legacy)["tokenReader"],
        "legacy"
    );
    let (b_sqlite, b_legacy) = {
        let caches = homes().lock().unwrap();
        assert_eq!(caches.len(), 4);
        assert!(Arc::ptr_eq(&caches[&(home_a.clone(), true)], &a_sqlite));
        assert!(Arc::ptr_eq(&caches[&(home_a.clone(), false)], &a_legacy));
        (
            caches[&(home_b.clone(), true)].clone(),
            caches[&(home_b.clone(), false)].clone(),
        )
    };
    // 两个 Home 各有一个工作中的读取器，不能只回收某个空闲模式。
    a_legacy.lock().unwrap().active = false;
    b_legacy.lock().unwrap().active = true;
    assert_eq!(
        query_with_settings(&home_c, &options, &persistent, settings_c.clone())["status"],
        "unavailable"
    );
    assert_eq!(homes().lock().unwrap().len(), 4);
    b_legacy.lock().unwrap().active = false;
    assert!(!b_sqlite.lock().unwrap().active);
    assert_eq!(
        settled_request(&home_c, &settings_c, &options, &persistent)["tokenReader"],
        "sqlite"
    );
    {
        let caches = homes().lock().unwrap();
        assert!(Arc::ptr_eq(&caches[&(home_a.clone(), true)], &a_sqlite));
        assert!(Arc::ptr_eq(&caches[&(home_a.clone(), false)], &a_legacy));
        assert!(!caches.keys().any(|(path, _)| path == &home_b));
    }
    a_sqlite.lock().unwrap().active = false;
    for home in [&home_a, &home_b, &home_c] {
        clear(home);
    }
}

#[test]
fn token_snapshot_is_opt_in_and_activity_and_rollback_keep_the_legacy_reader() {
    let _serial = SERIAL.lock().unwrap();
    let (_root, home, settings, options) = fixture();
    let storage = provider_cache::storage_dir(&home, &settings);
    let database = storage.join(super::super::TOKEN_SNAPSHOT_DB);
    let legacy = settled(&home, &settings, &options);
    assert_eq!(legacy["tokenReader"], "legacy");
    assert!(!database.exists());

    let request = json!({"tokenSnapshot":true});
    let persistent = settled_request(&home, &settings, &options, &request);
    assert_eq!(persistent["tokenReader"], "sqlite");
    assert_eq!(persistent["days"], legacy["days"]);
    assert!(database.is_file());
    let cache = homes().lock().unwrap()[&(home.clone(), true)].clone();
    let activity = json!({"tokenSnapshot":true,"includeActivity":true});
    let activity_options = Query::parse(&activity, Local::now().date_naive()).unwrap();
    let response = settled_request(&home, &settings, &activity_options, &activity);
    assert_eq!(response["tokenReader"], "legacy");
    assert!(response["activityRecords"].is_array());
    assert_eq!(settled(&home, &settings, &options)["tokenReader"], "legacy");
    assert!(Arc::ptr_eq(
        &cache,
        &homes().lock().unwrap()[&(home.clone(), true)]
    ));
    clear(&home);
    assert!(
        !homes()
            .lock()
            .unwrap()
            .keys()
            .any(|(path, _)| path == &home)
    );
    assert!(database.is_file());
    drop(cache);

    let db = rusqlite::Connection::open(&database).unwrap();
    db.pragma_update(None, "user_version", 99).unwrap();
    drop(db);
    let before = fs::read(&database).unwrap();
    let fallback = settled_request(&home, &settings, &options, &request);
    assert_eq!(fallback["tokenReader"], "legacy");
    assert_eq!(
        fallback["tokenSnapshotError"],
        "unsupported Token snapshot version 99"
    );
    assert_eq!(fallback["days"], legacy["days"]);
    clear(&home);
    assert_eq!(fs::read(&database).unwrap(), before);
}

#[test]
fn history_query_exposes_legacy_days_only_when_requested() {
    let _serial = SERIAL.lock().unwrap();
    let (_root, home, settings, options) = fixture();
    let native = settled(&home, &settings, &options);
    let directory = provider_cache::storage_dir(&home, &settings);
    fs::create_dir_all(&directory).unwrap();
    let legacy = json!({
        "version":1,"capturedAt":"2026-11-10T04:00:00Z","scope":"all","coverage":"partial",
        "days":{"2026-11-09":{
            "date":"2026-11-09","usage":{"inputTokens":80,"outputTokens":20},
            "recordCount":1,"models":[],"breakdowns":[],"legacyStatus":{}
        }}
    });
    fs::write(
        directory.join("daily-legacy-summary.json"),
        serde_json::to_vec(&legacy).unwrap(),
    )
    .unwrap();
    let without = query_with_settings(&home, &options, &json!({}), settings.clone());
    assert!(without.get("legacyDays").is_none());
    let request = json!({"includeLegacySummary":true,"from":"2026-11-09","to":"2026-11-09"});
    let options = Query::parse(&request, Local::now().date_naive()).unwrap();
    let response = query_with_settings(&home, &options, &request, settings.clone());
    assert_eq!(response["days"], native["days"]);
    assert_eq!(response["complete"], native["complete"]);
    assert_eq!(response["legacyDays"], legacy["days"]);
    assert_eq!(response["legacyCapturedAt"], legacy["capturedAt"]);
    assert_eq!(response["legacyStatus"]["coverage"], "partial");
    let scoped = json!({
        "includeLegacySummary":true,
        "scopeSessionId":"00000000-0000-4000-8000-000000000001"
    });
    let options = Query::parse(&scoped, Local::now().date_naive()).unwrap();
    let response = query_with_settings(&home, &options, &scoped, settings.clone());
    assert!(response.get("legacyDays").is_none());
    clear(&home);
    fs::write(&settings, r#"{"usageHistoryEnabled":false}"#).unwrap();
    let response = query_with_settings(
        &home,
        &options,
        &json!({"includeLegacySummary":true}),
        settings,
    );
    assert_eq!(response["enabled"], false);
    assert!(response.get("legacyDays").is_none());
}
