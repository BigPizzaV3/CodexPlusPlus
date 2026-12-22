//! 显式运行的磁盘和内存读取器对照。各程序分开启动，便于测峰值常驻内存。
use super::*;
use crate::usage_history::{Query, structured::Index};
use std::io::{BufWriter, Write};
use std::time::Instant;

const SESSIONS: u128 = 2_000;

#[test]
#[ignore = "file-backed multi-session resource benchmark"]
fn synthetic_multi_session_resource_benchmark() -> anyhow::Result<()> {
    measure_sessions(50, false)
}

#[test]
#[ignore = "same sessions, one tenth of the retained history"]
fn shorter_multi_session_resource_benchmark() -> anyhow::Result<()> {
    measure_sessions(5, false)
}

#[test]
#[ignore = "independent legacy reader using the same generated sessions"]
fn legacy_memory_reader_resource_benchmark() -> anyhow::Result<()> {
    measure_sessions(50, true)
}

fn measure_sessions(per_session: u64, legacy: bool) -> anyhow::Result<()> {
    // 两套读取器共用一份生成逻辑，取保留窗口内的日期，避开正在写入的当天。
    let today = chrono::Local::now().date_naive();
    let day = today - chrono::Days::new(2);
    let at = chrono::DateTime::parse_from_rfc3339(&format!("{day}T12:01:00Z"))?.timestamp_millis();
    let bounds = (at + 1000, at + 2000);
    let request = json!({"startAt":bounds.0,"endAt":bounds.1,"includeFingerprints":true});
    let query = Query::parse(&request, today).unwrap();
    let directory = tempfile::tempdir()?;
    let home = directory.path().canonicalize()?;
    let sessions = home.join("sessions");
    fs::create_dir(&sessions)?;
    let row = |record: u64| json!({
        "type": "event_msg", "ordinal": record,
        "timestamp": format!("{day}T12:01:{record:02}Z"),
        "payload": {"type":"token_count","info":{
            "total_token_usage":{"input_tokens":record,"cached_input_tokens":0,"output_tokens":record},
            "last_token_usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}}
    });
    let mut source_size = 0;
    let mut append_path = PathBuf::new();
    for n in 1..=SESSIONS {
        let session = uuid::Uuid::from_u128(n | (0x4000_8000_0000_0000_0000u128));
        append_path = sessions.join(format!("rollout-2026-01-02T12-00-00-{session}.jsonl"));
        let mut file = BufWriter::new(fs::File::create(&append_path)?);
        writeln!(file, "{}", json!({"type":"session_meta","timestamp":format!("{day}T12:00:00Z"),
            "payload":{"id":session.to_string(),"model_provider":"fixture-provider"}}))?;
        for record in 1..=per_session {
            writeln!(file, "{}", row(record))?;
        }
        file.flush()?;
        source_size += file.get_ref().metadata()?.len();
    }
    let append = |extra: u64| -> anyhow::Result<u64> {
        let line = format!("{}\n", row(per_session + extra));
        fs::OpenOptions::new().append(true).open(&append_path)?.write_all(line.as_bytes())?;
        Ok(line.len() as u64)
    };
    let verify_range = |started: Instant, days: &serde_json::Value| {
        let elapsed = started.elapsed();
        assert_eq!(days[0]["recordCount"], SESSIONS as u64);
        assert_eq!(days[0]["usage"]["totalTokens"], SESSIONS as u64 * 2);
        let fingerprint = days[0]["accountingFingerprint"].as_str().unwrap();
        eprintln!("range with fingerprints: {elapsed:?} accounting={fingerprint}");
    };
    if legacy {
        let settings = home.join("settings.json");
        let log = home.join("request-log.jsonl");
        fs::write(&settings, br#"{"usageHistoryEnabled":true,"usageExecutionDetailEnabled":true,"relayProfiles":[]}"#)?;
        fs::write(&log, "")?;
        let open = || Index {
            settings_path: Some(settings.clone()),
            storage_dir: Some(home.join("legacy-providers")),
            ..Index::default()
        };
        let update = |phase: &str, index: &mut Index, extra, expected| {
            let started = Instant::now();
            let mut bytes = 0;
            for rounds in 1..=128 {
                let snapshot = index.update_with_request_log(&home, &log);
                bytes += snapshot.bytes_read;
                if snapshot.errors == 0 && snapshot.issues == 0 {
                    let elapsed = started.elapsed();
                    eprintln!("legacy {phase}: rounds={rounds} bytes={bytes} time={elapsed:?}");
                    assert!(snapshot.count_cache_available);
                    assert_eq!(bytes, expected);
                    assert_eq!(snapshot.events.len() as u64, SESSIONS as u64 * per_session + extra);
                    return snapshot;
                }
                assert!(snapshot.bytes_read > 0, "旧索引不再推进");
            }
            panic!("legacy {phase} did not finish");
        };
        update("cold", &mut open(), 0, source_size);
        let mut index = open();
        let snapshot = update("reopen", &mut index, 0, source_size);
        let started = Instant::now();
        let days = snapshot.usage_days(&query, Some(bounds), None);
        verify_range(started, &json!(days));
        drop(snapshot);
        for extra in 1..=3 {
            update("append", &mut index, extra, append(extra)?);
        }
        update("idle", &mut index, 3, 0);
        return Ok(());
    }
    let database = home.join("index.sqlite");
    let mut store = Store::open(Connection::open(&database)?)?;
    let cutoff = day - chrono::Days::new(1);
    let sizes = || {
        let size = |ext: &str| fs::metadata(database.with_extension(ext)).map_or(0, |m| m.len());
        (size("sqlite"), size("sqlite-wal"), size("sqlite-shm"))
    };
    let measure = |phase: &str, scan: &mut Scan, store: &mut Store, expected: u64| {
        let previous_decodes = store.inventory_decodes;
        let started = Instant::now();
        let mut bytes = 0;
        for rounds in 1..=128 {
            let report = scan.round(store, &home, cutoff, &BTreeMap::new(), 256 << 20);
            assert!(report.errors.is_empty() && report.maintenance_error.is_none());
            bytes += report.source_bytes;
            if report.complete {
                let elapsed = started.elapsed();
                let (main, wal, shm) = sizes();
                eprintln!("inventory {phase}: decoded={}", store.inventory_decodes - previous_decodes);
                eprintln!("{phase}: rounds={rounds} bytes={bytes} time={elapsed:?} db={main} wal={wal} shm={shm}");
                assert_eq!(bytes, expected);
                return;
            }
        }
        panic!("{phase} did not finish");
    };
    measure("cold", &mut Scan::default(), &mut store, source_size);
    let totals = |db: &mut Connection| -> anyhow::Result<_> {
        let (mut count, mut tokens) = (0, 0);
        Store::read_days(db, cutoff, cutoff + chrono::Days::new(3), |_, _, groups| {
            for group in groups {
                count += group.totals.records;
                tokens += group.totals.counts.0.total_tokens;
            }
            Ok(())
        })?;
        Ok((count, tokens))
    };
    let (count, tokens) = totals(&mut store.db)?;
    assert_eq!(count, SESSIONS as u64 * per_session);
    assert_eq!(tokens, count * 2);
    drop(store);
    let reopened = Instant::now();
    let mut store = Store::open(Connection::open(&database)?)?;
    assert_eq!(totals(&mut store.db)?, (count, tokens));
    eprintln!("{SESSIONS} sessions, {count} records, {tokens} tokens, reopen and read {:?}", reopened.elapsed());

    // 新进程首次盘点和连续刷新都不应读历史正文。每次追加一行，检查半开范围与总量一致。
    let mut scan = Scan::default();
    measure("warm", &mut scan, &mut store, 0);
    let range = |db: &mut Connection, offset: i64| -> anyhow::Result<_> {
        let start = at + offset * 1_000;
        let mut records = 0;
        let mut tokens = 0;
        let (revision, recovery) = Store::read_range(
            db,
            start,
            start + 1_000,
            |event| {
                records += 1;
                tokens += event.delta.total_tokens;
                Ok(())
            },
            |_, _, _| anyhow::bail!("unexpected summary for retained detail"),
        )?;
        assert!(!recovery);
        Ok((revision, records, tokens))
    };
    let started = Instant::now();
    let (mut version, records, sum) = range(&mut store.db, per_session as i64)?;
    assert_eq!((records, sum), (SESSIONS as u64, 2 * SESSIONS as u64));
    eprintln!("retained range: {records} records in {:?}", started.elapsed());
    let started = Instant::now();
    let view = Store::read_response(&mut store.db, &query, &request, None, &BTreeMap::new())?;
    verify_range(started, &view["days"]);
    for extra in 1..=3 {
        let probe = append_path
            .metadata()?
            .len()
            .min(crate::usage_history::structured::append_guard::SAMPLE_BYTES);
        let added = append(extra)?;
        eprintln!("append input: record={added} guard={probe}");
        measure("append", &mut scan, &mut store, added + probe);
        let (next, records, sum) = range(&mut store.db, (per_session + extra) as i64)?;
        assert!(next > version);
        assert_eq!((records, sum), (1, 2));
        assert_eq!(totals(&mut store.db)?, (count + extra, tokens + 2 * extra));
        version = next;
    }
    measure("idle", &mut scan, &mut store, 0);
    assert_eq!(totals(&mut store.db)?, (count + 3, tokens + 6));
    Ok(())
}
