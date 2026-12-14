use super::*;

const SESSION: &str = "00000000-0000-4000-8000-000000000010";

fn event(at: i64) -> UsageEvent {
    UsageEvent {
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
fn pending_scan_accepts_a_unique_delayed_terminal_without_retries() {
    let at = Local::now().timestamp_millis() - 600_000;
    let mut original = event(at);
    original.last = Some(original.delta);
    original.terminal_response = Some("response-a".into());
    let mut proof = request(at - 40_302);
    proof.final_response_evidence = Some("final-response-v1".into());
    proof.final_response_id = Some("response-a".into());
    assert_eq!(at - proof.timestamp_ms, 40_312);
    let resolve = |event: &UsageEvent| {
        Ok(event.terminal_response.clone().map(|id| ResolvedTerminal { id, delayed_at: None, exact_observation: None }))
    };
    let scope = AttributionScope { targets: 0..1, gateway_blocked: false, native_blocked: true,
        paired_only: true, resolve_terminal: Some(&resolve) };
    let mut retried = proof.clone();
    retried.attempts = Some(2);
    retried.auto_retries = Some(1);
    let mut different = proof.clone();
    different.final_response_id = Some("other-response".into());
    let mut competitor = proof.clone();
    competitor.id = "other-request".into();
    competitor.relay_id = "other-supplier".into();
    competitor.usage.as_mut().unwrap().input_tokens = Some(101);
    for (requests, expected) in [
        (vec![proof.clone()], Some("request-log-exact")),
        (vec![retried], None), (vec![different], None), (vec![proof, competitor], None),
    ] {
        let mut cache = RequestEvidenceCache { records: requests, ..Default::default() };
        let mut rows = [original.clone()];
        cache.attribute_scoped(&mut rows, &mut BTreeMap::new(), &BTreeMap::new(), Some(&scope), None);
        assert_eq!(rows[0].provider_source.as_deref(), expected);
        assert_eq!(rows[0].provider, if expected.is_some() { "supplier-a" } else { "" });
        assert!(rows[0].delta == original.delta && rows[0].total == original.total);
    }
}

#[test]
fn exact_terminal_survives_gateway_completion_log_lag() -> anyhow::Result<()> {
    let at = Local::now().timestamp_millis() - 600_000;
    let cutoff = Local::now().date_naive() - Days::days(1);
    let root = tempfile::tempdir()?;
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;
    let mut original = event(at);
    original.last = Some(original.delta);
    original.terminal_response = Some("response-a".into());
    let mut proof = request(at);
    proof.timestamp_ms = at + 2_510;
    proof.final_response_id = original.terminal_response.as_deref().map(str::to_owned);
    proof.final_response_evidence = Some("final-response-v1".into());
    disk.capture_proxy(std::slice::from_ref(&proof))?;

    let resolve = |event: &UsageEvent| {
        Ok(event.terminal_response.clone().map(|id| ResolvedTerminal {
            id,
            delayed_at: None,
            exact_observation: Some(event.original_id),
        }))
    };
    let scope = AttributionScope {
        targets: 0..1,
        gateway_blocked: false,
        native_blocked: true,
        paired_only: true,
        resolve_terminal: Some(&resolve),
    };
    let mut competitor = proof.clone();
    competitor.id = "other-request".into();
    competitor.relay_id = "other-supplier".into();
    competitor.final_response_id = Some("other-response".into());
    for same_response in [None, Some(false), Some(true)] {
        // Reopen with the retained proof before adding a competing request with the same counts.
        if let Some(same_response) = same_response {
            if same_response {
                competitor.id = "conflicting-request".into();
                competitor.final_response_id.clone_from(&proof.final_response_id);
            }
            disk.capture_proxy(std::slice::from_ref(&competitor))?;
            drop(disk);
            disk = provider_cache::ProviderCache::default();
            disk.open(root.path(), cutoff)?;
        }
        let mut cache = RequestEvidenceCache::default();
        cache.restore_verified(disk.load_verified(cutoff)?);
        let mut rows = [original.clone()];
        cache.supplement_captured_scoped(&rows, &BTreeMap::new(), &disk, Some(&scope));
        cache.attribute_with_cache_scoped(
            &mut rows, &mut BTreeMap::new(), &BTreeMap::new(), &disk, Some(&scope),
        );
        let accepted = same_response != Some(true);
        assert_eq!(rows[0].provider_source.as_deref(), accepted.then_some("request-log-exact"), "{same_response:?}");
        assert_eq!(rows[0].provider, if accepted { "supplier-a" } else { "" });
        assert_eq!((rows[0].delta, rows[0].total), (original.delta, original.total));
        assert_eq!(cache.verified[&original.id].rejected, !accepted);
        disk.save(&cache.verified, &BTreeMap::new())?;
    }
    Ok(())
}

#[test]
fn uncovered_legacy_window_keeps_accepted_proof_but_never_confirms_new_counts() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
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
    disk.open(root.path(), cutoff)?;
    disk.capture_proxy(&[accepted.clone(), new_request])?;
    let mut classifier = RequestEvidenceCache::default();
    classifier.records.push(accepted.clone());
    assert_eq!(
        attribute(&mut classifier, &mut [original.clone()])["recoveredEvents"],
        1
    );
    disk.save(&classifier.verified, &BTreeMap::new())?;
    let db = rusqlite::Connection::open(provider_cache::database_path(root.path())?)?;
    db.execute(
        "UPDATE capture_retention SET floor=?1 WHERE kind='proxy_legacy_until'",
        [at + 300_000],
    )?;
    drop(db);
    drop(disk);

    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;
    let mut classifier = RequestEvidenceCache::default();
    classifier.restore_verified(disk.load_verified(cutoff)?);
    let apply = |classifier: &mut RequestEvidenceCache,
                 events: &mut [UsageEvent],
                 disk: &provider_cache::ProviderCache| {
        let scope = AttributionScope {
            targets: 0..events.len(),
            gateway_blocked: false,
            native_blocked: false,
            paired_only: false,
            resolve_terminal: None,
        };
        classifier.supplement_captured_scoped(events, &BTreeMap::new(), disk, Some(&scope));
        classifier.attribute_with_cache_scoped(
            events, &mut BTreeMap::new(), &BTreeMap::new(), disk, Some(&scope),
        );
    };
    let mut events = [original.clone(), unproven.clone()];
    apply(&mut classifier, &mut events, &disk);
    assert_eq!(events[0].provider, "supplier-a");
    assert_eq!(events[0].provider_source.as_deref(), Some("request-log-exact"));
    assert!(unknown_provider(&events[1].provider));
    assert!(!classifier.verified.contains_key(&unproven.id));
    assert_eq!(events[0].delta, original.delta);
    assert_eq!(events[1].delta, unproven.delta);

    // Coverage gaps preserve existing evidence, not evidence contradicted by later retained rows.
    let mut competitor = accepted;
    competitor.id = "competing".into();
    competitor.relay_id = "supplier-b".into();
    disk.capture_proxy(&[competitor])?;
    let mut events = [original.clone()];
    apply(&mut classifier, &mut events, &disk);
    assert!(unknown_provider(&events[0].provider));
    assert!(classifier.verified[&original.id].rejected);
    disk.save(&classifier.verified, &BTreeMap::new())?;
    drop(disk);
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;
    let mut reopened = RequestEvidenceCache::default();
    reopened.restore_verified(disk.load_verified(cutoff)?);
    let mut events = [original.clone()];
    apply(&mut reopened, &mut events, &disk);
    assert!(unknown_provider(&events[0].provider));
    assert!(reopened.verified[&original.id].rejected);
    Ok(())
}

#[test]
fn scoped_request_proofs_keep_aliases_and_global_identity_conflicts() -> anyhow::Result<()> {
    let at = Local::now().timestamp_millis() - 600_000;
    let cutoff = Local::now().date_naive() - Days::days(2);
    let root = tempfile::tempdir()?;
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;
    let mut original = event(at);
    original.last = Some(original.delta);
    original.native_response_id = Some(NativeResponseIdentity {
        id: "response-a".into(),
        full_counts: true,
        delayed_at: None,
    });
    let mut proof = request(at);
    proof.final_response_evidence = Some("final-response-v1".into());
    proof.final_response_id = Some("response-a".into());
    let alias = "00000000-0000-4000-8000-000000000020";
    let other = "00000000-0000-4000-8000-000000000030";
    let mut aliased = proof.clone();
    aliased.thread_id = alias.into();
    let mut saved = RequestEvidenceCache { records: vec![aliased.clone()], ..Default::default() };
    let mut aliased_event = original.clone();
    aliased_event.session = alias.into();
    attribute(&mut saved, &mut [aliased_event]);
    let accepted = saved.verified[&original.id].clone();
    let aliases = BTreeMap::from([(alias.into(), SESSION.into())]);
    let scope = AttributionScope {
        targets: 0..1, gateway_blocked: false, native_blocked: false,
        paired_only: false, resolve_terminal: None,
    };
    for case in ["unrelated", "same-id", "same-terminal"] {
        let mut competitor = accepted.clone();
        competitor.at = at - 3_600_000;
        competitor.key.session = other.into();
        competitor.request.thread_id = other.into();
        competitor.request.timestamp_ms = competitor.at - 10;
        competitor.request.started_at_ms = competitor.at - 100;
        competitor.request.relay_id = "supplier-b".into();
        if case != "same-id" {
            competitor.request.id = "other-request".into();
        }
        if case != "same-terminal" {
            competitor.request.final_response_id = Some("other-response".into());
        }
        for selected in [None, Some(&scope)] {
            let mut cache = RequestEvidenceCache::default();
            cache.verified.insert(original.id, accepted.clone());
            cache.verified.insert([9; 32], competitor.clone());
            let mut row = original.clone();
            cache.attribute_with_cache_scoped(
                std::slice::from_mut(&mut row), &mut BTreeMap::new(), &aliases, &disk, selected,
            );
            let expected = case == "unrelated";
            assert_eq!(row.provider, if expected { "supplier-a" } else { "" }, "{case}");
            assert_eq!(row.delta, original.delta);
            assert_eq!(cache.verified[&original.id].rejected, !expected, "{case}");
        }
    }
    Ok(())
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
    // The separate receipt is now retained in the source index, within its competition window.
    let resolve = |_: &UsageEvent| Ok(Some(ResolvedTerminal {
        id: "response-a".into(), delayed_at: None, exact_observation: Some([9; 32]),
    }));
    let scope = AttributionScope {
        targets: 0..1,
        gateway_blocked: false,
        native_blocked: false,
        paired_only: false,
        resolve_terminal: Some(&resolve),
    };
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
        index.supplement_captured_scoped(std::slice::from_ref(&row), &BTreeMap::new(), &disk, Some(&scope));
        index.attribute_with_cache_scoped(
            std::slice::from_mut(&mut row), &mut BTreeMap::new(), &BTreeMap::new(), &disk, Some(&scope),
        );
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
fn matching_terminal_ids_distinguish_equal_usage_in_legacy_windows() -> anyhow::Result<()> {
    let at = Local::now().timestamp_millis() - 600_000;
    let root = tempfile::tempdir()?;
    let cutoff = Local::now().date_naive() - Days::days(1);
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;
    let mut events = [event(at), event(at + 1_000)];
    events[1].id = [8; 32];
    events[1].original_id = events[1].id;
    let mut requests = Vec::new();
    for (i, event) in events.iter_mut().enumerate() {
        let response_id = format!("response-{i}-{}", "r".repeat(9_000));
        let timestamp = DateTime::parse_from_rfc3339(&event.timestamp)?.timestamp_millis();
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
    disk.capture_proxy(&requests)?;
    let db = rusqlite::Connection::open(provider_cache::database_path(root.path())?)?;
    db.execute(
        "UPDATE capture_retention SET floor=?1 WHERE kind='proxy_legacy_until'",
        [at + 300_000],
    )?;
    drop(db);
    let resolve = |event: &UsageEvent| Ok(event.native_response_id.as_ref().map(|native| {
        ResolvedTerminal { id: native.id.clone(), delayed_at: None, exact_observation: Some(event.id) }
    }));
    let scope = AttributionScope {
        targets: 0..events.len(),
        gateway_blocked: false,
        native_blocked: false,
        paired_only: false,
        resolve_terminal: Some(&resolve),
    };
    let original = events.clone();
    let mut classifier = RequestEvidenceCache::default();
    let apply = |classifier: &mut RequestEvidenceCache, events: &mut [UsageEvent], disk: &provider_cache::ProviderCache| {
        classifier.supplement_captured_scoped(events, &BTreeMap::new(), disk, Some(&scope));
        classifier.attribute_with_cache_scoped(events, &mut BTreeMap::new(), &BTreeMap::new(), disk, Some(&scope));
    };
    apply(&mut classifier, &mut events, &disk);
    for (i, event) in events.iter().enumerate() {
        assert_eq!(event.provider, format!("supplier-{i}"));
        assert_eq!(event.provider_source.as_deref(), Some("request-log-exact"));
        assert_eq!(event.delta, original[i].delta);
    }
    let mut competing = requests[0].clone();
    competing.id = "competing-request".into();
    competing.relay_id = "competing-supplier".into();
    disk.capture_proxy(&[competing])?;
    let mut events = original;
    apply(&mut classifier, &mut events, &disk);
    assert!(unknown_provider(&events[0].provider));
    assert!(classifier.verified[&events[0].id].rejected);
    assert_eq!(events[1].provider, "supplier-1");
    Ok(())
}

#[test]
fn rejected_delayed_counter_requires_its_own_live_receipt_to_recover() -> anyhow::Result<()> {
    let at = Local::now().timestamp_millis() - 600_000;
    let cutoff = Local::now().date_naive() - Days::days(1);
    let mut original = event(at);
    original.last = Some(original.delta);
    let mut request = request(at - 40_302);
    request.final_response_evidence = Some("final-response-v1".into());
    request.final_response_id = Some("response-a".into());
    let terminal_id = [9; 32];
    for case in ["valid", "consumed", "different-response", "withdrawn", "no-live-receipt", "conflict", "partial", "legacy-no-reason"] {
        let dir = tempfile::tempdir()?;
        let mut disk = provider_cache::ProviderCache::default();
        disk.open(dir.path(), cutoff)?;
        if case != "no-live-receipt" {
            disk.capture_proxy(std::slice::from_ref(&request))?;
        }
        if case == "withdrawn" {
            let mut changed = request.clone();
            changed.relay_id = "other-supplier".into();
            disk.capture_proxy(&[changed])?;
        }
        let mut cache = RequestEvidenceCache::default();
        cache.records.push(request.clone());
        attribute(&mut cache, &mut [original.clone()]);
        let mut saved = cache.verified[&original.id].clone();
        saved.rejected = true;
        saved.ambiguity_rejected = case != "legacy-no-reason";
        let mut terminal = saved.clone();
        terminal.rejected = false;
        terminal.ambiguity_rejected = false;
        terminal.at = at - 40_312;
        cache.verified.insert(original.id, saved);
        cache.verified.insert(terminal_id, terminal.clone());
        if case == "consumed" { cache.verified.insert([8; 32], terminal); }
        if case == "conflict" {
            let mut conflict = original.clone();
            conflict.context_conflicts.turn = true;
            attribute(&mut cache, &mut [conflict]);
        }
        disk.save(&cache.verified, &BTreeMap::new())?;
        if case == "legacy-no-reason" {
            let db = rusqlite::Connection::open(provider_cache::database_path(dir.path())?)?;
            let legacy: String = db.query_row(
                "SELECT data FROM verified_requests WHERE id=?1", [original.id.as_slice()], |row| row.get(0),
            )?;
            assert!(serde_json::from_str::<Value>(&legacy)?.get("ambiguity_rejected").is_none());
        }
        let mut cache = RequestEvidenceCache::default();
        cache.restore_verified(disk.load_verified(cutoff)?);
        let resolve = |_: &UsageEvent| Ok(Some(ResolvedTerminal {
            id: (if case == "different-response" { "other-response" } else { "response-a" }).into(),
            delayed_at: None, exact_observation: (case != "partial").then_some(terminal_id),
        }));
        let scope = AttributionScope { targets: 0..1, gateway_blocked: false, native_blocked: true,
            paired_only: true, resolve_terminal: Some(&resolve) };
        let mut rows = [original.clone()];
        cache.replay_window = Some((at - 600_000, at + 600_000));
        cache.supplement_captured_scoped(&rows, &BTreeMap::new(), &disk, Some(&scope));
        cache.attribute_with_cache_scoped(&mut rows, &mut BTreeMap::new(), &BTreeMap::new(), &disk, Some(&scope));
        let recovered = case == "valid";
        assert_eq!(rows[0].provider_source.as_deref(), recovered.then_some("request-log-exact"), "{case}");
        assert_eq!(rows[0].provider, if recovered { "supplier-a" } else { "" }, "{case}");
        assert_eq!(rows[0].delta, original.delta);
        assert_eq!(rows[0].total, original.total);
        disk.save(&cache.verified, &BTreeMap::new())?;
        assert_eq!(disk.load_verified(cutoff)?.into_iter().find(|(id, _)| id == &original.id).unwrap().1.rejected, !recovered, "{case}");
    }
    Ok(())
}

#[test]
#[rustfmt::skip]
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
    db.execute("UPDATE capture_retention SET floor=?1 WHERE kind='proxy_legacy_until'", [at])?;
    drop(db);
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;

    let mut classified = original.clone();
    classify(&disk, std::slice::from_mut(&mut classified));
    assert_eq!(classified.provider, "supplier-a");
    assert_eq!(classified.provider_source.as_deref(), Some(REQUEST_SUPPLIER_PROOF));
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
fn scoped_namespace_infers_only_known_suppliers_without_session_requests() -> anyhow::Result<()> {
    let at = Local::now().timestamp_millis() - 600_000;
    let mut cache = RequestEvidenceCache::default();
    let mut names = BTreeMap::from([
        ("supplier-a".to_owned(), "Supplier A".to_owned()),
        ("group".to_owned(), "Routing group".to_owned()),
        ("custom".to_owned(), "Custom".to_owned()),
    ]);
    let scope = AttributionScope {
        targets: 0..1,
        gateway_blocked: false,
        native_blocked: false,
        paired_only: false,
        resolve_terminal: None,
    };
    for (model, expected) in [
        ("supplier-a/model-a", "supplier-a"),
        ("supplier-a/vendor/model-a", "supplier-a"),
        ("missing/model-a", ""),
        ("group/model-a", ""),
        ("custom/model-a", ""),
        ("supplier-a/unknown", ""),
        ("supplier-a/", ""),
        ("model-a", ""),
    ] {
        let mut original = event(at);
        original.model = model.into();
        let mut events = [original.clone()];
        cache.infer_scoped(&mut events, &mut names, &BTreeMap::new(), &scope)?;
        assert_eq!(events[0].provider, expected, "{model}");
        assert_eq!(events[0].provider_source.as_deref(),
            (!expected.is_empty()).then_some("model-namespace"), "{model}");
        events[0].provider.clear();
        events[0].provider_source = None;
        assert!(events[0] == original, "{model}: changed raw usage");
    }
    let mut unrelated = request(at);
    unrelated.thread_id = "another-session".into();
    cache.records.push(unrelated);
    let mut events = [event(at)];
    events[0].model = "supplier-a/model-a".into();
    cache.infer_scoped(&mut events, &mut names, &BTreeMap::new(), &scope)?;
    assert_eq!(events[0].provider_source.as_deref(), Some("model-namespace"));
    for field in ["provider", "context", "uncertain", "incomplete", "pending"] {
        let mut original = event(at);
        original.model = "supplier-a/model-a".into();
        match field {
            "provider" => original.provider = "supplier-b".into(),
            "context" => original.context_conflicts.provider = true,
            "uncertain" => original.count_uncertain = true,
            "incomplete" => original.count_incomplete = true,
            "pending" => original.count_pending = true,
            _ => unreachable!(),
        }
        let mut events = [original.clone()];
        cache.infer_scoped(&mut events, &mut names, &BTreeMap::new(), &scope)?;
        assert!(events[0] == original, "{field}");
    }
    Ok(())
}

#[test]
fn scoped_namespace_does_not_override_request_context_or_conflicts() -> anyhow::Result<()> {
    let at = Local::now().timestamp_millis() - 600_000;
    let mut names = BTreeMap::from([("supplier-a".to_owned(), "Supplier A".to_owned())]);
    let mut original = event(at);
    original.model = "supplier-a/model-a".into();
    let mut cache = RequestEvidenceCache::default();
    let mut routed = request(at);
    routed.relay_id = "supplier-b".into();
    routed.final_response_id = Some("response-b".into());
    cache.records.push(routed.clone());
    let resolve = |event: &UsageEvent| {
        Ok(event.terminal_response.clone().map(|id| ResolvedTerminal { id, delayed_at: None, exact_observation: None }))
    };
    let scope = AttributionScope {
        targets: 0..1,
        gateway_blocked: false,
        native_blocked: false,
        paired_only: false,
        resolve_terminal: Some(&resolve),
    };
    let mut events = [original.clone()];
    cache.infer_scoped(&mut events, &mut names, &BTreeMap::new(), &scope)?;
    assert_eq!(events[0].provider, "supplier-b");
    assert_eq!(events[0].provider_source.as_deref(), Some("session-context-inferred"));
    events[0] = original.clone();
    events[0].terminal_response = Some("response-b".into());
    cache.infer_scoped(&mut events, &mut names, &BTreeMap::new(), &scope)?;
    assert_eq!(events[0].provider, "supplier-b");
    assert_eq!(events[0].provider_source.as_deref(), Some("request-log-recovered-supplier-only"));
    cache.captured_rejected.insert(routed.id.clone());
    events[0] = original.clone();
    cache.infer_scoped(&mut events, &mut names, &BTreeMap::new(), &scope)?;
    assert!(events[0] == original);
    cache.records[0] = RequestEvidence {
        id: routed.id.clone(),
        thread_id: SESSION.into(),
        timestamp_ms: at,
        ..RequestEvidence::default()
    };
    cache.infer_scoped(&mut events, &mut names, &BTreeMap::new(), &scope)?;
    assert!(events[0] == original, "rejected capture marker is not missing evidence");
    cache.records[0] = routed.clone();
    cache.captured_rejected.clear();
    routed.id = "competing".into();
    routed.relay_id = "supplier-c".into();
    cache.records.push(routed);
    events[0] = original.clone();
    cache.infer_scoped(&mut events, &mut names, &BTreeMap::new(), &scope)?;
    assert!(events[0] == original);
    cache.records.clear();
    cache.collision_families.insert(original.original_id);
    cache.infer_scoped(&mut events, &mut names, &BTreeMap::new(), &scope)?;
    assert!(events[0] == original);
    cache.collision_families.clear();
    cache.reject_conflicting_event(&original);
    cache.infer_scoped(&mut events, &mut names, &BTreeMap::new(), &scope)?;
    assert!(events[0] == original);
    Ok(())
}

#[test]
fn scoped_supplier_resolves_terminal_once_per_event() -> anyhow::Result<()> {
    let at = Local::now().timestamp_millis() - 600_000;
    let mut cache = RequestEvidenceCache::default();
    for n in 0..2048 {
        let mut proof = request(at - n * 1000);
        proof.id = format!("request-{n}");
        proof.final_response_id = Some(format!("response-{n}"));
        proof.relay_id = format!("supplier-{}", n % 2);
        cache.records.push(proof);
    }
    let lookups = std::cell::Cell::new(0);
    let resolve = |_: &UsageEvent| {
        lookups.set(lookups.get() + 1);
        Ok(Some(ResolvedTerminal { id: Box::from("response-2047"), delayed_at: None, exact_observation: None }))
    };
    let scope = AttributionScope {
        targets: 0..1,
        gateway_blocked: false,
        native_blocked: false,
        paired_only: true,
        resolve_terminal: Some(&resolve),
    };
    let original = event(at);
    let mut events = [original.clone()];
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &scope)?;
    assert_eq!(events[0].provider, "supplier-1");
    assert_eq!(events[0].provider_source.as_deref(), Some("request-log-recovered-supplier-only"));
    events[0].provider.clear();
    events[0].provider_source = None;
    assert!(events[0] == original);
    assert_eq!(lookups.get(), 1, "resolve the native receipt once, not once per request");
    events[0].inherited = true;
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &scope)?;
    assert_eq!(lookups.get(), 1, "inherited records cannot bind the parent's receipt");
    assert_eq!(events[0].provider_source.as_deref(), Some("session-context-inferred"));
    for request in &mut cache.records {
        request.final_response_id = None;
    }
    events[0] = original;
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &scope)?;
    assert_eq!(lookups.get(), 1, "requests without response identities need no receipt lookup");
    assert_eq!(events[0].provider_source.as_deref(), Some("session-context-inferred"));
    Ok(())
}

