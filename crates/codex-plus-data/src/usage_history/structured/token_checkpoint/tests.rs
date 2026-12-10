use super::*;
use crate::usage_history::{
    TOKEN_SNAPSHOT_DB,
    structured::{
        Index, Query, REQUEST_SUPPLIER_PROOF, RETENTION_DAYS, RequestEvidence, Snapshot,
        index_budget::Budget, unknown_provider,
    },
};
use chrono::{DateTime, Local};
use rusqlite::{Connection, ErrorCode, config::DbConfig};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

const SESSION: &str = "00000000-0000-4000-8000-000000000010";

fn source_rows() -> Vec<Vec<u8>> {
    source_rows_on(NaiveDate::from_ymd_opt(2026, 1, 2).unwrap())
}

#[test]
fn exact_old_range_is_rebuilt_from_committed_archives_after_reopen() {
    use super::super::lifecycle_tests::{SERIAL, settled_request};
    let _serial = SERIAL.lock().unwrap();
    let fixture = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(fixture.path()).unwrap();
    let archives = home.join("archived_sessions");
    fs::create_dir(&archives).unwrap();
    let archive = archives.join(format!("rollout-2024-10-01T12-00-00-{SESSION}.jsonl.zst"));
    let other_copy = archives.join("rollout-original-copy.jsonl");
    let date = NaiveDate::from_ymd_opt(2024, 10, 1).unwrap();
    let mut rows = source_rows_on(date);
    let mut meta: Value = serde_json::from_slice(&rows[0]).unwrap();
    meta["payload"]["model_provider"] = json!("fixture-supplier");
    rows[0] = format!("{meta}\n").into_bytes();
    let usage = |(input, cached, output, reasoning)| {
        json!({"input_tokens":input,"cached_input_tokens":cached,"output_tokens":output,
            "reasoning_output_tokens":reasoning})
    };
    for (ordinal, total, last) in [
        (2, (53, 40, 5, 1), (53, 40, 5, 1)),
        (4, (153, 120, 15, 3), (100, 80, 10, 2)),
        (5, (153, 120, 15, 3), (100, 80, 10, 2)),
        (7, (156, 120, 17, 4), (3, 0, 2, 1)),
        (8, (158, 120, 18, 5), (2, 0, 1, 1)),
    ] {
        let row = json!({"type":"event_msg","timestamp":format!("{date}T12:{ordinal:02}:00Z"),
            "ordinal":ordinal,"payload":{"type":"token_count","info":{
                "total_token_usage":usage(total),"last_token_usage":usage(last)}}});
        rows[ordinal] = format!("{row}\n").into_bytes();
    }
    let raw = rows.concat();
    fs::write(&archive, zstd::bulk::compress(&raw, 1).unwrap()).unwrap();
    fs::write(&other_copy, &raw).unwrap();
    let settings = home.join("settings.json");
    fs::write(
        &settings,
        r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true,"relayProfiles":[]}"#,
    )
    .unwrap();
    fs::create_dir(home.join("sqlite")).unwrap();
    let preferred_db = Connection::open(home.join("sqlite").join("codex-dev.db")).unwrap();
    preferred_db
        .execute(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, archived INTEGER, rollout_path TEXT)",
            [],
        )
        .unwrap();
    let db = Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute(
        "CREATE TABLE threads(id TEXT PRIMARY KEY, archived INTEGER, rollout_path TEXT)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO threads VALUES (?1, 1, ?2)",
        (SESSION, archive.to_str().unwrap()),
    )
    .unwrap();
    let read = |request: Value| {
        let query = Query::parse(&request, Local::now().date_naive()).unwrap();
        settled_request(&home, &settings, &query, &request)
    };
    let plain = read(json!({"tokenSnapshot":true}));
    assert_eq!(plain["days"], json!([]));
    assert_eq!(plain["tokenReader"], "sqlite");
    let timestamp = |minute| {
        DateTime::parse_from_rfc3339(&format!("{date}T12:{minute:02}:00Z"))
            .unwrap()
            .timestamp_millis()
    };
    let scope = json!({
        "tokenSnapshot":true,"startAt":timestamp(4),"endAt":timestamp(7),
        "sessionId":SESSION,
    });
    let expected = read(scope.clone());
    assert_eq!(expected["tokenReader"], "sqlite");
    assert_eq!(expected["days"][0]["recordCount"], 1, "{expected}");
    assert_eq!(expected["days"][0]["usage"]["inputTokens"], 100);
    assert_eq!(expected["days"][0]["usage"]["cachedInputTokens"], 80);
    assert_eq!(expected["days"][0]["usage"]["outputTokens"], 10);
    assert_eq!(expected["days"][0]["usage"]["reasoningOutputTokens"], 2);
    assert_eq!(expected["days"][0]["usage"]["totalTokens"], 110);
    assert_eq!(expected["scan"]["bytesRead"], 0);

    fs::rename(&archive, home.join("saved-archive.zst")).unwrap();
    fs::rename(&other_copy, home.join("saved-original.jsonl")).unwrap();
    super::super::clear(&home);
    let reopened = read(scope.clone());
    assert_eq!(reopened["days"], expected["days"]);
    assert_eq!(reopened["scan"]["bytesRead"], 0);
    let different_day = read(json!({"tokenSnapshot":true,
        "startAt":timestamp(4) - 3 * 86_400_000,"endAt":timestamp(7) - 3 * 86_400_000}));
    assert_eq!(different_day["tokenReader"], "sqlite");
    assert_eq!(different_day["days"], json!([]));
    assert_eq!(different_day["scan"]["discoveredFiles"], 0, "{different_day}");
    let narrower = read(json!({"tokenSnapshot":true,
        "startAt":timestamp(7),"endAt":timestamp(8)}));
    assert_eq!(narrower["days"][0]["recordCount"], 1);
    assert_eq!(narrower["days"][0]["usage"]["totalTokens"], 5);
    assert_eq!(read(json!({"tokenSnapshot":true}))["days"], json!([]));

    preferred_db
        .execute(
            "INSERT INTO threads VALUES (?1, 0, ?2)",
            (SESSION, archive.to_str().unwrap()),
        )
        .unwrap();
    super::super::clear(&home);
    assert_eq!(read(scope.clone())["days"], json!([]));
    preferred_db
        .execute("DELETE FROM threads WHERE id=?1", [SESSION])
        .unwrap();
    super::super::clear(&home);
    assert_eq!(read(scope.clone())["days"], expected["days"]);

    db.execute("DELETE FROM threads WHERE id=?1", [SESSION])
        .unwrap();
    super::super::clear(&home);
    assert_eq!(read(scope)["days"], json!([]));
    super::super::clear(&home);
}

fn source_rows_on(date: NaiveDate) -> Vec<Vec<u8>> {
    let at = |minute| format!("{date}T12:{minute:02}:00Z");
    let counts = |[input, read, write, output, total]: [u64; 5]| {
        json!({
            "input_tokens": input, "cached_input_tokens": read, "cache_write_input_tokens": write,
            "output_tokens": output, "total_tokens": total,
        })
    };
    [
        json!({"type":"session_meta","timestamp":at(0),"ordinal":0,
            "payload":{"id":SESSION,"model_provider":"custom"}}),
        json!({"type":"turn_context","timestamp":at(1),"ordinal":1,
            "payload":{"model":"model-a","turn_id":"first"}}),
        json!({"type":"event_msg","timestamp":at(2),"ordinal":2,
            "payload":{"type":"token_count","info":{"total_token_usage":counts([10,40,3,5,58])}}}),
        json!({"type":"turn_context","timestamp":at(3),"ordinal":3,
            "payload":{"model":"model-b","turn_id":"second"}}),
        json!({"type":"event_msg","timestamp":at(4),"ordinal":4,
            "payload":{"type":"token_count","info":{"total_token_usage":counts([110,120,7,15,168])}}}),
        json!({"type":"event_msg","timestamp":at(5),"ordinal":5,
            "payload":{"type":"token_count","info":{"total_token_usage":counts([110,120,7,15,168])}}}),
        json!({"type":"turn_context","timestamp":at(6),"ordinal":6,
            "payload":{"model":"model-b\u{00e9}","turn_id":"third"}}),
        json!({"type":"event_msg","timestamp":at(7),"ordinal":7,
            "payload":{"type":"token_count","info":{"total_token_usage":{
                "input_tokens":3,"output_tokens":2},"last_token_usage":{
                "input_tokens":3,"output_tokens":2}}}}),
        json!({"type":"event_msg","timestamp":at(8),"ordinal":8,
            "payload":{"type":"token_count","info":{"total_token_usage":{
                "input_tokens":5,"cached_input_tokens":0,"output_tokens":3},"last_token_usage":{
                "input_tokens":2,"cached_input_tokens":0,"output_tokens":1}}}}),
    ]
    .into_iter()
    .map(|row| format!("{row}\n").into_bytes())
    .collect()
}

fn round_trip(state: &FileState) -> FileState {
    let (offset, checkpoint) = Checkpoint::capture(state);
    let bytes = serde_json::to_vec(&checkpoint).unwrap();
    serde_json::from_slice::<Checkpoint>(&bytes)
        .unwrap()
        .restore(offset, state.source_generation)
}

