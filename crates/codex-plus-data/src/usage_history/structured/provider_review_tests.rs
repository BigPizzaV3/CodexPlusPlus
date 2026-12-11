use super::*;

const SESSION: &str = "00000000-0000-4000-8000-000000000010";

fn event(at: i64) -> UsageEvent {
    UsageEvent {
        source_end: 0,
        native_response_id: None,
        terminal_response: None,
        id: [7; 32],
        original_id: [7; 32],
        session: SESSION.into(),
        turn: "turn-a".into(),
        model: "model-a".into(),
        timestamp: DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
        date: DateTime::from_timestamp_millis(at)
            .unwrap()
            .with_timezone(&Local)
            .date_naive(),
        total: Tokens::new(100, 20, 10),
        delta: Tokens::new(100, 20, 10),
        has_file_baseline: false,
        rollout_position: None,
        count_pending: false,
        last: None,
        count_uncertain: false,
        count_incomplete: false,
        provider: String::new(),
        provider_source: None,
        role: "main".into(),
        inherited: false,
        legacy_identity: None,
        context_conflicts: ContextConflicts::default(),
    }
}

fn request(at: i64) -> RequestEvidence {
    RequestEvidence {
        id: "request-a".into(),
        thread_id: SESSION.into(),
        model: "model-a".into(),
        upstream_model: "model-a".into(),
        relay_id: "supplier-a".into(),
        relay_name: "Supplier A".into(),
        success: true,
        state: "success".into(),
        status_code: 200,
        timestamp_ms: at - 10,
        started_at_ms: at - 100,
        attempts: Some(1),
        auto_retries: Some(0),
        final_response_evidence: None,
        final_response_id: None,
        usage: Some(RequestEvidenceUsage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            cached_tokens: Some(20),
            cached_tokens_known: None,
            reasoning_tokens: None,
        }),
        agent: String::new(),
    }
}

fn attribute(cache: &mut RequestEvidenceCache, events: &mut [UsageEvent]) -> Value {
    cache.attribute(events, &mut BTreeMap::new(), &BTreeMap::new())
}

#[test]
fn partial_native_receipt_recovers_only_supplier_from_retained_gateway_proof() -> anyhow::Result<()> {
    use codex_plus_core::request_log::FINAL_RESPONSE_EVIDENCE_V1;

    let root = tempfile::tempdir()?;
    let at = Local::now().timestamp_millis() - 600_000;
    let cutoff = Local::now().date_naive() - Days::days(1);
    let mut original = event(at);
    original.model = "group/model-a".into();
    original.last = Some(original.delta);
    original.native_response_id = Some(NativeResponseIdentity {
        id: "response-a".into(),
        full_counts: false,
        delayed_at: None,
    });
    let mut proof = request(at);
    proof.model.clone_from(&original.model);
    proof.final_response_evidence = Some(FINAL_RESPONSE_EVIDENCE_V1.into());
    proof.final_response_id = Some("response-a".into());

    let classify = |disk: &provider_cache::ProviderCache, rows: &mut [UsageEvent]| {
        let mut index = RequestEvidenceCache::default();
        index.supplement_captured(rows, &BTreeMap::new(), disk);
        assert!(index.legacy_uncovered.contains(&original.id));
        index.attribute_with_cache(rows, &mut BTreeMap::new(), &BTreeMap::new(), disk);
    };
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;
    disk.capture_proxy(std::slice::from_ref(&proof))?;
    let mut exact = original.clone();
    let mut index = RequestEvidenceCache::default();
    index.supplement_captured(std::slice::from_ref(&exact), &BTreeMap::new(), &disk);
    index.attribute_with_cache(
        std::slice::from_mut(&mut exact),
        &mut BTreeMap::new(),
        &BTreeMap::new(),
        &disk,
    );
    assert_eq!(exact.provider_source.as_deref(), Some("request-log-exact"));
    assert_eq!(exact.model, proof.upstream_model);
    drop(disk);
    let db = rusqlite::Connection::open(provider_cache::database_path(root.path())?)?;
    db.execute(
        "UPDATE capture_retention SET floor=?1 WHERE kind='proxy_legacy_until'",
        [at],
    )?;
    drop(db);
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;

    let mut classified = original.clone();
    classify(&disk, std::slice::from_mut(&mut classified));
    assert_eq!(classified.provider, "supplier-a");
    assert_eq!(
        classified.provider_source.as_deref(),
        Some(REQUEST_SUPPLIER_PROOF)
    );
    classified.provider.clone_from(&original.provider);
    classified.provider_source = None;
    assert!(classified == original);

    let mut different_cache = original.clone();
    different_cache.delta.cached_input_tokens += 1;
    classify(&disk, std::slice::from_mut(&mut different_cache));
    assert!(unknown_provider(&different_cache.provider));

    let mut competing_native = original.clone();
    competing_native.id = [8; 32];
    competing_native.original_id = competing_native.id;
    let mut rows = [original.clone(), competing_native];
    classify(&disk, &mut rows);
    assert!(rows.iter().all(|event| unknown_provider(&event.provider)));

    proof.id = "other-request".into();
    proof.relay_id = "supplier-b".into();
    disk.capture_proxy(&[proof])?;
    classify(&disk, std::slice::from_mut(&mut classified));
    assert!(classified == original);
    Ok(())
}