#[test]
fn scoped_supplier_identity_does_not_require_cache_accounting() -> anyhow::Result<()> {
    let at = Local::now().timestamp_millis() - 600_000;
    let mut proof = request(at);
    proof.final_response_id = Some("response-a".into());
    proof.final_response_evidence = Some("final-response-supplier-v1".into());
    proof.usage.as_mut().unwrap().cached_tokens = None;
    proof.usage.as_mut().unwrap().cached_tokens_known = Some(false);
    let mut cache = RequestEvidenceCache::default();
    cache.records.push(proof.clone());
    let mut events = [event(at)];
    let original_counts = events[0].delta;
    let resolve = |event: &UsageEvent| {
        Ok(event.terminal_response.clone().map(|id| ResolvedTerminal { id, delayed_at: None, exact_observation: None }))
    };
    let scope = AttributionScope {
        targets: 0..1,
        gateway_blocked: false,
        native_blocked: false,
        paired_only: true,
        resolve_terminal: Some(&resolve),
    };
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &scope)?;
    assert_eq!(events[0].provider, "supplier-a");
    assert_eq!(events[0].provider_source.as_deref(), Some("session-context-inferred"));
    events[0].provider.clear();
    events[0].terminal_response = Some("response-a".into());
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &scope)?;
    assert_eq!(events[0].provider_source.as_deref(), Some("request-log-recovered-supplier-only"));
    assert!(events[0].delta == original_counts);
    assert_eq!(cache.records[0].known_cached(), None);

    let mut other = proof;
    other.id = "request-b".into();
    other.relay_id = "supplier-b".into();
    other.final_response_id = Some("response-b".into());
    cache.records.push(other);
    events[0].provider.clear();
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &scope)?;
    assert_eq!(events[0].provider, "supplier-a");
    cache.records[1].final_response_id = Some("response-a".into());
    events[0].provider.clear();
    events[0].provider_source = None;
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &scope)?;
    assert!(unknown_provider(&events[0].provider));
    Ok(())
}