#[test]
fn sqlite_rechecks_a_late_historical_receipt_before_and_after_capture() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = fs::canonicalize(dir.path())?;
    let sessions = home.join("sessions");
    fs::create_dir(&sessions)?;
    let source = sessions.join("rollout-a.jsonl");
    let log = home.join("requests.jsonl");
    let settings = home.join("settings.json");
    let at = Local::now()
        .date_naive()
        .and_time(chrono::NaiveTime::MIN)
        .and_local_timezone(Local)
        .earliest()
        .unwrap()
        - chrono::TimeDelta::days(3)
        - chrono::TimeDelta::minutes(1);
    let receipt_at = at.to_rfc3339();
    let count_at =
        (at + chrono::TimeDelta::minutes(55)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let usage = json!({"input_tokens":100,"cached_input_tokens":20,"output_tokens":10,
        "reasoning_output_tokens":3,"total_tokens":110});
    let make_index = || Index {
        use_token_snapshot: true,
        settings_path: Some(settings.clone()),
        storage_dir: Some(home.join("snapshot")),
        ..Index::default()
    };
    let update = |index: &mut Index| {
        let snapshot = index.update_with_request_log(&home, &log);
        assert!(snapshot.token_reader, "{:?}", snapshot.token_snapshot_error);
        assert_eq!((snapshot.errors, snapshot.issues), (0, 0));
        snapshot
    };
    let rows = [
        json!({"type":"session_meta","timestamp":receipt_at,
            "payload":{"id":SESSION,"model_provider":"custom"}}),
        json!({"type":"turn_context","timestamp":receipt_at,
            "payload":{"turn_id":"turn-a","model":"model-a"}}),
        json!({"type":"token_usage_record","timestamp":receipt_at,
            "payload":{"thread_id":SESSION,"turn_id":"turn-a","response_id":"response-a",
                "usage":usage,"thread_token_usage":usage}}),
    ];
    fs::write(
        &source,
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>(),
    )?;
    let mut index = make_index();
    assert!(update(&mut index).events.is_empty());
    drop(index);
    writeln!(
        OpenOptions::new().append(true).open(&source)?,
        "{}",
        json!({"type":"event_msg","timestamp":count_at,
            "payload":{"type":"token_count","info":{"last_token_usage":usage,"total_token_usage":usage}}}),
    )?;
    let mut index = make_index();
    let original = update(&mut index).events.remove(0);
    assert!(unknown_provider(&original.provider));
    assert_eq!(original.timestamp, count_at);
    assert_eq!(
        original.native_response_id.as_ref().unwrap().delayed_at,
        Some(at.timestamp_millis())
    );
    let request = json!({"id":"request-a","threadId":SESSION,"model":"model-a","upstreamModel":"model-upstream",
        "relayId":"supplier-a","success":true,"state":"success","statusCode":200,
        "timestampMs":at.timestamp_millis(),"startedAtMs":at.timestamp_millis()-100,
        "attempts":1,"autoRetries":0,"finalResponseEvidence":"final-response-v1","finalResponseId":"response-a",
        "usage":{"inputTokens":100,"cachedTokens":20,"outputTokens":10}});
    fs::write(&log, format!("{request}\n"))?;
    let assert_attribution = |snapshot: Snapshot, assigned| {
        assert_eq!(snapshot.events.len(), 1);
        let event = &snapshot.events[0];
        if assigned {
            assert_eq!(event.provider, "supplier-a");
            assert_eq!(
                event.provider_source.as_deref(),
                Some(REQUEST_SUPPLIER_PROOF)
            );
        } else {
            assert!(unknown_provider(&event.provider), "{}", event.provider);
            assert_eq!(event.provider_source, None);
        }
        assert_eq!(
            (event.id, event.original_id),
            (original.id, original.original_id)
        );
        assert_eq!(
            (&event.model, &event.timestamp),
            (&original.model, &original.timestamp)
        );
        assert_eq!(
            (event.delta, event.last, event.total),
            (original.delta, original.last, original.total)
        );
    };
    let late = update(&mut index);
    assert_eq!(late.bytes_read, 0);
    assert_attribution(late, true);
    let request: RequestEvidence = serde_json::from_value(request)?;
    index
        .provider_cache
        .capture_proxy(std::slice::from_ref(&request))?;
    fs::rename(&log, home.join("past-requests.jsonl"))?;
    drop(index);
    let mut index = make_index();
    assert_attribution(update(&mut index), true);

    let mut conflict = request;
    conflict.relay_id = "supplier-conflict".into();
    index.provider_cache.capture_proxy(&[conflict])?;
    assert_attribution(update(&mut index), false);
    drop(index);
    assert_attribution(update(&mut make_index()), false);
    Ok(())
}

#[test]
fn sqlite_reconciles_late_terminal_cache_evidence_across_a_day_boundary() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = fs::canonicalize(dir.path())?;
    let sessions = home.join("sessions");
    fs::create_dir(&sessions)?;
    let source = sessions.join("rollout-receipt.jsonl");
    let log = home.join("requests.jsonl");
    let storage = home.join("snapshot");
    let day = Local::now().date_naive() - chrono::Days::new(3);
    let midnight = day
        .succ_opt()
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_local_timezone(Local)
        .earliest()
        .unwrap();
    let at = |seconds| (midnight + chrono::TimeDelta::seconds(seconds)).to_rfc3339();
    let count = json!({"input_tokens":100,"output_tokens":10});
    let receipt = |id, turn, cached| {
        let usage = json!({"input_tokens":100,"cached_input_tokens":cached,"output_tokens":10});
        json!({"type":"token_usage_record","timestamp":at(5),
            "payload":{"thread_id":SESSION,"turn_id":turn,"response_id":id,
            "usage":usage,"thread_token_usage":usage}})
    };
    let rows = [
        json!({"type":"session_meta","timestamp":at(-15),
            "payload":{"id":SESSION,"model_provider":"custom"}}),
        json!({"type":"turn_context","timestamp":at(-10),
            "payload":{"turn_id":"turn-a","model":"model-a"}}),
        json!({"type":"event_msg","timestamp":at(-5),
            "payload":{"type":"token_count","info":{"last_token_usage":count,"total_token_usage":count}}}),
    ];
    fs::write(
        &source,
        rows.iter().map(|row| format!("{row}\n")).collect::<String>(),
    )?;
    let read = |range| {
        let mut index = Index {
            use_token_snapshot: true,
            historical_days: range,
            settings_path: Some(home.join("settings.json")),
            storage_dir: Some(storage.clone()),
            ..Index::default()
        };
        let snapshot = index.update_with_request_log(&home, &log);
        assert!(snapshot.token_reader, "{:?}", snapshot.token_snapshot_error);
        assert_eq!(
            (snapshot.errors, snapshot.issues, snapshot.events.len()),
            (0, 0, 1)
        );
        snapshot.events.into_iter().next().unwrap()
    };
    let original = read(Some((day, day)));
    assert!(!original.delta.cached_known);
    let append = |row: Value| -> anyhow::Result<()> {
        writeln!(OpenOptions::new().append(true).open(&source)?, "{row}")?;
        Ok(())
    };
    append(receipt("wrong-turn", "turn-b", 99))?;
    append(receipt("response-a", "turn-a", 20))?;
    append(receipt("response-a", "turn-a", 20))?;

    for range in [None, Some((day, day))] {
        let repaired = read(range);
        assert_eq!((repaired.id, repaired.date), (original.id, day));
        assert_eq!(repaired.delta, Tokens::new(100, 20, 10));
    }
    let database = storage.join(TOKEN_SNAPSHOT_DB);
    let store = store::Store::open(&database)?;
    let key = source.as_os_str().as_encoded_bytes();
    let stored = store.observations(key)?;
    assert_eq!(stored.len(), 3);
    assert_eq!(stored[1].terminal_response.as_deref(), Some("response-a"));
    assert_eq!(stored[1].original_id, stored[2].original_id);
    assert!(stored[1].source_end < stored[2].source_end);
    assert_eq!(stored[0].delta, original.delta);
    for event_is_invalid in [true, false] {
        let mut target = stored[0].clone();
        let mut receipt = stored[1].clone();
        if event_is_invalid {
            target.timestamp = "invalid".into();
        } else {
            receipt.timestamp = "invalid".into();
        }
        assert!(!super::super::terminal_receipts::apply_receipt_counts(
            &mut target,
            &receipt
        ));
        assert_eq!(target.delta, original.delta);
    }

    // v3 预览库没有独立类型列；升级后数量和相邻日期回执仍完整。
    store.db.execute_batch(
        "ALTER TABLE token_observations DROP COLUMN is_terminal;
         PRAGMA user_version = 3;",
    )?;
    drop(store);
    let store = store::Store::open(&database)?;
    assert!(store.observations(key)? == stored);
    let (_, projected) = store
        .projection_source(key, (day, Some(day)), 1, 2)?
        .unwrap();
    assert_eq!(projected.metered_events(), 1);
    assert_eq!(projected.terminal_receipt_count, 2);
    assert!(
        store
            .projection_source(key, (day, Some(day)), 0, 2)?
            .is_none()
    );
    assert!(
        store
            .projection_source(key, (day, Some(day)), 1, 1)?
            .is_none()
    );
    drop(store);

    append(receipt("competing-response", "turn-a", 30))?;
    for range in [None, Some((day, day))] {
        let revoked = read(range);
        assert_eq!(revoked.id, original.id);
        assert_eq!(revoked.delta, original.delta);
    }
    Ok(())
}

#[test]
fn sqlite_mixed_cache_receipt_repairs_one_delta_and_withdraws_on_competition() -> anyhow::Result<()>
{
    for previous_cache in [60, 20] {
        let dir = tempfile::tempdir()?;
        let home = fs::canonicalize(dir.path())?;
        let sessions = home.join("sessions");
        fs::create_dir(&sessions)?;
        let source = sessions.join("rollout-mixed.jsonl");
        let storage = home.join("snapshot");
        let log = home.join("requests.jsonl");
        let at = Local::now() - chrono::TimeDelta::days(3);
        let time = |seconds| (at + chrono::TimeDelta::seconds(seconds)).to_rfc3339();
        let counts = |input, cache, output, total| {
            json!({"input_tokens":input,"cached_input_tokens":cache,"cache_write_input_tokens":0,
                "output_tokens":output,"total_tokens":total})
        };
        let last = counts(10, 20, 2, 32);
        let before = counts(50, previous_cache, 10, 90);
        let cumulative = counts(60, previous_cache + 20, 12, 122);
        let count = |seconds, last, total| {
            json!({"type":"event_msg","timestamp":time(seconds),"payload":{"type":"token_count",
                "info":{"last_token_usage":last,"total_token_usage":total}}})
        };
        let receipt = |id| {
            json!({"type":"token_usage_record","timestamp":time(2),
                "payload":{"thread_id":SESSION,"turn_id":"turn-a","response_id":id,
                    "usage":last,"thread_token_usage":cumulative}})
        };
        let rows = [
            json!({"type":"session_meta","payload":{"id":SESSION,"model_provider":"custom"}}),
            json!({"type":"turn_context","timestamp":time(0),"payload":{"turn_id":"turn-a","model":"fixture"}}),
            count(1, counts(5, 2, 1, 6), before),
            count(3, last.clone(), cumulative.clone()),
        ];
        fs::write(
            &source,
            rows.iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>(),
        )?;
        let read = || {
            let mut index = Index {
                use_token_snapshot: true,
                settings_path: Some(home.join("settings.json")),
                storage_dir: Some(storage.clone()),
                ..Index::default()
            };
            let snapshot = index.update_with_request_log(&home, &log);
            assert!(snapshot.token_reader, "{:?}", snapshot.token_snapshot_error);
            assert_eq!(
                (snapshot.errors, snapshot.issues, snapshot.events.len()),
                (0, 0, 2)
            );
            snapshot.events
        };
        let native = read();
        assert_eq!(native[1].delta.input_tokens, 10);
        assert_eq!(native[1].delta.total_tokens, 12);
        assert!(!native[1].delta.cached_known);
        assert_eq!(native[1].total.cached_known, previous_cache == 20);
        let append = |row| -> anyhow::Result<()> {
            writeln!(OpenOptions::new().append(true).open(&source)?, "{row}")?;
            Ok(())
        };
        append(receipt("response-a"))?;
        append(receipt("response-a"))?;
        let repaired = read();
        assert!(repaired[0] == native[0]);
        assert_eq!(repaired[1].id, native[1].id);
        assert_eq!(repaired[1].total, native[1].total);
        assert_eq!(repaired[1].delta, Tokens::new(30, 20, 2));
        assert!(read() == repaired);
        append(receipt("competing-response"))?;
        assert!(read() == native);
    }
    Ok(())
}