#[test]
fn uncovered_legacy_window_keeps_accepted_proof_but_never_confirms_new_counts() {
    let root = tempfile::tempdir().unwrap();
    let at = Local::now().timestamp_millis() - 600_000;
    let cutoff = Local::now().date_naive() - Days::days(1);
    let original = event(at);
    let mut accepted = request(at);
    accepted.id = "accepted".into();
    let mut new_request = request(at - 300_000);
    new_request.id = "new".into();
    let mut unproven = event(at - 300_000);
    unproven.id = [8; 32];
    unproven.original_id = unproven.id;
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    disk.capture_proxy(&[accepted.clone(), new_request.clone()])
        .unwrap();
    let mut classifier = RequestEvidenceCache::default();
    classifier.records.push(accepted.clone());
    assert_eq!(
        attribute(&mut classifier, &mut [original.clone()])["recoveredEvents"],
        1
    );
    disk.save(&classifier.verified, &BTreeMap::new()).unwrap();
    let db =
        rusqlite::Connection::open(provider_cache::database_path(root.path()).unwrap()).unwrap();
    db.execute(
        "UPDATE capture_retention SET floor=?1 WHERE kind='proxy_legacy_until'",
        [at + 300_000],
    )
    .unwrap();
    drop(db);
    drop(disk);

    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    let mut classifier = RequestEvidenceCache::default();
    classifier.restore_verified(disk.load_verified(cutoff).unwrap());
    let mut events = [original.clone(), unproven.clone()];
    let apply = |classifier: &mut RequestEvidenceCache,
                 events: &mut [UsageEvent],
                 disk: &provider_cache::ProviderCache| {
        classifier.supplement_captured(events, &BTreeMap::new(), disk);
        classifier.attribute_with_cache(events, &mut BTreeMap::new(), &BTreeMap::new(), disk);
    };
    apply(&mut classifier, &mut events, &disk);
    assert_eq!(events[0].provider, "supplier-a");
    assert!(unknown_provider(&events[1].provider));
    assert!(!classifier.verified.contains_key(&unproven.id));
    assert_eq!(events[0].delta, original.delta);
    assert_eq!(events[1].delta, unproven.delta);

    // 有实存竞争时必须撤回；重启且竞争日志已轮转也不能复用已拒绝证明。
    let mut competitor = accepted.clone();
    competitor.id = "competing".into();
    competitor.relay_id = "supplier-b".into();
    disk.capture_proxy(&[competitor]).unwrap();
    let mut events = [original.clone()];
    apply(&mut classifier, &mut events, &disk);
    assert!(unknown_provider(&events[0].provider));
    assert!(classifier.verified[&original.id].rejected);
    disk.save(&classifier.verified, &BTreeMap::new()).unwrap();
    drop(disk);
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    let mut reopened = RequestEvidenceCache::default();
    reopened.restore_verified(disk.load_verified(cutoff).unwrap());
    let mut events = [original.clone()];
    apply(&mut reopened, &mut events, &disk);
    assert!(unknown_provider(&events[0].provider));
    assert!(reopened.verified[&original.id].rejected);
}

#[test]
fn fresh_terminal_pair_rechecks_rejected_proof_across_refresh_and_reopen() -> anyhow::Result<()> {
    let at = Local::now().timestamp_millis() - 600_000;
    let cutoff = Local::now().date_naive() - Days::days(1);
    let root = tempfile::tempdir()?;
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;
    let mut proof = request(at - 40_304);
    proof.final_response_evidence = Some("final-response-v1".into());
    proof.final_response_id = Some("response-a".into());
    let mut original = event(at);
    original.last = Some(original.delta);
    let mut index = RequestEvidenceCache::default();
    index.records.push(proof.clone());
    assert_eq!(attribute(&mut index, &mut [original.clone()])["recoveredEvents"], 1);
    // A second equal count made the previous count-only match ambiguous.
    let mut rival = proof.clone();
    rival.id = "other-request".into();
    rival.final_response_id = Some("other-response".into());
    index.records.push(rival);
    attribute(&mut index, &mut [original.clone()]);
    assert!(index.verified[&original.id].rejected);
    assert!(index.verified[&original.id].ambiguity_rejected);
    disk.save(&index.verified, &BTreeMap::new())?;
    original.native_response_id = Some(NativeResponseIdentity {
        id: "response-a".into(), full_counts: true, delayed_at: Some(at - 40_312),
    });
    for pass in ["cache-only", "fresh", "refresh", "reopen"] {
        if pass != "refresh" {
            drop(disk);
            disk = provider_cache::ProviderCache::default();
            disk.open(root.path(), cutoff)?;
            index = RequestEvidenceCache::default();
            index.restore_verified(disk.load_verified(cutoff)?);
        }
        if pass == "fresh" {
            disk.capture_proxy(std::slice::from_ref(&proof))?;
        }
        let mut row = original.clone();
        index.supplement_captured(std::slice::from_ref(&row), &BTreeMap::new(), &disk);
        index.attribute_with_cache(std::slice::from_mut(&mut row), &mut BTreeMap::new(), &BTreeMap::new(), &disk);
        if pass == "cache-only" {
            assert!(unknown_provider(&row.provider));
            assert!(index.verified[&row.id].rejected);
        } else {
            assert_eq!(row.provider_source.as_deref(), Some("request-log-exact"), "{pass}");
            assert_eq!(row.provider, proof.relay_id);
            assert!(!index.verified[&row.id].rejected);
        }
        assert_eq!((row.last, row.delta, row.total), (original.last, original.delta, original.total));
        disk.save(&index.verified, &BTreeMap::new())?;
    }
    Ok(())
}

