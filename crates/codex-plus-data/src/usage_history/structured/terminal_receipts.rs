use super::*;

pub(super) fn fields(raw: &str) -> serde_json::Result<[(&'static str, Option<&RawValue>); 5]> {
    #[derive(Deserialize)]
    struct Fields<'a> {
        #[serde(borrow)]
        thread_id: Option<&'a RawValue>,
        #[serde(borrow)]
        turn_id: Option<&'a RawValue>,
        #[serde(borrow)]
        response_id: Option<&'a RawValue>,
        #[serde(borrow)]
        usage: Option<&'a RawValue>,
        #[serde(borrow)]
        thread_token_usage: Option<&'a RawValue>,
    }
    let fields: Fields<'_> = serde_json::from_str(raw)?;
    Ok([
        ("thread_id", fields.thread_id),
        ("turn_id", fields.turn_id),
        ("response_id", fields.response_id),
        ("usage", fields.usage),
        ("thread_token_usage", fields.thread_token_usage),
    ])
}

pub(super) fn valid_response_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|c| c.is_ascii_graphic())
}

pub(super) fn parse(
    state: &FileState,
    payload: &Value,
    timestamp: String,
    date: NaiveDate,
) -> Option<UsageEvent> {
    if state.turn.is_empty()
        || payload["thread_id"] != state.session
        || payload["turn_id"] != state.turn
    {
        return None;
    }
    let response = payload["response_id"]
        .as_str()
        .filter(|id| valid_response_id(id))?;
    let usage = &payload["usage"];
    let raw_last = Tokens::parse(usage)?;
    let last_accounting = CacheAccounting::parse(usage, raw_last);
    let last = raw_last.normalize_cache_input(last_accounting, None, None);
    if last.total_tokens == 0
        || last.input_tokens.checked_add(last.output_tokens).is_none()
        || (usage.get("total_tokens").is_some()
            && usage["total_tokens"].as_u64() != Some(last.total_tokens))
    {
        return None;
    }
    // 跨续接的累计合计可能沿用旧口径；与原生计数一样以累计分项为准。
    let cumulative = &payload["thread_token_usage"];
    let raw_total = Tokens::parse(cumulative)?;
    let total = raw_total.normalize_cache_input(
        CacheAccounting::parse(cumulative, raw_total),
        state.previous_cache_accounting.zip(state.previous),
        last_accounting,
    );
    if !total.is_monotonic_after(last)
        || total.input_tokens.checked_add(total.output_tokens).is_none()
        || (total.cached_known && last.cached_known
            && total.cached_input_tokens < last.cached_input_tokens)
    {
        return None;
    }
    // The same final response has one identity across restarts and copied logs.
    let mut digest = Sha256::new();
    digest.update(b"usage-native-response-v1\0");
    digest.update(state.session.as_bytes());
    digest.update([0]);
    digest.update(response.as_bytes());
    let id = digest.finalize().into();
    Some(UsageEvent {
        native_response_id: None,
        terminal_response: Some(response.into()),
        id,
        original_id: id,
        session: state.session.clone(),
        turn: state.turn.clone(),
        model: state.model.clone(),
        timestamp,
        date,
        total,
        delta: last,
        has_file_baseline: false,
        last: Some(last),
        count_uncertain: false,
        count_incomplete: false,
        count_pending: false,
        rollout_position: None,
        provider: state.provider.clone(),
        provider_source: None,
        role: state.role.clone(),
        inherited: false,
        legacy_identity: None,
        context_conflicts: ContextConflicts {
            model: state.model_unavailable,
            ..ContextConflicts::default()
        },
    })
}

fn signature(event: &UsageEvent) -> Option<(&str, &str, u64, u64, u64, u64)> {
    let last = event.last?;
    Some((
        &event.session,
        &event.turn,
        event.total.input_tokens,
        event.total.output_tokens,
        last.input_tokens,
        last.output_tokens,
    ))
}

fn compatible(known: Tokens, received: Tokens) -> bool {
    known.input_tokens == received.input_tokens
        && known.output_tokens == received.output_tokens
        && (!known.cached_known || known.cached_input_tokens == received.cached_input_tokens)
        && known
            .reasoning_output_tokens
            .zip(received.reasoning_output_tokens)
            .is_none_or(|(a, b)| a == b)
}