#[test]
fn sqlite_withdraws_only_the_affected_supplier_until_the_source_recovers() -> anyhow::Result<()> {
    check_supplier_recovery(true)
}

#[test]
fn sqlite_damaged_plain_replacement_preserves_the_gap_across_reopen() -> anyhow::Result<()> {
    check_supplier_recovery(false)
}

fn check_supplier_recovery(compressed: bool) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let home = fs::canonicalize(dir.path())?;
    let sessions = home.join("sessions");
    fs::create_dir(&sessions)?;
    let source = sessions.join(if compressed {
        "rollout-a.jsonl.zst"
    } else {
        "rollout-a.jsonl"
    });
    let log = home.join("requests.jsonl");
    let settings = home.join("settings.json");
    let at = Local::now() - chrono::TimeDelta::days(3);
    let timestamp = at.to_rfc3339();
    let usage = json!({"input_tokens":100,"cached_input_tokens":20,"output_tokens":10});
    let mut requests = String::new();
    let mut source_a = Vec::new();
    for (session, supplier) in [
        (SESSION, "a"),
        ("00000000-0000-4000-8000-000000000011", "b"),
    ] {
        let rows = [
            json!({"type":"session_meta","timestamp":timestamp,
                "payload":{"id":session,"model_provider":"custom"}}),
            json!({"type":"turn_context","timestamp":timestamp,
                "payload":{"turn_id":"fixture-turn","model":"model-a"}}),
            json!({"type":"event_msg","timestamp":timestamp,
                "payload":{"type":"token_count","info":{"last_token_usage":usage,"total_token_usage":usage}}}),
        ].iter().map(|row| format!("{row}\n")).collect::<String>();
        fs::write(
            sessions.join(format!("rollout-{supplier}-copy.jsonl")),
            &rows,
        )?;
        if supplier == "a" {
            source_a = if compressed {
                zstd::bulk::compress(rows.as_bytes(), 1)?
            } else {
                rows.into_bytes()
            };
            fs::write(&source, &source_a)?;
        }
        requests.push_str(&format!("{}\n", json!({
            "id":format!("request-{supplier}"),"threadId":session,"model":"model-a","upstreamModel":"model-a",
            "relayId":format!("supplier-{supplier}"),"success":true,"state":"success","statusCode":200,
            "timestampMs":at.timestamp_millis()-5,"startedAtMs":at.timestamp_millis()-100,
            "attempts":1,"autoRetries":0,"usage":{"inputTokens":100,"cachedTokens":20,"outputTokens":10}
        })));
    }
    fs::write(&log, requests)?;
    let make_index = || Index {
        use_token_snapshot: true,
        settings_path: Some(settings.clone()),
        storage_dir: Some(home.join("snapshot")),
        ..Index::default()
    };
    let update = |index: &mut Index| {
        let mut snapshot = index.update_with_request_log(&home, &log);
        assert!(snapshot.token_reader, "{:?}", snapshot.token_snapshot_error);
        assert_eq!(snapshot.events.len(), 2);
        snapshot.events.sort_by(|a, b| a.session.cmp(&b.session));
        snapshot
    };
    let query = Query::parse(&json!({"period":"all"}), Local::now().date_naive()).unwrap();
    let metering = |snapshot: &Snapshot| {
        let days = snapshot.usage_days(&query, None, None);
        assert_eq!(days.len(), 1);
        (
            days[0]["recordCount"].clone(),
            days[0]["usage"].clone(),
            days[0]["accountingFingerprint"].clone(),
        )
    };
    let mut index = make_index();
    let initial = update(&mut index);
    let totals = metering(&initial);
    assert_eq!(totals.0, 2);
    assert_eq!(totals.1["totalTokens"], 220);
    let original = initial.events;
    assert_eq!(original[0].provider, "supplier-a");
    assert_eq!(original[1].provider, "supplier-b");
    let unrelated = sessions.join("rollout-unidentified.jsonl.zst");
    fs::write(&unrelated, b"not zstd")?;
    let partial = update(&mut index);
    assert_eq!(partial.errors, 1);
    assert!(partial.events == original);
    assert_eq!(metering(&partial), totals);
    fs::rename(&unrelated, home.join("unidentified.jsonl.zst"))?;

    // 历史补证也不能绕过已知缺口；正常读取的供应商不受影响。
    let event = &original[0];
    let event_id: String = event.id.iter().map(|byte| format!("{byte:02x}")).collect();
    fs::write(
        home.join("usage-provider-evidence.json"),
        serde_json::to_vec(&json!({"version":1,"records":[{
            "eventId":event_id,"session":event.session,"timestamp":event.timestamp,
            "model":event.model,"role":event.role,"input":100,"output":10,"cached":20,
            "provider":"supplier-a","providerName":"Supplier A","source":"upstream-exact-bidirectional"
        }]}))?,
    )?;
    fs::write(&source, b"corrupt previously indexed source\n")?;
    let check_gap = |index: &mut Index| {
        let partial = update(index);
        assert_eq!(partial.errors, 1);
        assert_eq!(metering(&partial), totals);
        let affected = &partial.events[0];
        assert!(
            unknown_provider(&affected.provider),
            "{}",
            affected.provider
        );
        assert_eq!(affected.provider_source, None);
        assert_eq!(affected.id, original[0].id);
        assert_eq!(
            (affected.last, affected.delta, affected.total),
            (original[0].last, original[0].delta, original[0].total)
        );
        assert!(partial.events[1] == original[1]);
        assert!(!index.request_evidence.verified[&affected.id].rejected);
    };
    check_gap(&mut index);
    drop(index);
    let mut index = make_index();
    check_gap(&mut index);
    fs::write(&source, source_a)?;
    let restored = update(&mut index);
    assert_eq!(restored.errors, 0);
    assert!(restored.events == original);
    assert_eq!(metering(&restored), totals);
    drop(index);
    assert!(update(&mut make_index()).events == original);
    Ok(())
}

#[test]
fn unknown_snapshot_version_is_not_modified() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("token.sqlite");
    let db = Connection::open(&path).unwrap();
    db.pragma_update(None, "user_version", 5).unwrap();
    drop(db);
    let before = fs::read(&path).unwrap();
    let error = store::Store::open(&path).err().unwrap();
    assert_eq!(error.to_string(), "unsupported Token snapshot version 5");
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn unknown_wal_version_does_not_checkpoint_unmerged_data_on_open() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("token.sqlite");
    let wal = directory.path().join("token.sqlite-wal");
    let db = Connection::open(&path).unwrap();
    db.pragma_update(None, "journal_mode", "WAL").unwrap();
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    db.execute_batch(
        "CREATE TABLE future (entry TEXT);
         INSERT INTO future VALUES ('uncheckpointed');
         PRAGMA user_version = 5;",
    )
    .unwrap();
    drop(db);

    let main_before = fs::read(&path).unwrap();
    let wal_before = fs::read(&wal).unwrap();
    assert!(wal_before.len() > 32);
    let error = store::Store::open(&path).err().unwrap();
    assert_eq!(error.to_string(), "unsupported Token snapshot version 5");
    assert_eq!(fs::read(&path).unwrap(), main_before);
    assert_eq!(fs::read(&wal).unwrap(), wal_before);
}