#[test]
fn scoped_context_uses_canonical_session_and_nearest_provider_switch() -> anyhow::Result<()> {
    let at = Local::now().timestamp_millis() - 600_000;
    let mut before = request(at - 300_000);
    before.thread_id = "session-alias".into();
    let mut after = request(at + 360_000);
    after.id = "request-b".into();
    after.relay_id = "supplier-b".into();
    let mut cache = RequestEvidenceCache::default();
    cache.records = vec![before, after];
    let aliases = BTreeMap::from([("session-alias".to_owned(), SESSION.to_owned())]);
    let scope = AttributionScope {
        targets: 0..1,
        gateway_blocked: false,
        native_blocked: false,
        paired_only: false,
        resolve_terminal: None,
    };
    let mut events = [event(at)];
    events[0].session = "session-alias".into();
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &aliases, &scope)?;
    assert_eq!(events[0].provider, "supplier-a");
    assert_eq!(events[0].provider_source.as_deref(), Some("session-context-inferred"));
    events[0] = event(at + 330_000);
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &aliases, &scope)?;
    assert_eq!(events[0].provider, "supplier-b");
    events[0] = event(at + 330_000);
    events[0].model = "unknown".into();
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &aliases, &scope)?;
    assert_eq!(events[0].provider, "supplier-b");
    assert_eq!(events[0].provider_source.as_deref(), Some("session-context-inferred"));
    cache.captured_rejected.insert("request-b".into());
    events[0].provider.clear();
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &aliases, &scope)?;
    assert!(unknown_provider(&events[0].provider));
    Ok(())
}