#[test]
fn v293_rejected_json_without_reason_stays_rejected_with_fresh_terminal() -> anyhow::Result<()> {
    let at = Local::now().timestamp_millis() - 600_000;
    let cutoff = Local::now().date_naive() - Days::days(1);
    let root = tempfile::tempdir()?;
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;
    let mut proof = request(at - 40_304);
    proof.final_response_evidence = Some("final-response-v1".into());
    proof.final_response_id = Some("response-a".into());
    let mut original = event(at);
    original.last = Some(original.delta);
    let mut index = RequestEvidenceCache::default();
    index.records.push(proof.clone());
    assert_eq!(
        attribute(&mut index, &mut [original.clone()])["recoveredEvents"],
        1
    );
    let accepted = &index.verified[&original.id];
    let legacy = json!({
        "key": &accepted.key, "at": at, "request": &proof,
        "rejected": true, "version": 1
    });
    let db = rusqlite::Connection::open(provider_cache::database_path(root.path())?)?;
    db.execute(
        "INSERT INTO verified_requests(id,at,data) VALUES (?1,?2,?3)",
        rusqlite::params![original.id.as_slice(), at, legacy.to_string()],
    )?;
    disk.capture_proxy(&[proof])?;
    original.native_response_id = Some(NativeResponseIdentity {
        id: "response-a".into(),
        full_counts: true,
        delayed_at: Some(at - 40_312),
    });

    let mut index = RequestEvidenceCache::default();
    index.restore_verified(disk.load_verified(cutoff)?);
    let mut row = original.clone();
    index.supplement_captured(std::slice::from_ref(&row), &BTreeMap::new(), &disk);
    index.attribute_with_cache(
        std::slice::from_mut(&mut row),
        &mut BTreeMap::new(),
        &BTreeMap::new(),
        &disk,
    );
    assert!(index.verified[&row.id].rejected);
    assert!(!index.verified[&row.id].ambiguity_rejected);
    assert!(row == original);
    Ok(())
}

#[test]
fn matching_terminal_ids_distinguish_equal_usage_in_the_same_session() {
    let at = Local::now().timestamp_millis() - 600_000;
    let root = tempfile::tempdir().unwrap();
    let cutoff = Local::now().date_naive() - Days::days(1);
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    let mut events = [event(at), event(at + 1_000)];
    events[1].id = [8; 32];
    events[1].original_id = events[1].id;
    let mut requests = Vec::new();
    for (i, event) in events.iter_mut().enumerate() {
        let response_id = format!("response-{i}-{}", "r".repeat(9_000));
        let timestamp = DateTime::parse_from_rfc3339(&event.timestamp)
            .unwrap()
            .timestamp_millis();
        // The second native count was written after the usual 30-second matching window.
        let mut request = request(if i == 1 { timestamp - 40_302 } else { timestamp });
        request.id = format!("request-{i}-{}", "q".repeat(400));
        request.relay_id = format!("supplier-{i}");
        request.final_response_id = Some(response_id.clone());
        request.final_response_evidence = Some("final-response-v1".into());
        event.last = Some(event.delta);
        event.native_response_id = Some(NativeResponseIdentity {
            id: response_id.into(),
            full_counts: true,
            delayed_at: None,
        });
        requests.push(request);
    }
    disk.capture_proxy(&requests).unwrap();
    let db =
        rusqlite::Connection::open(provider_cache::database_path(root.path()).unwrap()).unwrap();
    db.execute(
        "UPDATE capture_retention SET floor=?1 WHERE kind='proxy_legacy_until'",
        [at + 300_000],
    )
    .unwrap();
    drop(db);

    let original = events.clone();
    let mut classifier = RequestEvidenceCache::default();
    classifier.supplement_captured(&events, &BTreeMap::new(), &disk);
    classifier.attribute_with_cache(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk);
    for (i, event) in events.iter().enumerate() {
        assert_eq!(event.provider, format!("supplier-{i}"));
        assert_eq!(event.provider_source.as_deref(), Some("request-log-exact"));
        assert_eq!(event.delta, original[i].delta);
    }

    // 复用同一终态 ID 的竞争请求不能被长 ID 或窗口裁剪掩盖。
    let mut competing = requests[0].clone();
    competing.id = "competing-request".into();
    competing.relay_id = "competing-supplier".into();
    disk.capture_proxy(&[competing]).unwrap();
    let mut events = original;
    classifier.supplement_captured(&events, &BTreeMap::new(), &disk);
    classifier.attribute_with_cache(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk);
    assert!(unknown_provider(&events[0].provider));
    assert!(classifier.verified[&events[0].id].rejected);
    assert_eq!(events[1].provider, "supplier-1");
}

#[test]
fn concurrent_collector_preserves_fresh_rejections_and_retries_new_ones() {
    let root = tempfile::tempdir().unwrap();
    let cutoff = Local::now().date_naive();
    let now = Local::now().timestamp_millis();
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    let writer =
        rusqlite::Connection::open(provider_cache::database_path(root.path()).unwrap()).unwrap();
    let first = request(now);
    let mut second = request(now + 1);
    second.id = "second".into();
    disk.capture_proxy(&[first.clone(), second.clone()])
        .unwrap();
    let mut changed_first = first.clone();
    changed_first.relay_id = "conflict".into();
    let mut changed_second = second.clone();
    changed_second.relay_id = "conflict".into();
    let initial = disk.rejected_proxy_ids([&changed_first]).unwrap();
    assert_eq!(initial, HashSet::from([first.id.clone()]));
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(disk.rejected_proxy_ids([&first]).unwrap(), initial);
    assert!(disk.rejected_proxy_ids([&first, &changed_second]).is_err());
    assert_eq!(
        disk.rejected_proxy_ids_read_only([&first, &second])
            .unwrap(),
        initial
    );
    writer.execute_batch("COMMIT").unwrap();
    let both = HashSet::from([first.id.clone(), second.id.clone()]);
    assert_eq!(
        disk.rejected_proxy_ids([&first, &changed_second]).unwrap(),
        both
    );
    drop(disk);
    let reopened = provider_cache::ProviderCache::read_snapshot(root.path(), cutoff).unwrap();
    assert_eq!(
        reopened
            .rejected_proxy_ids_read_only([&first, &second])
            .unwrap(),
        both
    );
}

#[test]
fn successful_request_without_usage_still_competes_after_rotation() {
    let root = tempfile::tempdir().unwrap();
    let at = Local::now().timestamp_millis();
    let cutoff = Local::now().date_naive() - Days::days(1);
    let exact = request(at);
    let mut competitor = request(at + 1);
    competitor.id = "request-without-counts".into();
    competitor.relay_id = "supplier-b".into();
    competitor.usage = None;
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    disk.capture_proxy(&[exact, competitor.clone()]).unwrap();
    drop(disk);
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    let saved = disk.captured_proxy(SESSION, at - 1000, at + 1000).unwrap();
    assert!(saved.rows.contains(&competitor));
    let mut events = [event(at)];
    let mut cache = RequestEvidenceCache::default();
    cache.supplement_captured(&events, &BTreeMap::new(), &disk);
    cache.attribute_with_cache(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk);
    assert!(unknown_provider(&events[0].provider));
    assert!(cache.verified.is_empty());
}