#[test]
fn unversioned_database_with_existing_schema_is_not_modified() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("token.sqlite");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE unrelated (entry TEXT);")
        .unwrap();
    drop(db);
    let before = fs::read(&path).unwrap();
    let error = store::Store::open(&path).err().unwrap();
    assert_eq!(error.to_string(), "unversioned Token snapshot is not empty");
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn additive_payload_fields_do_not_change_counts_or_pending_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let path = fs::canonicalize(dir.path()).unwrap().join("rollout.jsonl");
    fs::write(&path, source_rows()[..3].concat()).unwrap();
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mut state = FileState::default();
    assert!(
        state
            .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    let event = &mut state.events[0];
    event.native_response_id = Some(NativeResponseIdentity {
        id: "fixture-response".into(),
        full_counts: false,
        delayed_at: Some(
            DateTime::parse_from_rfc3339("2026-01-02T11:07:30.001Z")
                .unwrap()
                .timestamp_millis(),
        ),
    });
    event.provider_source = Some(REQUEST_SUPPLIER_PROOF.into());
    event.legacy_identity = Some(Box::new(LegacyIdentity {
        id: event.original_id,
        session: event.session.clone(),
        role: event.role.clone(),
    }));
    let mut observation = serde_json::to_value(Observation::capture(event)).unwrap();
    assert!(observation.get("provider_source").is_some());
    assert!(observation.get("legacy_identity").is_some());
    observation["future_metadata"] = json!({"present":true});
    let decoded: Observation = serde_json::from_value(observation).unwrap();
    let restored = decoded
        .into_event(
            event.id,
            event.original_id,
            event.session.clone(),
            event.source_end,
        )
        .unwrap();
    assert!(restored == *event);

    // Earlier payloads encoded missing optional evidence explicitly as null.
    event.provider_source = None;
    event.legacy_identity = None;
    let mut observation = serde_json::to_value(Observation::capture(event)).unwrap();
    assert!(observation.get("provider_source").is_none());
    assert!(observation.get("legacy_identity").is_none());
    observation["provider_source"] = Value::Null;
    observation["legacy_identity"] = Value::Null;
    let restored = serde_json::from_value::<Observation>(observation)
        .unwrap()
        .into_event(
            event.id,
            event.original_id,
            event.session.clone(),
            event.source_end,
        )
        .unwrap();
    assert!(restored == *event);

    let db = dir.path().join("tokens.sqlite");
    let mut store = store::Store::open(&db).unwrap();
    store.save(b"rollout.jsonl", None, &state).unwrap();
    drop(store);
    let reopened = store::Store::open(&db).unwrap();
    assert!(reopened.observations(b"rollout.jsonl").unwrap() == state.events);

    let (offset, checkpoint) = Checkpoint::capture(&state);
    let mut data = serde_json::to_value(checkpoint).unwrap();
    data.as_object_mut()
        .unwrap()
        .remove("scope_parent_candidates");
    data["future_metadata"] = json!(true);
    let decoded: Checkpoint = serde_json::from_value(data).unwrap();
    let restored = decoded.restore(offset, state.source_generation);
    assert!(restored.scope_parent_candidates.is_empty());
    assert_eq!(restored.offset, offset);
    assert_eq!(restored.previous, state.previous);
}

#[test]
fn v1_migration_preserves_source_positions_and_token_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = fs::canonicalize(dir.path()).unwrap().join("rollout.jsonl");
    fs::write(&path, source_rows().concat()).unwrap();
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mut state = FileState::default();
    assert!(
        state
            .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    let db_path = dir.path().join("tokens.sqlite");
    let mut store = store::Store::open(&db_path).unwrap();
    let revision = store.save(b"rollout", None, &state).unwrap();
    // 还原 #3320 的正式接入前表结构，保留原始 v1 载荷和断点。
    store
        .db
        .execute_batch("DROP INDEX token_observation_days;")
        .unwrap();
    for column in [
        "day",
        "model",
        "provider",
        "provider_source",
        "role",
        "input_tokens",
        "cached_input_tokens",
        "output_tokens",
        "total_tokens",
        "reasoning_output_tokens",
        "cached_known",
        "count_uncertain",
        "count_incomplete",
        "count_pending",
        "rollout_ordinal",
        "is_terminal",
    ] {
        store
            .db
            .execute(
                &format!("ALTER TABLE token_observations DROP COLUMN {column}"),
                [],
            )
            .unwrap();
    }
    store.db.pragma_update(None, "user_version", 1).unwrap();
    drop(store);

    let store = store::Store::open(&db_path).unwrap();
    assert_eq!(
        store
            .db
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        4
    );
    let (restored_revision, checkpoint) = store.checkpoint(b"rollout").unwrap().unwrap();
    assert_eq!(restored_revision, revision);
    assert_eq!(checkpoint.offset, state.offset);
    assert!(store.observations(b"rollout").unwrap() == state.events);
    let mut stmt = store
        .db
        .prepare(
            "SELECT day, model, provider, input_tokens, cached_input_tokens, output_tokens,
                total_tokens, reasoning_output_tokens, cached_known FROM token_observations
         ORDER BY position",
        )
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    for event in &state.events {
        let row = rows.next().unwrap().unwrap();
        assert_eq!(row.get::<_, String>(0).unwrap(), event.date.to_string());
        assert_eq!(row.get::<_, String>(1).unwrap(), event.model);
        assert_eq!(row.get::<_, String>(2).unwrap(), event.provider);
        assert_eq!(row.get::<_, u64>(3).unwrap(), event.delta.input_tokens);
        assert_eq!(
            row.get::<_, u64>(4).unwrap(),
            event.delta.cached_input_tokens
        );
        assert_eq!(row.get::<_, u64>(5).unwrap(), event.delta.output_tokens);
        assert_eq!(row.get::<_, u64>(6).unwrap(), event.delta.total_tokens);
        assert_eq!(
            row.get::<_, Option<u64>>(7).unwrap(),
            event.delta.reasoning_output_tokens
        );
        assert_eq!(row.get::<_, bool>(8).unwrap(), event.delta.cached_known);
    }
    assert!(rows.next().unwrap().is_none());
}

#[test]
fn optional_runtime_matches_legacy_at_the_same_cutoff_after_reopen_and_source_changes() {
    use crate::usage_history::structured::Snapshot;
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let sessions = root.join("sessions");
    let archives = root.join("archived_sessions");
    fs::create_dir(&sessions).unwrap();
    fs::create_dir(&archives).unwrap();
    let settings = root.join("settings.json");
    let log = root.join("request-log.jsonl");
    fs::write(
        &settings,
        r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true,"relayProfiles":[]}"#,
    )
    .unwrap();
    let today = Local::now().date_naive();
    let early = (today - chrono::Days::new(2)).to_string();
    let late = (today - chrono::Days::new(1)).to_string();
    let source = sessions.join("rollout-a.jsonl");
    let mut rows = source_rows_on(today - chrono::Days::new(2));
    for (ordinal, count) in [(2, 1), (4, 2), (5, 2), (7, 3), (8, 4)] {
        let known = ordinal != 7;
        let usage = |n| {
            let mut usage = json!({
                "input_tokens":100*n,"output_tokens":10*n,"reasoning_output_tokens":2*n
            });
            if known {
                usage["cached_input_tokens"] = json!(20 * n);
            }
            usage
        };
        let date = if ordinal == 2 { &early } else { &late };
        rows[ordinal] = format!(
            "{}\n",
            json!({
                "type":"event_msg","timestamp":format!("{date}T12:{ordinal:02}:00Z"),
                "ordinal":ordinal,"payload":{"type":"token_count","info":{
                    "total_token_usage":usage(count),"last_token_usage":usage(1)
                }}
            })
        )
        .into_bytes();
    }
    for ordinal in [3, 6] {
        let mut row: serde_json::Value = serde_json::from_slice(&rows[ordinal]).unwrap();
        row["timestamp"] = json!(format!("{late}T12:{ordinal:02}:00Z"));
        row["payload"]["model"] = json!("model-b");
        rows[ordinal] = format!("{row}\n").into_bytes();
    }
    let at = DateTime::parse_from_rfc3339(&format!("{early}T12:02:00Z"))
        .unwrap()
        .timestamp_millis();
    fs::write(&log, format!("{}\n", json!({
        "id":"fixture-request","threadId":SESSION,"model":"model-a","upstreamModel":"model-a",
        "relayId":"supplier-a","relayName":"Supplier A","success":true,"state":"success",
        "statusCode":200,"timestampMs":at-10,"startedAtMs":at-100,"attempts":1,"autoRetries":0,
        "usage":{"inputTokens":100,"cachedTokens":20,"outputTokens":10}
    }))).unwrap();
    let make_index = |persistent| Index {
        use_token_snapshot: persistent,
        settings_path: Some(settings.clone()),
        storage_dir: Some(root.join(if persistent { "sqlite" } else { "legacy" })),
        ..Index::default()
    };
    let mut legacy = make_index(false);
    let mut persistent = make_index(true);
    let query = Query::parse(&json!({"period":"all","includeSessionCursors":true}), today).unwrap();
    let reconcile = |legacy: &mut Index, persistent: &mut Index| -> Snapshot {
        let expected = legacy.update_with_request_log(&root, &log);
        let actual = persistent.update_with_request_log(&root, &log);
        assert!(actual.token_reader);
        assert!(actual.token_snapshot_error.is_none());
        assert_eq!(actual.errors, expected.errors);
        assert_eq!(actual.issues, expected.issues);
        assert_eq!(actual.events.len(), expected.events.len());
        assert!(actual.events == expected.events);
        for bounds in [
            None,
            Some((at, at + chrono::Duration::days(1).num_milliseconds())),
        ] {
            let gold = expected.response_page(&query, false, 1, None, bounds);
            let observed = actual.response_page(&query, false, 1, None, bounds);
            for key in [
                "days",
                "complete",
                "sessionCursors",
                "sessionInfo",
                "sessionAliases",
            ] {
                assert_eq!(observed[key], gold[key], "{key}");
            }
            assert_eq!(
                actual.scoped_usage(SESSION, &query, bounds),
                expected.scoped_usage(SESSION, &query, bounds)
            );
        }
        actual
    };

    fs::write(&source, rows[..3].concat()).unwrap();
    let prefix = reconcile(&mut legacy, &mut persistent);
    assert_eq!(prefix.events.len(), 1);
    assert_eq!(prefix.events[0].provider, "supplier-a");
    OpenOptions::new()
        .append(true)
        .open(&source)
        .unwrap()
        .write_all(&rows[3..].concat())
        .unwrap();
    let appended = reconcile(&mut legacy, &mut persistent);
    assert_eq!(
        appended
            .events
            .iter()
            .filter(|event| event.delta.total_tokens > 0)
            .count(),
        4
    );
    // 两份相同来源以及压缩归档都不能增加用量。
    let compressed = archives.join("rollout-a.jsonl.zst");
    fs::write(
        &compressed,
        zstd::bulk::compress(&rows.concat(), 1).unwrap(),
    )
    .unwrap();
    reconcile(&mut legacy, &mut persistent);
    fs::rename(&source, root.join("previous-rollout.jsonl")).unwrap();
    reconcile(&mut legacy, &mut persistent);

    persistent = make_index(true);
    let warm = reconcile(&mut legacy, &mut persistent);
    assert_eq!(warm.bytes_read, 0);
    assert!(warm.events == appended.events);

    // 实际源替换仍以新文件身份重新建立计数，而不是保留旧观察。
    let new_session = "00000000-0000-4000-8000-000000000011";
    fs::rename(&compressed, root.join("previous-rollout.jsonl.zst")).unwrap();
    let replacement = String::from_utf8(rows[..3].concat())
        .unwrap()
        .replace(SESSION, new_session);
    fs::write(
        &compressed,
        zstd::bulk::compress(replacement.as_bytes(), 1).unwrap(),
    )
    .unwrap();
    let replaced = reconcile(&mut legacy, &mut persistent);
    assert_eq!(replaced.events.len(), 1);
    assert_eq!(replaced.events[0].session, new_session);
}