#[test]
fn scoped_context_survives_reopen_without_the_request_log() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let at = Local::now().timestamp_millis() - 600_000;
    let cutoff = Local::now().date_naive();
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;
    let mut before = request(at - 300_000);
    before.final_response_id = Some("response-a".into());
    let mut after = request(at + 360_000);
    after.id = "request-b".into();
    after.relay_id = "supplier-b".into();
    disk.capture_proxy(&[before, after])?;
    drop(disk);
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff)?;
    assert!(disk.captured_proxy(SESSION, at - 120_000, at + 120_000)?.rows.is_empty());
    let scope = AttributionScope {
        targets: 0..1,
        gateway_blocked: false,
        native_blocked: false,
        paired_only: false,
        resolve_terminal: None,
    };
    let mut events = [event(at)];
    let mut cache = RequestEvidenceCache::default();
    cache.supplement_captured_scoped(&events, &BTreeMap::new(), &disk, Some(&scope));
    assert!(cache.records.is_empty());
    assert_eq!(cache.context_records.len(), 2);
    assert!(cache.context_records.iter().any(|r| r.final_response_id.as_deref() == Some("response-a")));
    cache.attribute_with_cache_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk, Some(&scope));
    assert!(cache.captured_id_check_error.is_none());
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &scope)?;
    assert_eq!(events[0].provider, "supplier-a");
    assert_eq!(events[0].provider_source.as_deref(), Some("session-context-inferred"));
    Ok(())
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
    let mut terminal = original.clone();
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

    let resolve = |event: &UsageEvent| {
        Ok(event.terminal_response.clone().map(|id| ResolvedTerminal {
            id, delayed_at: None, exact_observation: None,
        }))
    };
    let mut scope = AttributionScope {
        targets: 0..1,
        gateway_blocked: false,
        native_blocked: false,
        paired_only: false,
        resolve_terminal: Some(&resolve),
    };
    terminal.terminal_response = Some("native-response".into());
    events[0] = terminal.clone();
    cache.attribute_with_cache_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk, Some(&scope));
    assert!(events[0] == terminal);
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &scope)?;
    assert_eq!(events[0].provider, "supplier-a");
    assert_eq!(events[0].provider_source.as_deref(), Some(SESSION_PROVIDER_INFERENCE));
    events[0].provider.clear();
    events[0].provider_source = None;
    assert!(events[0] == terminal);
    assert!(cache.verified.is_empty());

    // 真实的迟到终态依然按自身时间窗口复核，而不是仅按计数行时间。
    let delayed = |_: &UsageEvent| Ok(Some(ResolvedTerminal {
        id: "native-response".into(),
        delayed_at: Some(at - 300_000),
        exact_observation: None,
    }));
    scope.resolve_terminal = Some(&delayed);
    events[0] = original;
    cache.attribute_with_cache_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk, Some(&scope));
    assert_eq!(events[0].provider, "supplier-a");
    assert_eq!(events[0].provider_source.as_deref(), Some(REQUEST_SUPPLIER_PROOF));

    // 窗外近邻不能产生直接证明，但同一终态的矛盾仍会阻止新直接归属。
    let mut nearby = request(at);
    nearby.id = "nearby-request".into();
    nearby.relay_id = "supplier-c".into();
    nearby.final_response_id = Some("native-response".into());
    nearby.final_response_evidence = Some("final-response-supplier-v1".into());
    nearby.usage.as_mut().unwrap().cached_tokens = None;
    nearby.usage.as_mut().unwrap().cached_tokens_known = Some(false);
    disk.capture_proxy(&[nearby])?;
    scope.resolve_terminal = Some(&resolve);
    events[0] = terminal.clone();
    cache.supplement_captured_scoped(&events, &BTreeMap::new(), &disk, Some(&scope));
    cache.attribute_with_cache_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk, Some(&scope));
    assert!(events[0] == terminal);
    cache.infer_scoped(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &scope)?;
    assert!(events[0] == terminal);
    assert!(cache.verified.is_empty());
    Ok(())
}