#[test]
fn retained_session_context_survives_reopening_without_the_request_log() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let at = Local::now().timestamp_millis() - 600_000;
    let cutoff = Local::now().date_naive() - Days::days(1);
    let aliases = BTreeMap::from([("session-alias".to_owned(), SESSION.to_owned())]);
    let mut before = request(at - 300_000);
    before.thread_id = "session-alias".into();
    let mut after = request(at + 360_000);
    after.id = "request-b".into();
    after.relay_id = "supplier-b".into();
    after.relay_name = "Supplier B".into();
    let mut unrelated = request(at);
    unrelated.id = "unrelated-request".into();
    unrelated.thread_id = "unrelated-session".into();
    unrelated.relay_id = "supplier-c".into();
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;
    disk.capture_proxy(&[before, after, unrelated])?;
    drop(disk);

    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;
    assert!(
        disk.captured_proxy(SESSION, at - 120_000, at + 120_000)?
            .rows
            .is_empty()
    );
    assert!(
        disk.captured_proxy("session-alias", at - 120_000, at + 120_000)?
            .rows
            .is_empty()
    );
    for (offset, session, provider, name) in [
        (0, "session-alias", "supplier-a", "Supplier A"),
        (330_000, SESSION, "supplier-b", "Supplier B"),
    ] {
        let mut original = event(at + offset);
        original.session = session.into();
        // 不匹配的用量不能建立精确证明。
        original.delta = Tokens::new(111, 20, 12);
        original.total = original.delta;
        let mut events = [original.clone()];
        let mut cache = RequestEvidenceCache::default();
        let mut names = BTreeMap::new();
        cache.refresh(&root.path().join("missing-request-log.jsonl"));
        cache.supplement_captured(&events, &aliases, &disk);
        assert_eq!(cache.records.len() + cache.context_records.len(), 2);
        if offset == 0 {
            assert!(cache.records.is_empty());
        }
        let stats = cache.attribute_with_cache(&mut events, &mut names, &aliases, &disk);
        assert_eq!(stats["recoveredEvents"], 0);
        assert!(cache.verified.is_empty());
        assert!(events[0] == original);

        assert_eq!(cache.infer_providers(&mut events, &mut names, &aliases), 1);
        assert_eq!(events[0].provider, provider);
        assert_eq!(names[provider], name);
        assert_eq!(
            events[0].provider_source.as_deref(),
            Some(SESSION_PROVIDER_INFERENCE)
        );
        events[0].provider.clear();
        events[0].provider_source = None;
        assert!(events[0] == original);
        assert!(cache.verified.is_empty());
    }

    // 事后收到精确请求时，直接证明仍先于推断。
    let mut exact = request(at);
    exact.id = "exact-request".into();
    exact.relay_id = "supplier-d".into();
    disk.capture_proxy(&[exact])?;
    let mut cache = RequestEvidenceCache::default();
    let mut events = [event(at)];
    let mut names = BTreeMap::new();
    cache.supplement_captured(&events, &aliases, &disk);
    assert_eq!(
        cache.attribute_with_cache(&mut events, &mut names, &aliases, &disk)["recoveredEvents"],
        1
    );
    assert_eq!(cache.infer_providers(&mut events, &mut names, &aliases), 0);
    assert_eq!(events[0].provider, "supplier-d");
    assert_eq!(
        events[0].provider_source.as_deref(),
        Some("request-log-exact")
    );
    Ok(())
}

#[test]
fn retained_context_keeps_competing_neighbors_and_terminal_boundaries() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let at = Local::now().timestamp_millis() - 600_000;
    let cutoff = Local::now().date_naive() - Days::days(1);
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;
    let mut first = request(at - 300_000);
    first.final_response_id = Some("native-response".into());
    first.final_response_evidence = Some("final-response-supplier-v1".into());
    first.usage.as_mut().unwrap().cached_tokens = None;
    first.usage.as_mut().unwrap().cached_tokens_known = Some(false);
    let mut other = first.clone();
    other.id = "competing-request".into();
    other.relay_id = "supplier-b".into();
    other.final_response_id = Some("other-response".into());
    disk.capture_proxy(&[first, other])?;

    let original = event(at);
    let mut events = [original.clone()];
    let mut cache = RequestEvidenceCache::default();
    cache.supplement_captured(&events, &BTreeMap::new(), &disk);
    assert!(cache.records.is_empty());
    assert_eq!(cache.context_records.len(), 2);
    cache.attribute_with_cache(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk);
    assert_eq!(
        cache.infer_providers(&mut events, &mut BTreeMap::new(), &BTreeMap::new()),
        0
    );
    assert!(events[0] == original);

    // 窗口外唯一的同 ID 请求也仅用于上下文，不能新增直接证明。
    cache.context_records.retain(|request| {
        request.final_response_id.as_deref() == Some("native-response")
    });
    let mut terminal = original;
    terminal.native_response_id = Some(NativeResponseIdentity {
        id: "native-response".into(),
        full_counts: true,
        delayed_at: None,
    });
    events[0] = terminal.clone();
    cache.attribute_with_cache(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk);
    assert_eq!(
        cache.infer_providers(&mut events, &mut BTreeMap::new(), &BTreeMap::new()),
        0
    );
    assert!(events[0] == terminal);
    assert!(cache.verified.is_empty());
    Ok(())
}