fn close_in_time(a: &UsageEvent, b: &UsageEvent) -> bool {
    let (Ok(a), Ok(b)) = (
        DateTime::parse_from_rfc3339(&a.timestamp),
        DateTime::parse_from_rfc3339(&b.timestamp),
    ) else {
        return false;
    };
    a.timestamp_millis().abs_diff(b.timestamp_millis()) <= DELAYED_REQUEST_MATCH_WINDOW_MS as u64
}

pub(super) fn wholly_accounted_in_batch(raw: &[UsageEvent], projected: &[UsageEvent]) -> bool {
    if !raw.iter().any(|event| event.terminal_response.is_some()) {
        return true;
    }
    let mut counters = HashMap::new();
    for event in projected {
        if event.terminal_response.is_some() {
            return false;
        }
        if let Some(key) = signature(event) {
            counters
                .entry(key)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(event));
        }
    }
    let mut responses = HashSet::new();
    raw.iter()
        .filter(|event| event.terminal_response.is_some())
        .all(|receipt| {
            responses.insert(receipt.original_id)
                && signature(receipt)
                    .and_then(|key| counters.remove(&key).flatten())
                    .is_some_and(|event| {
                        event.date == receipt.date
                            && event.total == receipt.total
                            && event.last == receipt.last
                            && event.delta == receipt.delta
                            && !event.context_conflicts.any()
                            && !event.count_uncertain
                            && !event.count_incomplete
                            && !event.count_pending
                            && close_in_time(receipt, event)
                    })
        })
}

pub(super) fn project(index: &Index, snapshot: &mut Snapshot) -> HashMap<[u8; 32], Tokens> {
    reconcile(
        index
            .files
            .values()
            .filter(|state| !state.identity_conflict)
            .flat_map(|state| &state.events),
        &mut snapshot.events,
        &index.provider_names,
    )
}

pub(super) fn unique_claims<'a>(mut receipts: impl Iterator<Item = &'a UsageEvent>) -> bool {
    let mut signatures = HashSet::new();
    receipts.all(|event| signature(event).is_some_and(|key| signatures.insert(key)))
}