#[test]
fn archive_move_reuses_only_the_same_rollout_checkpoint() {
    for compressed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(directory.path()).unwrap();
        let sessions = home.join("sessions");
        let archives = home.join("archived_sessions");
        fs::create_dir(&sessions).unwrap();
        fs::create_dir(&archives).unwrap();
        let name = if compressed {
            "rollout-move.jsonl.zst"
        } else {
            "rollout-move.jsonl"
        };
        let live = sessions.join(name);
        let archived = archives.join(name);
        let settings = home.join("settings.json");
        let log = home.join("request-log.jsonl");
        fs::write(
            &settings,
            r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true,"relayProfiles":[]}"#,
        )
        .unwrap();
        let write = |path: &Path, session: &str| {
            let rows = source_rows_on(Local::now().date_naive());
            let payload = String::from_utf8(rows[..3].concat())
                .unwrap()
                .replace(SESSION, session)
                .replace("\"custom\"", "\"fixture-supplier\"")
                .into_bytes();
            let bytes = if compressed {
                zstd::bulk::compress(&payload, 1).unwrap()
            } else {
                payload
            };
            fs::write(path, bytes).unwrap();
        };
        let make_index = || Index {
            use_token_snapshot: true,
            settings_path: Some(settings.clone()),
            storage_dir: Some(home.join("index")),
            ..Index::default()
        };
        let update = |index: &mut Index| {
            let snapshot = index.update_with_request_log(&home, &log);
            assert!(snapshot.token_reader, "{:?}", snapshot.token_snapshot_error);
            assert_eq!(snapshot.errors, 0);
            snapshot
        };
        write(&live, SESSION);
        let before = update(&mut make_index());
        assert_eq!(before.events.len(), 1);
        assert_eq!(before.events[0].provider, "fixture-supplier");
        assert!(before.bytes_read > 0);
        let store = store::Store::open(&home.join("index").join(TOKEN_SNAPSHOT_DB)).unwrap();
        let revision = |source: &Path| {
            store
                .checkpoint(source.as_os_str().as_encoded_bytes())
                .unwrap()
                .unwrap()
                .0
        };
        let first = revision(&live);

        fs::rename(&live, &archived).unwrap();
        let mut reopened = make_index();
        let moved = update(&mut reopened);
        assert_eq!(moved.bytes_read, 0);
        assert!(moved.events == before.events);
        assert_eq!(revision(&archived), first + 1);

        fs::rename(&archived, &live).unwrap();
        let restored = update(&mut reopened);
        assert_eq!(restored.bytes_read, 0);
        assert!(restored.events == before.events);
        assert_eq!(revision(&live), first + 2);

        fs::rename(&live, home.join("removed")).unwrap();
        assert!(update(&mut reopened).events.is_empty());
        let different = "00000000-0000-4000-8000-000000000011";
        write(&archived, different);
        let replaced = update(&mut reopened);
        assert!(replaced.bytes_read > 0);
        assert_eq!(replaced.events.len(), 1);
        assert_eq!(replaced.events[0].session, different);
    }
}