#[test]
fn physical_append_window_covers_only_complete_ordered_rows() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("request-log.jsonl");
    let at = Local::now().timestamp_millis();
    let mut earlier = json!(request(at));
    earlier["appendedAtMs"] = json!(at);
    earlier["displayOnly"] = json!("x".repeat(4 * 1024 * 1024));
    let mut later = json!(request(at + 10_000));
    later["id"] = json!("later");
    later["appendedAtMs"] = json!(at + 10_000);
    let mut classifier = RequestEvidenceCache::default();
    for (rows, tail, expected) in [
        ([&earlier, &later], "", Some((at + 1, at + 9_999))),
        ([&later, &earlier], "", None),
        ([&earlier, &later], "{\"id\":\"unfinished\"}", None),
    ] {
        fs::write(&path, format!("{}\n{}\n{tail}", rows[0], rows[1])).unwrap();
        classifier.refresh(&path);
        assert_eq!(classifier.records.len(), 2);
        assert_eq!(classifier.replay_window, expected);
    }
}

#[test]
fn enriched_disk_observation_keeps_legacy_projection_after_reopen() {
    let root = tempfile::tempdir().unwrap();
    let at = Local::now().timestamp_millis();
    let cutoff = Local::now().date_naive() - Days::days(1);
    let legacy = request(at);
    let mut wire = serde_json::to_value(&legacy).unwrap();
    wire["finalResponseId"] = json!("response-a");
    wire["usage"]["cachedTokensKnown"] = json!(true);
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    disk.capture_proxy(std::slice::from_ref(&legacy)).unwrap();
    let current: RequestEvidence = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(
        disk.capture_proxy(std::slice::from_ref(&current)).unwrap(),
        1
    );
    drop(disk);
    let db =
        rusqlite::Connection::open(provider_cache::database_path(root.path()).unwrap()).unwrap();
    let legacy_data: String = db
        .query_row("SELECT data FROM completed_proxy_requests", [], |row| {
            row.get(0)
        })
        .unwrap();
    // 旧程序去掉 relayName 后比较两个完整的 JSON 对象。
    assert_eq!(
        serde_json::from_str::<Value>(&legacy_data).unwrap(),
        serde_json::to_value(&legacy).unwrap()
    );
    assert_eq!(
        db.execute(
            "INSERT OR IGNORE INTO completed_proxy_requests VALUES(?1,?2,?3,?4)",
            rusqlite::params![
                legacy.id,
                legacy.timestamp_ms,
                legacy.thread_id,
                legacy_data
            ],
        )
        .unwrap(),
        0
    );
    drop(db);

    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    assert!(
        disk.rejected_proxy_ids_read_only([&current])
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        disk.capture_proxy(std::slice::from_ref(&current)).unwrap(),
        0
    );
    assert_eq!(disk.capture_proxy(&[legacy]).unwrap(), 0);
    let mut cache = RequestEvidenceCache::default(); // 轮转后仅剩 SQLite 证据。
    let original = event(at);
    let mut events = [original.clone()];
    cache.supplement_captured(&events, &BTreeMap::new(), &disk);
    cache.attribute_with_cache(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk);
    assert_eq!(events[0].provider, "supplier-a");
    assert_eq!(events[0].id, original.id);
    assert_eq!(events[0].delta, original.delta);

    wire["finalResponseId"] = json!("response-b");
    let conflicting: RequestEvidence = serde_json::from_value(wire).unwrap();
    disk.capture_proxy(&[conflicting]).unwrap();
    assert!(
        disk.rejected_proxy_ids_read_only([&current])
            .unwrap()
            .contains(&current.id)
    );
    let db =
        rusqlite::Connection::open(provider_cache::database_path(root.path()).unwrap()).unwrap();
    let extra: usize = db
        .query_row(
            "SELECT count(*) FROM completed_proxy_request_extra",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(extra, 0);
}

#[test]
fn rotated_legacy_verified_zero_is_reused_only_by_its_original_event() {
    let at = Local::now().timestamp_millis();
    let root = tempfile::tempdir().unwrap();
    let cutoff = Local::now().date_naive() - Days::days(1);
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    let mut legacy = request(at);
    legacy.usage.as_mut().unwrap().cached_tokens = Some(0);
    let mut original = event(at);
    original.delta = Tokens::new(100, 0, 10);
    original.total = original.delta;
    let saved = VerifiedAttribution {
        key: RequestMatchKey {
            session: original.session.clone(),
            model: original.model.clone(),
            input: 100,
            output: 10,
            cached: 0,
        },
        at,
        request: legacy.clone(),
        rejected: false,
        ambiguity_rejected: false,
        version: 1,
    };
    disk.capture_proxy(std::slice::from_ref(&legacy)).unwrap();
    disk.save(&HashMap::from([(original.id, saved)]), &BTreeMap::new())
        .unwrap();
    drop(disk);

    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    let mut cache = RequestEvidenceCache::default();
    cache.restore_verified(disk.load_verified(cutoff).unwrap());
    let mut events = [original.clone()];
    cache.supplement_captured(&events, &BTreeMap::new(), &disk);
    let apply = |cache: &mut RequestEvidenceCache, events: &mut [UsageEvent]| {
        cache.attribute_with_cache(events, &mut BTreeMap::new(), &BTreeMap::new(), &disk);
    };
    apply(&mut cache, &mut events);
    assert_eq!(
        events[0].provider_source.as_deref(),
        Some("request-log-exact")
    );
    assert_eq!(events[0].provider, "supplier-a");
    assert_eq!(events[0].delta, original.delta);
    assert!(!cache.verified[&original.id].rejected);
    assert!(
        cache.verified[&original.id]
            .request
            .known_cached()
            .is_none()
    );

    let mut other = original.clone();
    other.id = [8; 32];
    other.original_id = other.id;
    let mut events = [other];
    apply(&mut cache, &mut events);
    assert!(unknown_provider(&events[0].provider));
    assert!(!cache.verified.contains_key(&events[0].id));

    let mut conflict = legacy;
    let usage = conflict.usage.as_mut().unwrap();
    usage.cached_tokens = Some(1);
    usage.cached_tokens_known = Some(true);
    cache.records = vec![conflict];
    let mut events = [original.clone()];
    apply(&mut cache, &mut events);
    assert!(unknown_provider(&events[0].provider));
    assert!(cache.verified[&original.id].rejected);
    disk.save(&cache.verified, &BTreeMap::new()).unwrap();
    drop(disk);

    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    let mut cache = RequestEvidenceCache::default();
    cache.restore_verified(disk.load_verified(cutoff).unwrap());
    assert!(cache.verified[&original.id].rejected);
}

#[test]
fn missing_cache_waits_for_evidence_and_never_replaces_a_known_count() {
    let at = Local::now().timestamp_millis();
    for exact in [0, 20] {
        let root = tempfile::tempdir().unwrap();
        let cutoff = Local::now().date_naive() - Days::days(1);
        let mut disk = provider_cache::ProviderCache::default();
        disk.open(root.path(), cutoff).unwrap();
        let mut pending = request(at);
        pending.usage.as_mut().unwrap().cached_tokens = Some(0);
        let mut confirmed = pending.clone();
        confirmed.usage.as_mut().unwrap().cached_tokens = Some(exact);
        confirmed.usage.as_mut().unwrap().cached_tokens_known = Some(true);
        confirmed.final_response_id = Some("response-a".into());
        let mut original = event(at);
        original.delta = Tokens::new(100, exact, 10);
        original.total = original.delta;
        for flag in [None, Some(false)] {
            pending.usage.as_mut().unwrap().cached_tokens_known = flag;
            assert!(pending.keys().is_empty());
            disk.capture_proxy(std::slice::from_ref(&pending)).unwrap();
            let mut cache = RequestEvidenceCache::default();
            let mut events = [original.clone()];
            cache.supplement_captured(&events, &BTreeMap::new(), &disk);
            cache.attribute_with_cache(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk);
            assert!(unknown_provider(&events[0].provider));
            assert!(
                disk.rejected_proxy_ids_read_only([&pending])
                    .unwrap()
                    .is_empty()
            );
        }
        disk.capture_proxy(std::slice::from_ref(&confirmed))
            .unwrap();
        drop(disk);
        let mut disk = provider_cache::ProviderCache::default();
        disk.open(root.path(), cutoff).unwrap();
        assert_eq!(
            disk.capture_proxy(std::slice::from_ref(&pending)).unwrap(),
            0
        );
        let mut cache = RequestEvidenceCache::default();
        cache.records.push(pending.clone());
        let mut events = [original.clone()];
        cache.supplement_captured(&events, &BTreeMap::new(), &disk);
        cache.attribute_with_cache(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk);
        assert_eq!(
            events[0].provider_source.as_deref(),
            Some("request-log-exact")
        );
        assert_eq!(events[0].id, original.id);
        assert_eq!(events[0].delta, original.delta);
        assert_eq!(cache.records.len(), 1);
        let mut conflict = confirmed.clone();
        conflict.usage.as_mut().unwrap().cached_tokens = Some(exact + 1);
        assert!(
            disk.rejected_proxy_ids([&conflict, &pending])
                .unwrap()
                .contains(&pending.id)
        );
        assert!(
            disk.rejected_proxy_ids_read_only([&confirmed])
                .unwrap()
                .contains(&pending.id)
        );
    }
}

#[test]
fn sparse_observation_cannot_bridge_contradictory_receipts() {
    let at = Local::now().timestamp_millis();
    let root = tempfile::tempdir().unwrap();
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), Local::now().date_naive()).unwrap();
    let sparse = request(at);
    let mut a = sparse.clone();
    a.final_response_id = Some("response-a".into());
    let mut b = sparse.clone();
    b.final_response_id = Some("response-b".into());
    for rows in [[&a, &sparse, &b], [&sparse, &b, &a], [&b, &a, &sparse]] {
        assert!(
            disk.rejected_proxy_ids_read_only(rows)
                .unwrap()
                .contains(&a.id)
        );
    }
    assert!(disk.rejected_proxy_ids_read_only([&a]).unwrap().is_empty());
    disk.capture_proxy(&[a.clone(), a.clone()]).unwrap();
    assert!(
        disk.rejected_proxy_ids_read_only([&a])
            .unwrap()
            .contains(&a.id)
    );
}