#[test]
fn legacy_proxy_replay_recovers_long_competitors_and_keeps_rotated_windows_unproven() {
    let root = tempfile::tempdir().unwrap();
    let cutoff = Local::now().date_naive();
    let at = Local::now().timestamp_millis() - 600_000;
    let rotated_at = at - 1_000_000;
    let original = request(at);
    let mut unique = request(at + 300_000);
    unique.id = "unique".into();
    let mut rotated = request(rotated_at);
    rotated.id = "rotated".into();
    rotated.final_response_id = Some("terminal-a".into());
    rotated.final_response_evidence = Some("final-response-v1".into());
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    disk.capture_proxy(&[original.clone(), unique.clone(), rotated.clone()])
        .unwrap();
    let mut old = RequestEvidenceCache::default();
    old.records.push(rotated.clone());
    let mut earlier = event(rotated_at);
    earlier.id = [3; 32];
    attribute(&mut old, std::slice::from_mut(&mut earlier));
    assert_eq!(earlier.provider, "supplier-a");
    disk.save(&old.verified, &BTreeMap::new()).unwrap();
    drop(disk);
    let db =
        rusqlite::Connection::open(provider_cache::database_path(root.path()).unwrap()).unwrap();
    db.execute_batch("DELETE FROM capture_retention WHERE kind='proxy_legacy_until'; DROP TABLE proxy_replayed_windows;").unwrap();
    let receipt = |t| {
        json!([{
            "id":"live","sessionId":SESSION,"timestamp":t,
            "before":{"input":0,"output":0,"cached":0},"after":{"input":100,"output":10,"cached":20}
        }])
    };
    let check =
        |t| live_receipts::match_captured_receipts(root.path(), &[], &BTreeMap::new(), &receipt(t));
    assert_eq!(check(at)[0]["rejected"], true);
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    assert_eq!(check(rotated_at)[0]["rejected"], true);

    let mut competitor = original.clone();
    competitor.id = "long-line".into();
    competitor.relay_id = "supplier-b".into();
    let mut first = request(at - 130_000);
    first.thread_id = "other-session".into();
    first.id = "first".into();
    let mut last = request(at + 430_000);
    last.thread_id = "other-session".into();
    last.id = "last".into();
    let mut long = serde_json::to_value(&competitor).unwrap();
    long["displayOnly"] = json!("x".repeat(17_000));
    let mut rows = [
        json!(first),
        json!(original),
        long,
        json!(unique),
        json!(last),
    ];
    let path = root.path().join("request-log.jsonl");
    let mut classifier = RequestEvidenceCache::default();
    for stamped in [false, true] {
        for row in &mut rows {
            if stamped {
                row["appendedAtMs"] = row["timestampMs"].clone();
            }
        }
        let raw: String = rows.iter().map(|v| v.to_string() + "\n").collect();
        fs::write(&path, raw).unwrap();
        classifier.refresh(&path);
        assert_eq!(classifier.replay_window.is_some(), stamped);
        disk.capture_proxy_log(&classifier.records, classifier.replay_window, None)
            .unwrap();
        assert_eq!(check(at)[0]["rejected"], true);
        assert_eq!(check(at + 300_000)[0]["provider"] == "supplier-a", stamped);
    }
    fs::remove_file(&path).unwrap();
    classifier.refresh(&path);
    drop(disk);
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    assert_eq!(check(at)[0]["rejected"], true);
    assert_eq!(check(at + 300_000)[0]["provider"], "supplier-a");
    assert_eq!(check(rotated_at)[0]["rejected"], true);
    let uncovered = receipt(rotated_at)[0].clone();
    let mut covered = receipt(at + 300_000)[0].clone();
    covered["id"] = json!("independent-live");
    let mixed = live_receipts::match_captured_receipts(
        root.path(), &[], &BTreeMap::new(), &json!([uncovered, covered]),
    );
    let mixed = mixed.as_array().unwrap();
    assert!(mixed.iter().any(|r| r["id"] == "live" && r["rejected"] == true));
    assert!(mixed.iter().any(|r| r["id"] == "independent-live" && r["provider"] == "supplier-a"));

    classifier.restore_verified(disk.load_verified(cutoff).unwrap());
    earlier.provider.clear();
    earlier.provider_source = None;
    for response in [None, Some("terminal-a")] {
        let mut row = earlier.clone();
        row.terminal_response = response.map(Into::into);
        classifier.supplement_captured(std::slice::from_ref(&row), &BTreeMap::new(), &disk);
        classifier.attribute_with_cache(
            std::slice::from_mut(&mut row),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            &disk,
        );
        assert_eq!(row.provider, "supplier-a");
        assert_eq!(row.provider_source.as_deref(), Some("request-log-exact"));
        assert!(!classifier.verified[&row.id].rejected);
    }
    let mut competing = rotated;
    competing.id = "another-rotated".into();
    competing.final_response_id = Some("another-terminal".into());
    competing.relay_id = "supplier-b".into();
    disk.capture_proxy(&[competing]).unwrap();
    earlier.terminal_response = Some("terminal-a".into());
    classifier.supplement_captured(std::slice::from_ref(&earlier), &BTreeMap::new(), &disk);
    classifier.attribute_with_cache(
        std::slice::from_mut(&mut earlier),
        &mut BTreeMap::new(),
        &BTreeMap::new(),
        &disk,
    );
    assert!(unknown_provider(&earlier.provider));
    assert!(classifier.verified[&earlier.id].rejected);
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
    disk.capture_proxy(&[first.clone(), second.clone()]).unwrap();
    let mut changed_first = first.clone();
    changed_first.relay_id = "conflict".into();
    let mut changed_second = second.clone();
    changed_second.relay_id = "conflict".into();
    let initial = disk.rejected_proxy_ids([&changed_first]).unwrap();
    assert_eq!(initial, HashSet::from([first.id.clone()]));
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert_eq!(disk.rejected_proxy_ids([&first]).unwrap(), initial);
    let error = disk.rejected_proxy_ids([&first, &changed_second]).unwrap_err();
    assert_eq!(
        error.downcast_ref::<rusqlite::Error>().unwrap().sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy)
    );
    assert_eq!(disk.rejected_proxy_ids_read_only([&first, &second]).unwrap(), initial);
    writer.execute_batch("COMMIT").unwrap();
    let both = HashSet::from([first.id.clone(), second.id.clone()]);
    assert_eq!(disk.rejected_proxy_ids([&first, &changed_second]).unwrap(), both);
    drop(disk);
    let reopened = provider_cache::ProviderCache::read_snapshot(root.path(), cutoff).unwrap();
    assert_eq!(reopened.rejected_proxy_ids_read_only([&first, &second]).unwrap(), both);
}