pub(super) fn reconcile<'a>(
    observations: impl Iterator<Item = &'a UsageEvent>,
    events: &mut Vec<UsageEvent>,
    provider_names: &BTreeMap<String, String>,
) -> HashMap<[u8; 32], Tokens> {
    let mut origins = HashMap::new();
    let mut receipts = BTreeMap::<_, (UsageEvent, bool)>::new();
    let mut claims = HashMap::new();
    for event in observations.filter(|event| event.terminal_response.is_some()) {
        // 矛盾回执的每个计数版本仍参与竞争，不能只保留最早版本的匹配关系。
        if let Some(key) = signature(event) {
            claims
                .entry(key)
                .and_modify(|claim| {
                    if *claim != Some(event.original_id) {
                        *claim = None;
                    }
                })
                .or_insert(Some(event.original_id));
        }
        receipts
            .entry(event.original_id)
            .and_modify(|(prior, conflict)| {
                *conflict |= prior.total != event.total
                    || prior.delta != event.delta
                    || prior.turn != event.turn
                    || prior.date != event.date;
                if event.timestamp < prior.timestamp {
                    *prior = event.clone();
                }
            })
            .or_insert_with(|| (event.clone(), false));
    }
    if receipts.is_empty() {
        return origins;
    }
    let mut matches = HashMap::new();
    let mut latest = HashMap::<&str, (&str, Tokens)>::new();
    for (i, event) in events.iter().enumerate() {
        // 原生重复累计产生的已确认零差量不是另一笔回执候选。
        if (event.delta.total_tokens > 0
            || event.count_uncertain
            || event.count_incomplete
            || event.count_pending
            || event.context_conflicts.any())
            && let Some(signature) = signature(event)
        {
            matches
                .entry(signature)
                .and_modify(|row| *row = None)
                .or_insert(Some(i));
        }
        latest
            .entry(&event.session)
            .and_modify(|(at, total)| {
                if event.timestamp.as_str() > *at {
                    (*at, *total) = (&event.timestamp, event.total);
                }
            })
            .or_insert((&event.timestamp, event.total));
    }
    let mut decisions = Vec::new();
    for (event, conflict) in receipts.values() {
        let key = signature(event);
        let paired = key.and_then(|key| matches.get(&key).copied().flatten());
        let conflict = *conflict
            || paired.is_some() && key.is_some_and(|key| claims[&key] != Some(event.original_id));
        let preceding = latest.get(event.session.as_str());
        let after_last_counter = preceding.is_none_or(|(at, total)| {
            event.timestamp.as_str() > *at
                && event.total.is_monotonic_after(*total)
                && event.total.input_tokens - event.delta.input_tokens >= total.input_tokens
                && event.total.output_tokens - event.delta.output_tokens >= total.output_tokens
        });
        decisions.push((event, conflict, paired, after_last_counter));
    }
    drop(matches);
    drop(latest);
    // A receipt is never a predecessor for a different turn's native cumulative count.
    decisions.sort_unstable_by(|(a, ..), (b, ..)| {
        (&a.session, &a.timestamp, a.id).cmp(&(&b.session, &b.timestamp, b.id))
    });
    let mut preceding_receipt = HashMap::<&str, Tokens>::new();
    for (receipt, conflict, paired, after_last_counter) in decisions {
        if let Some(i) = paired {
            let event = &mut events[i];
            if !conflict {
                let native = event.delta;
                if apply_receipt_counts(event, receipt) {
                    origins.insert(event.id, native);
                }
            }
            continue;
        }
        if !after_last_counter {
            continue;
        }
        let isolated = preceding_receipt
            .get(receipt.session.as_str())
            .is_none_or(|before| {
                receipt.total.input_tokens - receipt.delta.input_tokens >= before.input_tokens
                    && receipt.total.output_tokens - receipt.delta.output_tokens
                        >= before.output_tokens
            });
        let mut event = receipt.clone();
        event.count_uncertain = conflict || !isolated;
        if !event.count_uncertain {
            preceding_receipt.insert(receipt.session.as_str(), receipt.total);
        }
        event.provider = usage_provider(&event.model, &event.provider, provider_names).to_owned();
        events.push(event);
    }
    origins
}

pub(super) fn apply_receipt_counts(event: &mut UsageEvent, receipt: &UsageEvent) -> bool {
    // 身份回执可以缺缓存；这种回执不能把未知缓存补成零。
    if !receipt.delta.cached_known {
        return false;
    }
    // 已归一的末次用量、累计输入输出和终态都一致时，
    // 差量恰好漏计的缓存输入可由该次回执补全；累计水位仍用原始计数。
    let omitted_cache = !event.delta.cached_known
        && receipt.delta.cached_input_tokens > 0
        && event
            .delta
            .input_tokens
            .checked_add(receipt.delta.cached_input_tokens)
            == Some(receipt.delta.input_tokens)
        && event
            .delta
            .total_tokens
            .checked_add(receipt.delta.cached_input_tokens)
            == Some(receipt.delta.total_tokens)
        && event.delta.output_tokens == receipt.delta.output_tokens
        && event.delta.reasoning_output_tokens
            .zip(receipt.delta.reasoning_output_tokens)
            .is_none_or(|(a, b)| a == b);
    if signature(event) != signature(receipt)
        || event.count_uncertain
        || event.count_incomplete
        || !close_in_time(receipt, event)
        || event.context_conflicts.turn
        || !compatible(event.total, receipt.total)
        || !event
            .last
            .is_some_and(|last| compatible(last, receipt.delta))
        || (!compatible(event.delta, receipt.delta) && !omitted_cache)
    {
        return false;
    }
    let native = event.delta;
    if omitted_cache {
        event.delta.input_tokens = receipt.delta.input_tokens;
        event.delta.total_tokens = receipt.delta.total_tokens;
    }
    event.delta.cached_input_tokens = receipt.delta.cached_input_tokens;
    event.delta.cached_known = true;
    event.delta.reasoning_output_tokens = event
        .delta
        .reasoning_output_tokens
        .or(receipt.delta.reasoning_output_tokens);
    event.delta != native
}