#[test]
fn ordinary_model_namespace_is_not_provider_evidence() {
    let names = BTreeMap::from([
        ("namespace".to_owned(), "Namespace".to_owned()),
        ("relay/one".to_owned(), "Relay One".to_owned()),
    ]);
    assert!(unknown_provider(usage_provider(
        "namespace/model",
        "custom",
        &names
    )));
    assert_eq!(
        usage_provider("namespace/model", "supplier-b", &names),
        "supplier-b"
    );
    assert_eq!(usage_provider("namespace/model", "openai", &names), "");

    let aggregate =
        codex_plus_core::aggregate_catalog::aggregate_model_id("relay/one", "upstream/model");
    assert!(unknown_provider(usage_provider(
        &aggregate, "custom", &names
    )));
    assert_eq!(
        usage_provider(&aggregate, "supplier-b", &names),
        "supplier-b"
    );
    assert!(!unknown_model(&aggregate));
    assert!(!unknown_model("cpx-member/group/auto"));
    assert!(unknown_provider(usage_provider(
        "cpx-removed/model",
        "custom",
        &names
    )));
}

#[test]
fn routed_supplier_requires_successful_request_evidence() {
    let at = Local::now().timestamp_millis();
    let route = codex_plus_core::aggregate_catalog::aggregate_model_id("supplier-a", "model-a");
    let names = BTreeMap::from([("supplier-a".to_owned(), "Supplier A".to_owned())]);
    let mut routed = event(at);
    routed.model = route;
    routed.provider = usage_provider(&routed.model, "custom", &names).to_owned();
    assert!(unknown_provider(&routed.provider));

    let before = routed.delta;
    let mut successful = request(at);
    successful.model.clone_from(&routed.model);
    successful.relay_id = "supplier-b".into();
    successful.relay_name = "Supplier B".into();
    let mut cache = RequestEvidenceCache::default();
    cache.records.push(successful);
    let mut events = vec![routed];
    assert_eq!(attribute(&mut cache, &mut events)["recoveredEvents"], 1);
    assert_eq!(events[0].provider, "supplier-b");
    assert_eq!(events[0].delta, before);
}