#[test]
fn legacy_proxy_coverage_read_error_uses_existing_validation_diagnostic() {
    let root = tempfile::tempdir().unwrap();
    let cutoff = Local::now().date_naive();
    let at = Local::now().timestamp_millis();
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    disk.capture_proxy(&[request(at)]).unwrap();
    let db =
        rusqlite::Connection::open(provider_cache::database_path(root.path()).unwrap()).unwrap();
    db.execute_batch(
        "UPDATE capture_retention SET floor=1 WHERE kind='proxy_legacy_until';
         ALTER TABLE proxy_replayed_windows RENAME TO unavailable;",
    )
    .unwrap();
    let mut classifier = RequestEvidenceCache::default();
    let mut row = event(at);
    for unavailable in [true, false] {
        if !unavailable {
            db.execute_batch("ALTER TABLE unavailable RENAME TO proxy_replayed_windows;")
                .unwrap();
        }
        let (_, limited) =
            classifier.supplement_captured(std::slice::from_ref(&row), &BTreeMap::new(), &disk);
        assert_eq!(limited, unavailable);
        classifier.attribute_with_cache(
            std::slice::from_mut(&mut row),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            &disk,
        );
        assert_eq!(classifier.captured_id_check_error.is_some(), unavailable);
        if let Some(error) = &classifier.captured_id_check_error {
            assert!(error.contains("read proxy coverage") && error.contains("proxy_replayed_windows"));
        }
        assert_eq!(unknown_provider(&row.provider), unavailable);
    }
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
    let mut cache = RequestEvidenceCache::default();
    for (rows, tail, expected) in [
        ([&earlier, &later], "", Some((at + 1, at + 9_999))),
        ([&later, &earlier], "", None),
        ([&earlier, &later], "{\"id\":\"unfinished\"}", None),
    ] {
        fs::write(&path, format!("{}\n{}\n{tail}", rows[0], rows[1])).unwrap();
        cache.refresh(&path);
        assert_eq!(cache.records.len(), 2);
        assert_eq!(cache.replay_window, expected);
    }
}