#[test]
fn archive_move_resumes_partial_checkpoint_and_advances_its_revision() {
    let dir = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let live = home.join("sessions/rollout.jsonl");
    let archive = home.join("archived_sessions/rollout.jsonl");
    fs::create_dir(live.parent().unwrap()).unwrap();
    fs::create_dir(archive.parent().unwrap()).unwrap();
    let db = home.join(TOKEN_SNAPSHOT_DB);
    let live_key = live.as_os_str().as_encoded_bytes();
    let archive_key = archive.as_os_str().as_encoded_bytes();
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let rows = source_rows();
    fs::write(&live, rows[..5].concat()).unwrap();
    let mut prefix = FileState::default();
    let mut budget = Budget::new(std::iter::empty());
    budget.read_left = rows[..3].iter().map(Vec::len).sum::<usize>() as u64;
    assert!(!prefix.read_with_budget(&live, cutoff, &mut budget).unwrap());
    let mut store = store::Store::open(&db).unwrap();
    let first = store.save(live_key, None, &prefix).unwrap();
    fs::rename(&live, &archive).unwrap();
    let stale = store
        .relocate_source(&live, &archive, first - 1)
        .unwrap_err();
    assert_eq!(stale.to_string(), "Token source changed before relocation");
    let (revision, saved) = store.checkpoint(live_key).unwrap().unwrap();
    assert_eq!(revision, first);
    assert_eq!(saved.offset, prefix.offset);
    assert!(store.observations(live_key).unwrap() == prefix.events);
    assert!(store.checkpoint(archive_key).unwrap().is_none());
    drop(prefix);

    let mut runtime = Runtime::open(&home, &home).unwrap();
    let mut files = BTreeMap::new();
    let mut refresh = |runtime: &mut Runtime, bytes_read| {
        let mut snapshot = Snapshot::default();
        runtime
            .refresh(
                vec![archive.clone()],
                (cutoff, None),
                &mut files,
                &mut snapshot,
            )
            .unwrap();
        assert_eq!(snapshot.errors, 0);
        assert_eq!(snapshot.bytes_read, bytes_read);
    };
    // 同一轮先移动断点，再提交上次未读完的尾部。
    refresh(&mut runtime, rows[3..5].concat().len() as u64);
    assert!(store.checkpoint(live_key).unwrap().is_none());
    assert_eq!(store.checkpoint(archive_key).unwrap().unwrap().0, first + 2);
    for tail in [&rows[5..8], &rows[8..]] {
        let tail = tail.concat();
        OpenOptions::new()
            .append(true)
            .open(&archive)
            .unwrap()
            .write_all(&tail)
            .unwrap();
        refresh(&mut runtime, tail.len() as u64);
    }
    assert_eq!(store.checkpoint(archive_key).unwrap().unwrap().0, first + 4);
    drop(runtime);
    refresh(&mut Runtime::open(&home, &home).unwrap(), 0);

    let mut expected = FileState::default();
    assert!(
        expected
            .read_with_budget(&archive, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    assert!(files[&archive].events == expected.events);
    assert!(store.observations(archive_key).unwrap() == expected.events);
}

#[test]
fn sqlite_live_appends_rotate_while_the_archive_advances() {
    let fixture = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(fixture.path()).unwrap();
    let sessions = home.join("sessions");
    let archives = home.join("archived_sessions");
    fs::create_dir(&sessions).unwrap();
    fs::create_dir(&archives).unwrap();
    let a = sessions.join("rollout-a.jsonl");
    let b = sessions.join("rollout-b.jsonl");
    let new = sessions.join("rollout-new.jsonl");
    let archive = archives.join("rollout-history.jsonl.zst");
    let rows = |session| {
        source_rows()
            .into_iter()
            .map(|row| String::from_utf8(row).unwrap().replace(SESSION, session))
            .collect::<Vec<_>>()
    };
    let rows_a = rows(SESSION);
    let rows_b = rows("00000000-0000-4000-8000-000000000011");
    let rows_new = rows("00000000-0000-4000-8000-000000000012");
    let rows_archive = rows("00000000-0000-4000-8000-000000000013");
    fs::write(&a, rows_a[..3].concat()).unwrap();
    fs::write(&b, rows_b[..3].concat()).unwrap();
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mut paths = vec![a.clone(), b.clone()];
    let mut files = BTreeMap::new();
    let mut runtime = Runtime::open(&home, &home).unwrap();
    let store = store::Store::open(&home.join(TOKEN_SNAPSHOT_DB)).unwrap();
    let refresh = |runtime: &mut Runtime, files: &mut _, paths: &Vec<_>| {
        let mut snapshot = Snapshot::default();
        runtime
            .refresh(paths.clone(), (cutoff, None), files, &mut snapshot)
            .unwrap();
        assert_eq!(snapshot.issues, 0);
        assert!(snapshot.bytes_read <= Budget::new(std::iter::empty()).read_left);
        snapshot
    };
    let state = |path: &Path| {
        store
            .checkpoint(path.as_os_str().as_encoded_bytes())
            .unwrap()
            .unwrap()
            .1
    };
    let observations = |path: &Path| {
        store
            .observations(path.as_os_str().as_encoded_bytes())
            .unwrap()
    };
    assert_eq!(refresh(&mut runtime, &mut files, &paths).errors, 0);
    assert_eq!(observations(&a).len(), 1);
    assert_eq!(observations(&b).len(), 1);

    let filler = format!(
        "{{\"type\":\"ignored\",\"payload\":\"{}\"}}\n",
        "x".repeat(65_536)
    );
    let round_bytes = Budget::new(std::iter::empty()).read_left as usize;
    let archive_lines = 6 * round_bytes / filler.len();
    let mut compressed =
        zstd::stream::write::Encoder::new(fs::File::create(&archive).unwrap(), 1).unwrap();
    compressed
        .write_all(rows_archive[..3].concat().as_bytes())
        .unwrap();
    for _ in 0..archive_lines {
        compressed.write_all(filler.as_bytes()).unwrap();
    }
    compressed
        .write_all(rows_archive[3..].concat().as_bytes())
        .unwrap();
    compressed.finish().unwrap();
    let archive_size = (rows_archive.concat().len() + archive_lines * filler.len()) as u64;
    paths.insert(0, archive.clone());
    assert!(refresh(&mut runtime, &mut files, &paths).errors > 0);
    let mut archive_offset = state(&archive).offset;
    assert!(archive_offset < archive_size);

    // A has a multi-round append, including a single physical line larger than one live share.
    let mut writer = OpenOptions::new().append(true).open(&a).unwrap();
    for _ in 0..round_bytes / filler.len() {
        writer.write_all(filler.as_bytes()).unwrap();
    }
    writeln!(
        writer,
        "{{\"type\":\"ignored\",\"payload\":\"{}\"}}",
        "y".repeat((round_bytes / 2 + filler.len()).min(super::super::MAX_LINE - 128))
    )
    .unwrap();
    writer.write_all(rows_a[3..].concat().as_bytes()).unwrap();
    drop(writer);
    OpenOptions::new()
        .append(true)
        .open(&b)
        .unwrap()
        .write_all(rows_b[3..].concat().as_bytes())
        .unwrap();
    fs::write(&new, rows_new.concat()).unwrap();
    paths.push(new.clone());
    assert!(refresh(&mut runtime, &mut files, &paths).errors > 0);
    assert!(state(&a).offset > rows_a[..3].concat().len() as u64);
    assert!(state(&archive).offset > archive_offset);
    archive_offset = state(&archive).offset;

    assert!(refresh(&mut runtime, &mut files, &paths).errors > 0);
    assert_eq!(state(&b).offset, fs::metadata(&b).unwrap().len());
    assert_eq!(state(&new).offset, fs::metadata(&new).unwrap().len());
    assert_eq!(files[&b].events.len(), 5);
    assert_eq!(files[&new].events.len(), 5);
    assert!(state(&archive).offset > archive_offset);
    assert!(state(&a).resume_pending);
    assert!(state(&archive).resume_pending);

    let mut complete = false;
    for _ in 0..20 {
        if refresh(&mut runtime, &mut files, &paths).errors == 0 {
            complete = true;
            break;
        }
    }
    assert!(complete, "both scan lanes must eventually finish");
    assert_eq!(state(&archive).offset, archive_size);
    for path in &paths {
        assert!(!state(path).resume_pending);
        let events = observations(path);
        assert_eq!(events.len(), 5);
        assert!(events == files[path].events);
        assert_eq!(
            events
                .iter()
                .map(|event| event.total.total_tokens)
                .collect::<Vec<_>>(),
            [58, 168, 168, 5, 8],
        );
    }
    drop(runtime);
    let mut reopened = Runtime::open(&home, &home).unwrap();
    let snapshot = refresh(&mut reopened, &mut files, &paths);
    assert_eq!((snapshot.errors, snapshot.bytes_read), (0, 0));
    for path in &paths {
        assert!(files[path].events == observations(path));
    }

    // 无历史积压时，实时追加无需被限制在半轮预算。
    let mut writer = OpenOptions::new().append(true).open(&b).unwrap();
    for _ in 0..(round_bytes * 3 / 4) / filler.len() {
        writer.write_all(filler.as_bytes()).unwrap();
    }
    let mut last: Value = serde_json::from_str(&rows_b[8]).unwrap();
    last["ordinal"] = json!(9);
    last["timestamp"] = json!("2026-01-02T12:09:00Z");
    last["payload"]["info"]["total_token_usage"]["input_tokens"] = json!(7);
    last["payload"]["info"]["total_token_usage"]["output_tokens"] = json!(4);
    writeln!(writer, "{last}").unwrap();
    drop(writer);
    let snapshot = refresh(&mut reopened, &mut files, &paths);
    assert_eq!(snapshot.errors, 0);
    assert!(snapshot.bytes_read > (round_bytes / 2) as u64);
    assert_eq!(observations(&b).len(), 6);
}

#[test]
#[ignore = "requires a generated synthetic session directory"]
fn synthetic_token_snapshot_baseline() {
    let source =
        std::env::var_os("CODEX_USAGE_TOKEN_FIXTURE").expect("synthetic fixture directory");
    let mut paths = fs::read_dir(fs::canonicalize(source).unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    paths.sort_unstable();
    assert!(!paths.is_empty());
    let events_per_session: usize =
        std::env::var("CODEX_USAGE_TOKEN_FIXTURE_EVENTS").map_or(1, |value| value.parse().unwrap());
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("token.sqlite");
    let scan_started = std::time::Instant::now();
    let mut store = store::Store::open(&path).unwrap();
    let expected_count = (paths.len() * events_per_session) as u64;
    for source in &paths {
        let mut state = FileState::default();
        let mut budget = Budget::new(std::iter::empty());
        assert!(state.read_with_budget(source, cutoff, &mut budget).unwrap());
        assert_eq!(state.events.len(), events_per_session);
        store
            .save(source.file_name().unwrap().as_encoded_bytes(), None, &state)
            .unwrap();
    }
    let wal_bytes = fs::metadata(directory.path().join("token.sqlite-wal"))
        .unwrap()
        .len();
    drop(store);
    let scan = scan_started.elapsed();
    let read_started = std::time::Instant::now();
    let store = store::Store::open(&path).unwrap();
    let mut totals = [0_u64; 4];
    let mut restored_count = 0_u64;
    for source in &paths {
        let key = source.file_name().unwrap().as_encoded_bytes();
        let (_, checkpoint) = store.checkpoint(key).unwrap().unwrap();
        assert_eq!(checkpoint.offset, fs::metadata(source).unwrap().len());
        let rows = store.observations(key).unwrap();
        restored_count += rows.len() as u64;
        for event in rows {
            let usage = event.delta;
            for (total, value) in totals.iter_mut().zip([
                usage.input_tokens,
                usage.cached_input_tokens,
                usage.output_tokens,
                usage.total_tokens,
            ]) {
                *total += value;
            }
        }
    }
    let sessions = paths.len() as u64;
    assert_eq!(
        totals,
        [
            10 * expected_count,
            4 * expected_count,
            2 * expected_count,
            12 * expected_count
        ]
    );
    assert_eq!(restored_count, expected_count);
    println!(
        "{sessions} sessions, {restored_count} observations: totals={totals:?}, scan/save={scan:?}, reopen/read={:?}, sqlite_bytes={}, wal_bytes={wal_bytes}",
        read_started.elapsed(),
        fs::metadata(path).unwrap().len(),
    );
}

#[test]
fn each_complete_line_checkpoint_resumes_with_identical_events() {
    let rows = source_rows();
    let source = rows.concat();
    let dir = tempfile::tempdir().unwrap();
    let path = fs::canonicalize(dir.path()).unwrap().join("rollout.jsonl");
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    fs::write(&path, &source).unwrap();
    let mut continuous = FileState::default();
    assert!(
        continuous
            .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    let expected = continuous.events;
    let counts = expected
        .iter()
        .map(|event| {
            (
                event.delta.input_tokens,
                event.delta.cached_known,
                event.delta.output_tokens,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        counts,
        vec![
            (53, true, 5),
            (100, true, 10),
            (0, true, 0),
            (3, false, 2),
            (2, true, 1)
        ]
    );

    let mut end = 0;
    for (row, next) in rows.iter().zip(rows.iter().skip(1)) {
        end += row.len();
        // 留下一段未完成行，包含 UTF-8 字符的半个编码。
        let partial = next
            .iter()
            .position(|byte| *byte == 0xc3)
            .map_or(2, |i| i + 1);
        fs::write(&path, &source[..end + partial]).unwrap();
        let mut prefix = FileState::default();
        assert!(
            !prefix
                .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
                .unwrap()
        );
        let mut resumed = round_trip(&prefix);
        assert_eq!(resumed.offset, end as u64);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&source[end + partial..]).unwrap();
        drop(file);
        let mut combined: Vec<_> = prefix
            .events
            .into_iter()
            .map(|event| {
                let bytes = serde_json::to_vec(&Observation::capture(&event)).unwrap();
                serde_json::from_slice::<Observation>(&bytes)
                    .unwrap()
                    .into_event(event.id, event.original_id, event.session, event.source_end)
                    .unwrap()
            })
            .collect();
        assert!(
            resumed
                .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
                .unwrap()
        );
        combined.extend(resumed.events);
        assert!(combined == expected, "event mismatch after byte {end}");
        assert_eq!(resumed.rollout_extent, continuous.rollout_extent);
        assert_eq!(resumed.previous, continuous.previous);
    }
}

#[test]
fn checkpoint_does_not_treat_an_unread_suffix_as_end_of_an_unchanged_file() {
    let source = source_rows().concat();
    let dir = tempfile::tempdir().unwrap();
    let path = fs::canonicalize(dir.path()).unwrap().join("rollout.jsonl");
    fs::write(&path, &source).unwrap();
    let cutoff = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Local)
        .date_naive();
    let mut prefix = FileState::default();
    let mut budget = Budget::new(std::iter::empty());
    budget.read_left = source_rows()[..3].iter().map(Vec::len).sum::<usize>() as u64;
    assert!(!prefix.read_with_budget(&path, cutoff, &mut budget).unwrap());
    assert_eq!(prefix.events.len(), 1);
    let mut resumed = round_trip(&prefix);
    assert!(
        resumed
            .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    assert_eq!(resumed.events.len(), 4);
}

#[test]
fn long_rollout_rows_keep_receipt_and_counts_across_checkpoint_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let dir = fs::canonicalize(dir.path()).unwrap();
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mut rows = source_rows();
    rows.truncate(3);
    let timestamp = "2026-01-02T12:02:00Z";
    let response_id = "response-".repeat(1_200);
    let usage = json!({
        "input_tokens": 53, "cached_input_tokens": 40, "cache_write_input_tokens": 3,
        "output_tokens": 5, "reasoning_output_tokens": 2, "total_tokens": 58,
    });
    rows[2] = format!(
        "{}\n",
        json!({"type":"token_usage_record","timestamp":timestamp,"ordinal":2,"payload":{
            "thread_id":SESSION,"turn_id":"first","response_id":response_id,
            "usage":usage,"thread_token_usage":usage,
        }})
    )
    .into_bytes();
    rows.push(format!(
        "{}\n",
        json!({"type":"response_item","ordinal":3,"timestamp":timestamp,"payload":{
            "type":"function_call_output","call_id":"untracked","output":"short",
        }})
    ).into_bytes());
    rows.push(format!(
        "{}\n",
        json!({"type":"event_msg","timestamp":timestamp,"ordinal":4,"payload":{
            "type":"token_count","info":null,"rate_limits":{},
        }})
    ).into_bytes());
    rows.push(format!(
        "{}\n",
        json!({"type":"event_msg","timestamp":"2026-01-02T12:02:01Z","ordinal":5,"payload":{
            "type":"token_count","info":{"total_token_usage":usage,"last_token_usage":usage},
        }})
    ).into_bytes());
    let control = dir.join("control.jsonl");
    fs::write(&control, rows.concat()).unwrap();
    let mut expected = FileState::default();
    assert!(
        expected
            .read_with_budget(&control, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    let [terminal, event] = expected.events.as_slice() else {
        panic!("expected a terminal receipt and one native count");
    };
    assert_eq!(
        terminal.terminal_response.as_deref(),
        Some(response_id.as_str())
    );
    let receipt = event.native_response_id.as_ref().unwrap();
    assert_eq!(&*receipt.id, response_id);
    assert!(receipt.full_counts);

    // Fixed fixture sizes, independent of the reader's limits.
    let body = "x".repeat(18 * 1024 * 1024);
    let dense = vec![(); 250_000];
    let mut header = serde_json::from_slice::<Value>(&rows[1]).unwrap();
    header["payload"]["irrelevant"] = json!(dense);
    rows[1] = format!("{header}\n").into_bytes();
    let mut output: Value = serde_json::from_slice(&rows[3]).unwrap();
    output["payload"]["output"] = json!(body);
    rows[3] = format!("{output}\n").into_bytes();
    let mut rates: Value = serde_json::from_slice(&rows[4]).unwrap();
    rates["payload"]["rate_limits"]["irrelevant"] = header["payload"]["irrelevant"].clone();
    rows[4] = format!("{rates}\n").into_bytes();
    let mut counter: Value = serde_json::from_slice(&rows[5]).unwrap();
    counter["payload"]["info"]["irrelevant"] = header["payload"]["irrelevant"].take();
    rows[5] = format!("{counter}\n").into_bytes();
    let prefix: usize = rows[..3].iter().map(Vec::len).sum();
    let counter_start = prefix + rows[3].len() + rows[4].len();
    let mut expected = expected.events;
    expected[0].source_end = prefix as u64;
    expected[0].rollout_position = Some((2, (prefix - rows[2].len()) as u64, prefix as u64));
    expected[1].source_end = (counter_start + rows[5].len()) as u64;
    expected[1].rollout_position = Some((5, counter_start as u64, expected[1].source_end));
    let text = rows.concat();

    for compressed in [false, true] {
        let path = dir.join(if compressed {
            "long.jsonl.zst"
        } else {
            "long.jsonl"
        });
        if compressed {
            fs::write(&path, zstd::bulk::compress(&text, 1).unwrap()).unwrap();
        } else {
            fs::write(&path, &text).unwrap();
        }
        let db = path.with_extension("sqlite");
        let mut state = FileState::default();
        let mut budget = Budget::new(std::iter::empty()).token_only();
        budget.read_left = prefix as u64 + 17 * 1024 * 1024;
        budget.source_left = budget.read_left;
        assert!(!state.read_with_budget(&path, cutoff, &mut budget).unwrap());
        assert!(state.oversized.is_some());
        assert_eq!(Checkpoint::capture(&state).0, prefix as u64);
        let revision = store::Store::open(&db)
            .unwrap()
            .save(b"long", None, &state)
            .unwrap();
        drop(state);
        let mut store = store::Store::open(&db).unwrap();
        let (saved, mut state) = store.checkpoint(b"long").unwrap().unwrap();
        assert_eq!(saved, revision);
        let mut finished = false;
        for _ in 0..12 {
            if state
                .read_with_budget(
                    &path,
                    cutoff,
                    &mut Budget::new(std::iter::empty()).token_only(),
                )
                .unwrap()
            {
                finished = true;
                break;
            }
        }
        assert!(finished, "compressed={compressed}");
        assert_eq!(state.issues, 0);
        assert!(!state.rollout_out_of_order);
        store.save(b"long", Some(revision), &state).unwrap();
        drop(store);
        let events = store::Store::open(&db)
            .unwrap()
            .observations(b"long")
            .unwrap();
        assert!(
            events == expected,
            "compressed={compressed}: usage or receipt changed"
        );
    }
}

#[test]
fn restart_replays_a_compressed_prefix_without_reparsing_committed_events() {
    let rows = source_rows();
    let dir = tempfile::tempdir().unwrap();
    let path = fs::canonicalize(dir.path())
        .unwrap()
        .join("rollout.jsonl.zst");
    fs::write(&path, zstd::bulk::compress(&rows.concat(), 1).unwrap()).unwrap();
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mut state = FileState::default();
    let mut budget = Budget::new(std::iter::empty());
    budget.read_left = rows[..5].iter().map(Vec::len).sum::<usize>() as u64;
    assert!(!state.read_with_budget(&path, cutoff, &mut budget).unwrap());
    assert_eq!(state.events.len(), 2);
    assert!(state.offset > fs::metadata(&path).unwrap().len());

    let mut resumed = round_trip(&state);
    let mut budget = Budget::new(std::iter::empty());
    budget.read_left = 32;
    assert!(
        !resumed
            .read_with_budget(&path, cutoff, &mut budget)
            .unwrap()
    );
    assert_eq!(resumed.offset, state.offset);
    assert!(resumed.events.is_empty());
    assert_eq!(resumed.replay_remaining, state.offset - 32);
    assert!(
        resumed
            .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    state.events.append(&mut resumed.events);

    let mut continuous = FileState::default();
    assert!(
        continuous
            .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    assert!(state.events == continuous.events);
    assert!(!round_trip(&resumed).resume_pending);
}

#[test]
fn restart_preserves_continuation_base_and_expired_original_watermark() {
    let mut rows = source_rows();
    rows[0] = format!(
        "{}\n",
        json!({"type":"session_meta","timestamp":"2026-01-02T12:00:00Z","ordinal":20,
            "payload":{"id":SESSION,"history_mode":"paginated","history_base":{
                "thread_id":"00000000-0000-4000-8000-000000000081",
                "end_ordinal_exclusive":20,"end_byte_offset":128}}})
    )
    .into_bytes();
    let dir = tempfile::tempdir().unwrap();
    let path = fs::canonicalize(dir.path()).unwrap().join("rollout.jsonl");
    fs::write(&path, rows[..3].concat()).unwrap();
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 3).unwrap();
    let mut prefix = FileState::default();
    assert!(
        prefix
            .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    assert!(prefix.events.is_empty());
    assert!(prefix.rollout_out_of_order);
    let base = prefix.history_base.as_ref().unwrap();
    let resumed = round_trip(&prefix);
    let restored_base = resumed.history_base.unwrap();
    assert_eq!(restored_base.rollout, base.rollout);
    assert_eq!(restored_base.end_ordinal, 20);
    assert_eq!(restored_base.end_offset, 128);
    assert!(resumed.continuation);
    assert!(resumed.rollout_out_of_order);
    assert_eq!(resumed.rollout_extent, prefix.rollout_extent);
    assert_eq!(resumed.expired_count, prefix.expired_count);
    assert_eq!(resumed.expired_count.unwrap().1, Tokens::new(53, 40, 5));
}

#[test]
fn sqlite_full_rolls_back_cursor_observations_and_revision_then_reopens() {
    let rows = source_rows();
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let path = root.join("rollout.jsonl");
    let db = root.join("tokens.sqlite3");
    let key = b"rollout.jsonl";
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    fs::write(&path, rows.concat()).unwrap();
    let mut state = FileState::default();
    let mut budget = Budget::new(std::iter::empty());
    budget.read_left = rows[..3].iter().map(Vec::len).sum::<usize>() as u64;
    assert!(!state.read_with_budget(&path, cutoff, &mut budget).unwrap());
    let mut store = store::Store::open(&db).unwrap();
    let first = store.save(key, None, &state).unwrap();
    let reader = store::Store {
        db: Connection::open(&db).unwrap(),
    };
    reader.db.execute_batch("BEGIN").unwrap();
    let (_, old) = reader.checkpoint(key).unwrap().unwrap();
    let (_, mut tail) = store.checkpoint(key).unwrap().unwrap();
    assert!(
        tail.read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    let page_count: i64 = store
        .db
        .pragma_query_value(None, "page_count", |r| r.get(0))
        .unwrap();
    store
        .db
        .pragma_update(None, "max_page_count", page_count)
        .unwrap();
    let saved_model = std::mem::replace(&mut tail.events[0].model, "x".repeat(65536));
    let failure = store.save(key, Some(first), &tail).unwrap_err();
    assert_eq!(
        failure
            .downcast_ref::<rusqlite::Error>()
            .unwrap()
            .sqlite_error_code(),
        Some(ErrorCode::DiskFull)
    );
    assert_eq!(store.checkpoint(key).unwrap().unwrap().1.offset, old.offset);
    assert!(store.observations(key).unwrap() == state.events);
    drop(store);

    tail.events[0].model = saved_model;
    let mut store = store::Store::open(&db).unwrap();
    store
        .db
        .pragma_update(None, "max_page_count", page_count + 100)
        .unwrap();
    assert_eq!(store.save(key, Some(first), &tail).unwrap(), first + 1);
    assert_eq!(
        reader.checkpoint(key).unwrap().unwrap().1.offset,
        old.offset
    );
    assert!(reader.observations(key).unwrap() == state.events);
    reader.db.execute_batch("COMMIT").unwrap();
    assert_eq!(
        reader.checkpoint(key).unwrap().unwrap().1.offset,
        tail.offset
    );
    state.events.extend(tail.events);
    assert!(reader.observations(key).unwrap() == state.events);
}

#[test]
fn abrupt_process_exit_keeps_only_committed_batches() {
    use rusqlite::TransactionBehavior;
    use std::process::Command;

    const TEST_HOME: &str = "CODEX_PLUS_TEST_TOKEN_CHECKPOINT_CRASH_HOME";
    const TEST_COMMIT: &str = "CODEX_PLUS_TEST_TOKEN_CHECKPOINT_CRASH_COMMIT";
    let key = b"rollout.jsonl";
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    if let Some(home) = std::env::var_os(TEST_HOME) {
        let home = std::path::PathBuf::from(home);
        let mut store = store::Store::open(&home.join("tokens.sqlite3")).unwrap();
        let (revision, mut state) = store.checkpoint(key).unwrap().unwrap();
        assert!(
            state
                .read_with_budget(
                    &home.join("rollout.jsonl"),
                    cutoff,
                    &mut Budget::new(std::iter::empty())
                )
                .unwrap()
        );
        let tx = store
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        store::Store::stage(&tx, key, Some(revision), &state).unwrap();
        tx.cache_flush().unwrap();
        if std::env::var_os(TEST_COMMIT).is_some() {
            tx.commit().unwrap();
        }
        // 直接退出，不运行 Transaction/Connection 的析构。
        std::process::exit(37);
    }

    let rows = source_rows();
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let path = root.join("rollout.jsonl");
    let db = root.join("tokens.sqlite3");
    let source = rows.concat();
    fs::write(&path, &source).unwrap();
    let mut prefix = FileState::default();
    let mut budget = Budget::new(std::iter::empty());
    budget.read_left = rows[..3].iter().map(Vec::len).sum::<usize>() as u64;
    assert!(!prefix.read_with_budget(&path, cutoff, &mut budget).unwrap());
    let mut store = store::Store::open(&db).unwrap();
    let first = store.save(key, None, &prefix).unwrap();
    drop(store);

    for committed in [false, true] {
        let mut child = Command::new(std::env::current_exe().unwrap());
        let module = module_path!().split_once("::").unwrap().1;
        child
            .arg("--exact")
            .arg(format!(
                "{module}::abrupt_process_exit_keeps_only_committed_batches"
            ))
            .env(TEST_HOME, &root)
            .env_remove(TEST_COMMIT);
        if committed {
            child.env(TEST_COMMIT, "1");
        }
        assert_eq!(child.status().unwrap().code(), Some(37));
        let store = store::Store::open(&db).unwrap();
        let (revision, state) = store.checkpoint(key).unwrap().unwrap();
        assert_eq!(revision, first + i64::from(committed));
        assert_eq!(
            state.offset,
            if committed {
                source.len() as u64
            } else {
                prefix.offset
            }
        );
        assert_eq!(
            store.observations(key).unwrap().len(),
            if committed { 5 } else { 1 }
        );
    }
}

#[test]
fn appending_to_the_same_state_writes_only_new_source_positions() {
    let rows = source_rows();
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let path = root.join("rollout.jsonl");
    let db = root.join("tokens.sqlite3");
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mut legacy: serde_json::Value = serde_json::from_slice(&rows[2]).unwrap();
    legacy.as_object_mut().unwrap().remove("ordinal");
    let legacy = format!("{legacy}\n");
    fs::write(
        &path,
        [rows[..2].concat(), legacy.as_bytes().to_vec()].concat(),
    )
    .unwrap();
    let mut state = FileState::default();
    assert!(
        state
            .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    let mut store = store::Store::open(&db).unwrap();
    let first = store.save(b"source", None, &state).unwrap();
    let second = store.save(b"source", Some(first), &state).unwrap();
    assert_eq!(store.observations(b"source").unwrap().len(), 1);

    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(legacy.as_bytes()).unwrap();
    drop(file);
    assert!(
        state
            .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    assert_eq!(state.events.len(), 2);
    assert_eq!(state.events[0].id, state.events[1].id);
    assert!(state.events[0].source_end < state.events[1].source_end);
    store.save(b"source", Some(second), &state).unwrap();
    drop(store);
    let store = store::Store::open(&db).unwrap();
    assert!(store.observations(b"source").unwrap() == state.events);
}

#[test]
fn replacing_a_source_auto_resets_observations_and_removes_only_orphan_sessions() {
    let rows = source_rows();
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let path = root.join("rollout.jsonl");
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    fs::write(&path, rows.concat()).unwrap();
    let mut state = FileState::default();
    assert!(
        state
            .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    let mut store = store::Store::open(&root.join("tokens.sqlite3")).unwrap();
    let original = store.save(b"source-a", None, &state).unwrap();
    store.save(b"source-b", None, &state).unwrap();

    const NEW_SESSION: &str = "00000000-0000-4000-8000-000000000011";
    fs::rename(&path, root.join("previous-rollout.jsonl")).unwrap();
    let text = String::from_utf8(rows.concat())
        .unwrap()
        .replace(SESSION, NEW_SESSION);
    fs::write(&path, format!("{text}\n")).unwrap();
    let (_, mut replacement) = store.checkpoint(b"source-a").unwrap().unwrap();
    assert!(
        replacement
            .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
            .unwrap()
    );
    assert!(replacement.offset > state.offset);
    store
        .save(b"source-a", Some(original), &replacement)
        .unwrap();
    assert!(store.save(b"source-a", Some(original), &state).is_err());
    assert!(store.observations(b"source-a").unwrap() == replacement.events);
    assert!(store.observations(b"source-b").unwrap() == state.events);
    store
        .db
        .execute(
            "DELETE FROM token_sources WHERE source = ?1",
            [b"source-b".as_slice()],
        )
        .unwrap();
    let retained_session: String = store
        .db
        .query_row("SELECT session FROM token_sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(retained_session, NEW_SESSION);
    assert!(store.observations(b"source-b").unwrap().is_empty());
    assert!(store.observations(b"source-a").unwrap() == replacement.events);
}

#[test]
fn reopened_duplicate_rollouts_match_the_live_resolver_and_daily_totals() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let sessions = root.join("sessions");
    fs::create_dir(&sessions).unwrap();
    let settings = root.join("settings.json");
    let log = root.join("request-log.jsonl");
    fs::write(
        &settings,
        r#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true,"relayProfiles":[]}"#,
    )
    .unwrap();
    fs::write(&log, "").unwrap();
    let make_index = |cache| Index {
        settings_path: Some(settings.clone()),
        storage_dir: Some(root.join(cache)),
        ..Index::default()
    };
    let today = Local::now().date_naive();
    let date = today.pred_opt().unwrap();
    let mut rows = source_rows_on(date);
    for (ordinal, count) in [(2, 1), (4, 2), (5, 2)] {
        let usage =
            |n| json!({"input_tokens":100*n,"cached_input_tokens":20*n,"output_tokens":10*n});
        let row = json!({"type":"event_msg","timestamp":format!("{date}T12:{ordinal:02}:00Z"),
            "ordinal":ordinal,"payload":{"type":"token_count","info":{
                "total_token_usage":usage(count),
                "last_token_usage":usage(1)}}});
        rows[ordinal] = format!("{row}\n").into_bytes();
    }
    let content = rows[..6].concat();
    let sources = ["rollout-a.jsonl", "rollout-b.jsonl"];
    for name in sources {
        fs::write(sessions.join(name), &content).unwrap();
    }
    let mut live = make_index("live-evidence");
    let expected = live.update_with_request_log(&root, &log);
    assert!(expected.bytes_read > 0);
    assert_eq!(expected.events.len(), 2);

    let db = root.join("tokens.sqlite3");
    let cutoff = today - chrono::Days::new((RETENTION_DAYS - 1) as u64);
    let mut store = store::Store::open(&db).unwrap();
    for name in sources {
        let path = sessions.join(name);
        let mut state = FileState::default();
        let mut budget = Budget::new(std::iter::empty());
        budget.read_left = rows[..5].iter().map(Vec::len).sum::<usize>() as u64;
        assert!(!state.read_with_budget(&path, cutoff, &mut budget).unwrap());
        let revision = store.save(name.as_bytes(), None, &state).unwrap();
        let (_, mut state) = store.checkpoint(name.as_bytes()).unwrap().unwrap();
        assert!(
            state
                .read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))
                .unwrap()
        );
        store.save(name.as_bytes(), Some(revision), &state).unwrap();
    }
    drop(store);

    let store = store::Store::open(&db).unwrap();
    let mut index = make_index("restored-evidence");
    for name in sources {
        let (_, mut state) = store.checkpoint(name.as_bytes()).unwrap().unwrap();
        state.events = store.observations(name.as_bytes()).unwrap();
        index.files.insert(sessions.join(name), state);
    }
    let restored = index.update_with_request_log(&root, &log);
    assert_eq!(restored.bytes_read, 0);
    assert!(restored.events == expected.events);
    let query = Query::parse(&json!({"period":"all"}), today).unwrap();
    let gold = expected.response_page(&query, false, 1, None, None);
    let observed = restored.response_page(&query, false, 1, None, None);
    assert_eq!(observed["days"], gold["days"]);
    assert_eq!(observed["days"][0]["recordCount"], 2);
    assert_eq!(observed["days"][0]["usage"]["totalTokens"], 220);
    assert_eq!(observed["days"][0]["usage"]["cachedKnown"], true);
}

#[test]
fn bounded_batches_commit_beyond_the_in_memory_observation_limit() {
    use crate::usage_history::structured::MAX_EVENTS;
    use std::io::BufWriter;
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let path = root.join("long.jsonl");
    let db = root.join("tokens.sqlite3");
    let key = b"long.jsonl";
    let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let mut file = BufWriter::new(fs::File::create(&path).unwrap());
    file.write_all(&source_rows()[0]).unwrap();
    let at = DateTime::parse_from_rfc3339("2026-01-02T12:00:00Z").unwrap();
    for n in 1..=MAX_EVENTS + 1 {
        let timestamp = at + chrono::Duration::milliseconds(n as i64);
        let row = json!({"type":"event_msg","timestamp":timestamp.to_rfc3339(),
            "payload":{"type":"token_count","info":{"total_token_usage":{
                "input_tokens":n,"cached_input_tokens":0,"output_tokens":n}}}});
        writeln!(file, "{row}").unwrap();
    }
    file.flush().unwrap();
    drop(file);

    let mut store = store::Store::open(&db).unwrap();
    let mut previous = None;
    let size = fs::metadata(&path).unwrap().len();
    loop {
        let (revision, mut state) = store
            .checkpoint(key)
            .unwrap()
            .map_or((None, FileState::default()), |(revision, state)| {
                (Some(revision), state)
            });
        assert_eq!(revision, previous);
        let old_offset = state.offset;
        let mut budget = Budget::new(std::iter::empty());
        budget.read_left = 128 * 1024;
        let complete = state.read_with_budget(&path, cutoff, &mut budget).unwrap();
        assert_eq!(state.issues, 0);
        assert!(state.events.len() <= 1024);
        let (next, _) = Checkpoint::capture(&state);
        assert!(next > old_offset);
        previous = Some(store.save(key, revision, &state).unwrap());
        if complete {
            assert_eq!(next, size);
            break;
        }
    }
    drop(store);
    let db = Connection::open(&db).unwrap();
    let count: usize = db
        .query_row("SELECT count(*) FROM token_observations", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, MAX_EVENTS + 1);
}