#[test]
fn provider_placeholders_can_be_recovered_only_by_exact_request() {
    let at = Local::now().timestamp_millis();
    for provider in [
        "",
        "unknown",
        "CUSTOM",
        "codex_plus_managed",
        " Codex-Plus-Gateway ",
        " Null ",
        "UNDEFINED",
    ] {
        assert!(unknown_provider(provider), "{provider}");
        let mut cache = RequestEvidenceCache::default();
        cache.records.push(request(at));
        let mut candidate = event(at);
        candidate.provider = provider.into();
        let mut events = vec![candidate.clone()];
        assert_eq!(attribute(&mut cache, &mut events)["recoveredEvents"], 1);
        assert_eq!(events[0].provider, "supplier-a");

        candidate.delta.cached_known = false;
        let mut unverified = vec![candidate];
        let mut fresh = RequestEvidenceCache::default();
        fresh.records.push(request(at));
        assert_eq!(attribute(&mut fresh, &mut unverified)["recoveredEvents"], 0);
        assert!(unknown_provider(&unverified[0].provider));
    }
    assert!(!unknown_provider("supplier-a"));
}

#[test]
fn model_placeholders_are_not_exact_matching_keys() {
    let at = Local::now().timestamp_millis();
    for model in [
        "",
        " Unknown ",
        "DEFAULT",
        "null",
        "undefined",
        "AUTO",
        "Group/daily",
    ] {
        assert!(unknown_model(model), "{model}");
        let mut first = event(at);
        first.model = model.into();
        let known = event(at);
        first.merge_duplicate_context(&known, &BTreeMap::new());
        assert_eq!(first.model, "model-a");
        assert!(!first.context_conflicts.any());

        let mut ambiguous = event(at);
        ambiguous.id = [8; 32];
        ambiguous.model = model.into();
        let mut events = vec![event(at), ambiguous];
        let mut cache = RequestEvidenceCache::default();
        cache.records.push(request(at));
        assert_eq!(attribute(&mut cache, &mut events)["recoveredEvents"], 0);
        assert!(events.iter().all(|event| unknown_provider(&event.provider)));

        let mut invalid_request = request(at);
        invalid_request.model = model.into();
        invalid_request.upstream_model = model.into();
        assert!(invalid_request.keys().is_empty());
    }
    assert!(!unknown_model("namespace/model"));

    let mut routed = request(at);
    routed.model = "group/daily".into();
    assert_eq!(routed.keys().len(), 2);
    assert_eq!(routed.keys()[0].model, "model-a");
    assert_eq!(routed.keys()[1].model, "");
}

#[test]
fn exact_event_evidence_fills_placeholder_model_only_when_counts_match() {
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("settings.json");
    let mut original = event(Local::now().timestamp_millis());
    original.model = "group/daily".into();
    original.provider = "codex-plus-gateway".into();
    let mut proof = json!({
        "eventId": original.id.iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
        "session": original.session, "timestamp": original.timestamp, "model": "model-a",
        "role": original.role, "input": 100, "output": 10, "cached": 20,
        "provider": "supplier-a", "providerName": "Supplier A",
        "source": "upstream-exact-bidirectional"
    });
    for valid in [true, false] {
        proof["input"] = json!(if valid { 100 } else { 101 });
        fs::write(
            settings.with_file_name("usage-provider-evidence.json"),
            serde_json::to_vec(&json!({"version": 1, "records": [proof.clone()]})).unwrap(),
        )
        .unwrap();
        let mut index = Index::default();
        let mut snapshot = Snapshot {
            events: vec![original.clone()],
            ..Snapshot::default()
        };
        index.supplement_legacy_evidence(&settings, &mut snapshot);
        assert_eq!(
            snapshot.provider_evidence["appliedEvents"],
            usize::from(valid)
        );
        if valid {
            assert_eq!(snapshot.events[0].model, "model-a");
            assert_eq!(snapshot.events[0].provider, "supplier-a");
        } else {
            assert!(unknown_model(&snapshot.events[0].model));
            assert!(unknown_provider(&snapshot.events[0].provider));
        }
    }
}

#[test]
fn legacy_inferred_supplier_is_upgraded_by_direct_record_and_revoked_on_removal() {
    let root = tempfile::tempdir().unwrap();
    let settings = root.path().join("settings.json");
    let path = settings.with_file_name("usage-provider-evidence.json");
    let original = event(Local::now().timestamp_millis());
    let mut proof = json!({
        "eventId": original.id.iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
        "session": original.session, "timestamp": original.timestamp, "model": original.model,
        "role": original.role, "input": 100, "output": 10, "cached": 20,
        "provider": "supplier-a", "providerName": "Supplier A",
        "source": SESSION_PROVIDER_INFERENCE
    });
    let mut index = Index::default();
    let mut snapshot = Snapshot {
        events: vec![original.clone()],
        ..Snapshot::default()
    };
    fs::write(&path, json!({"version":1,"records":[proof.clone()]}).to_string()).unwrap();
    index.supplement_legacy_evidence(&settings, &mut snapshot);
    assert_eq!(snapshot.events[0].provider_source.as_deref(), Some(SESSION_PROVIDER_INFERENCE));

    proof["source"] = json!("upstream-exact-bidirectional");
    proof["provider"] = json!("supplier-b");
    proof["providerName"] = json!("Supplier B");
    fs::write(&path, json!({"version":1,"records":[proof]}).to_string()).unwrap();
    index.supplement_legacy_evidence(&settings, &mut snapshot);
    assert_eq!(snapshot.events[0].provider, "supplier-b");
    assert_eq!(snapshot.events[0].provider_source.as_deref(), Some("upstream-exact-bidirectional"));
    assert_eq!(snapshot.events[0].model, original.model);
    assert_eq!(snapshot.events[0].delta, original.delta);

    fs::remove_file(&path).unwrap();
    let mut fresh = Snapshot {
        events: vec![original.clone()],
        ..Snapshot::default()
    };
    index.supplement_legacy_evidence(&settings, &mut fresh);
    assert_eq!(fresh.provider_evidence["status"], "absent");
    assert!(fresh.events[0] == original);
}