#[test]
fn captured_gateway_includes_all_target_sessions_and_their_aliases() {
    let at = Local::now().timestamp_millis();
    let root = tempfile::tempdir().unwrap();
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), Local::now().date_naive()).unwrap();
    let mut events = Vec::new();
    let mut requests = Vec::new();
    for i in 0..257u32 {
        let mut event = event(at);
        event.id[..4].copy_from_slice(&i.to_le_bytes());
        event.original_id = event.id;
        event.session = format!("thread-{i}");
        let mut completed = request(at);
        completed.thread_id = event.session.clone();
        completed.id = format!("request-{i}");
        events.push(event);
        requests.push(completed);
    }
    requests[0].thread_id = "alias-16".into();
    let aliases = (0..17).map(|i| (format!("alias-{i}"), "thread-0".to_owned())).collect();
    disk.capture_proxy(&requests).unwrap();
    let original = events.clone();
    let mut classifier = RequestEvidenceCache::default();
    assert_eq!(classifier.supplement_captured(&events, &aliases, &disk), (257, false));
    classifier.attribute_with_cache(&mut events, &mut BTreeMap::new(), &aliases, &disk);
    assert!(events.iter().all(|event| event.provider == "supplier-a"));
    let mut competitor = request(at);
    competitor.thread_id = "alias-0".into();
    competitor.relay_id = "supplier-b".into();
    disk.capture_proxy(&[competitor]).unwrap();
    let mut events = original;
    assert_eq!(classifier.supplement_captured(&events, &aliases, &disk), (258, false));
    classifier.attribute_with_cache(&mut events, &mut BTreeMap::new(), &aliases, &disk);
    assert!(unknown_provider(&events[0].provider));
    assert!(events[1..].iter().all(|event| event.provider == "supplier-a"));
}

#[test]
fn request_log_reads_all_finished_rows_and_leaves_the_incomplete_tail_for_retry() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("request-log.jsonl");
    let mut log = format!("{{\"id\":\"first\",\"error\":\"{}\"}}\n", "x".repeat(4 * 1024 * 1024));
    for i in 0..8_192 {
        log.push_str(&format!("{{\"id\":\"{i}\"}}\n"));
    }
    log.push_str("{\"id\":\"malformed\",\"timestampMs\":false}\n{\"id\":\"tail\"}");
    fs::write(&path, &log).unwrap();
    let mut cache = RequestEvidenceCache::default();
    cache.refresh(&path);
    assert_eq!(cache.bytes_read, log.len() as u64);
    assert_eq!(cache.records.len(), 8_194);
    assert_eq!(cache.records.first().unwrap().id, "first");
    assert_eq!(cache.records.last().unwrap().id, "malformed");
    assert!(!cache.records.last().unwrap().valid_capture());
    log.push('\n');
    fs::write(&path, log).unwrap();
    cache.refresh(&path);
    assert_eq!(cache.records.len(), 8_195);
    assert_eq!(cache.records.last().unwrap().id, "tail");
}

#[test]
fn final_response_model_requires_compatible_native_context_and_a_complete_receipt() {
    let at = Local::now().timestamp_millis();
    let archived = tempfile::tempdir().unwrap();
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(archived.path(), Local::now().date_naive()).unwrap();
    for (index, (provider, model, marker, response_id, expected)) in [
        ("", "model-a", true, true, "served-model"),
        ("supplier-a", "model-a", true, true, "served-model"),
        ("", "model-a", true, false, "model-a"),
        ("", "model-a", false, true, "model-a"),
        ("", "another-native", true, true, "another-native"),
        ("supplier-b", "model-a", true, true, "model-a"),
    ]
    .into_iter()
    .enumerate()
    {
        let time = at - index as i64 * 300_000;
        let mut completed = request(time);
        completed.id = format!("terminal-request-{index}");
        completed.upstream_model = "served-model".into();
        completed.final_response_evidence = marker.then(|| "final-response-v1".into());
        completed.final_response_id = response_id.then(|| format!("response-{index}"));
        disk.capture_proxy(&[completed]).unwrap();
        let mut classifier = RequestEvidenceCache::default();
        let mut native = event(time);
        native.provider = provider.into();
        native.model = model.into();
        let counts = native.delta;
        let mut events = [native];
        classifier.supplement_captured(&events, &BTreeMap::new(), &disk);
        classifier.attribute_with_cache(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk);
        assert_eq!(events[0].model, expected, "case {index}");
        assert_eq!(events[0].delta, counts);
        if model == "another-native" || provider == "supplier-b" {
            assert_ne!(events[0].provider_source.as_deref(), Some("request-log-exact"));
        } else {
            assert_eq!(events[0].provider, "supplier-a");
            assert_eq!(events[0].provider_source.as_deref(), Some("request-log-exact"));
        }
    }
}

#[test]
fn successful_request_without_usage_still_blocks_a_competing_proof_after_rotation() {
    let root = tempfile::tempdir().unwrap();
    let at = Local::now().timestamp_millis();
    let cutoff = Local::now().date_naive();
    let exact = request(at);
    let mut competitor = request(at + 1);
    competitor.id = "request-without-counts".into();
    competitor.relay_id = "supplier-b".into();
    competitor.usage = None;
    competitor.final_response_id = Some("response-without-counts".into());
    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    assert!(
        disk.rejected_proxy_ids_read_only([&competitor])
            .unwrap()
            .is_empty()
    );
    disk.capture_proxy(&[exact.clone(), competitor.clone()])
        .unwrap();
    drop(disk);

    let mut disk = provider_cache::ProviderCache::default();
    disk.open(root.path(), cutoff).unwrap();
    assert!(
        disk.rejected_proxy_ids([&exact, &competitor])
            .unwrap()
            .is_empty()
    );
    let saved = disk.captured_proxy(SESSION, at - 1000, at + 1000).unwrap();
    assert!(saved.rows.contains(&competitor));
    let original = event(at);
    let mut events = [original.clone()];
    let mut cache = RequestEvidenceCache::default();
    cache.supplement_captured(&events, &BTreeMap::new(), &disk);
    cache.attribute_with_cache(&mut events, &mut BTreeMap::new(), &BTreeMap::new(), &disk);
    assert!(unknown_provider(&events[0].provider));
    assert!(cache.verified.is_empty());
    assert_eq!(events[0].delta, original.delta);

    competitor.relay_id = "conflicting-supplier".into();
    disk.capture_proxy(std::slice::from_ref(&competitor))
        .unwrap();
    assert!(
        disk.rejected_proxy_ids_read_only([&competitor])
            .unwrap()
            .contains(&competitor.id)
    );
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
            assert!(events[0].provider.is_empty());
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