#[test]
fn duplicate_provider_conflicts_cannot_be_masked_by_model_namespace() {
    let names = BTreeMap::from([("namespace".to_owned(), "Namespace".to_owned())]);
    let mut first = event(Local::now().timestamp_millis());
    first.model = "namespace/model".into();
    first.provider = "supplier-a".into();
    let mut second = first.clone();
    second.provider = "supplier-b".into();

    for (mut left, right) in [(first.clone(), second.clone()), (second, first)] {
        left.merge_duplicate_context(&right, &names);
        assert!(left.context_conflicts.provider);
        assert_eq!(left.provider, "");
        left.merge_duplicate_context(&right, &names);
        assert!(left.context_conflicts.provider);
        assert_eq!(left.provider, "");
    }
}

#[test]
fn conflicting_saved_attribution_stays_rejected_after_reopen() {
    let at = Local::now().timestamp_millis();
    let cutoff = Local::now().date_naive() - Days::days(RETENTION_DAYS - 1);
    for case in [
        "model", "provider", "role", "turn", "recorded-provider", "uncertain-recorded-provider",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut disk = provider_cache::ProviderCache::default();
        disk.open(dir.path(), cutoff).unwrap();
        let mut cache = RequestEvidenceCache::default();
        let mut proof = request(at);
        proof.final_response_evidence = Some("final-response-v1".into());
        proof.final_response_id = Some("response-a".into());
        cache.records.push(proof.clone());
        let mut original = vec![event(at)];
        assert_eq!(attribute(&mut cache, &mut original)["recoveredEvents"], 1);
        disk.save(&cache.verified, &BTreeMap::new()).unwrap();

        let mut conflicting = event(at);
        match case {
            "model" => conflicting.context_conflicts.model = true,
            "provider" => conflicting.context_conflicts.provider = true,
            "role" => conflicting.context_conflicts.role = true,
            "turn" => conflicting.context_conflicts.turn = true,
            "recorded-provider" => conflicting.provider = "supplier-b".into(),
            "uncertain-recorded-provider" => {
                conflicting.provider = "supplier-b".into();
                conflicting.count_uncertain = true;
            }
            _ => unreachable!(),
        }
        let mut events = vec![conflicting];
        let report = attribute(&mut cache, &mut events);
        assert_eq!(report["recoveredEvents"], 0, "{case}");
        assert!(cache.verified[&events[0].id].rejected, "{case}");
        if matches!(case, "recorded-provider" | "uncertain-recorded-provider") {
            assert!(events[0].provider.is_empty(), "{case}");
            assert!(events[0].context_conflicts.provider);
            assert_eq!(report["directProviderConflicts"], 1);
            assert_eq!(events[0].delta, original[0].delta);
        }
        disk.save(&cache.verified, &BTreeMap::new()).unwrap();
        drop(disk);

        let mut reopened = provider_cache::ProviderCache::default();
        reopened.open(dir.path(), cutoff).unwrap();
        let mut restored = RequestEvidenceCache::default();
        restored.restore_verified(reopened.load_verified(cutoff).unwrap());
        restored.records.push(proof);
        let mut later = vec![event(at)];
        later[0].last = Some(later[0].delta);
        later[0].native_response_id = Some(NativeResponseIdentity {
            id: "response-a".into(),
            full_counts: true,
            delayed_at: None,
        });
        assert_eq!(
            attribute(&mut restored, &mut later)["recoveredEvents"],
            0,
            "{case}"
        );
        assert!(unknown_provider(&later[0].provider), "{case}");
        assert!(restored.verified[&later[0].id].rejected, "{case}");
    }
}

#[test]
fn unloaded_conflict_and_failed_save_do_not_restore_an_old_proof() {
    let at = Local::now().timestamp_millis();
    let cutoff = Local::now().date_naive() - Days::days(RETENTION_DAYS - 1);
    let dir = tempfile::tempdir().unwrap();
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(dir.path(), cutoff).unwrap();
    let mut original = RequestEvidenceCache::default();
    original.records.push(request(at));
    assert_eq!(
        attribute(&mut original, &mut [event(at)])["recoveredEvents"],
        1
    );
    disk.save(&original.verified, &BTreeMap::new()).unwrap();

    let mut pending = RequestEvidenceCache::default();
    let mut conflicting = event(at);
    conflicting.context_conflicts.model = true;
    attribute(&mut pending, &mut [conflicting]);
    assert!(pending.verified[&event(at).id].rejected);
    let mut unavailable = provider_cache::ProviderCache::default();
    assert!(
        unavailable
            .save(&pending.verified, &BTreeMap::new())
            .is_err()
    );

    pending.restore_verified(disk.load_verified(cutoff).unwrap());
    assert!(pending.verified[&event(at).id].rejected);
    disk.save(&pending.verified, &BTreeMap::new()).unwrap();
    drop(disk);

    let mut reopened = provider_cache::ProviderCache::default();
    reopened.open(dir.path(), cutoff).unwrap();
    let mut restored = RequestEvidenceCache::default();
    restored.restore_verified(reopened.load_verified(cutoff).unwrap());
    restored.records.push(request(at));
    let mut later = vec![event(at)];
    assert_eq!(attribute(&mut restored, &mut later)["recoveredEvents"], 0);
    assert!(unknown_provider(&later[0].provider));
    assert!(restored.verified[&later[0].id].rejected);
}
