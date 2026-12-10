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
    if state.session.is_empty()
        || state.turn.is_empty()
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
    let cumulative = &payload["thread_token_usage"];
    let raw_total = Tokens::parse(cumulative)?;
    let total = raw_total.normalize_cache_input(
        CacheAccounting::parse(cumulative, raw_total),
        state.previous_cache_accounting.zip(state.previous),
        last_accounting,
    );
    if !total.is_monotonic_after(last)
        || total
            .input_tokens
            .checked_add(total.output_tokens)
            .is_none()
        || (total.cached_known
            && last.cached_known
            && total.cached_input_tokens < last.cached_input_tokens)
    {
        return None;
    }
    // 同一原生终态在续接和复制后的日志中具有相同身份。
    let mut digest = Sha256::new();
    digest.update(b"usage-native-response-v1\0");
    digest.update(state.session.as_bytes());
    digest.update([0]);
    digest.update(response.as_bytes());
    let id = digest.finalize().into();
    Some(UsageEvent {
        source_end: state.offset,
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

pub(super) fn reconcile<'a>(
    observations: impl Iterator<Item = &'a UsageEvent>,
    events: &mut [UsageEvent],
) {
    let mut receipts = HashMap::<_, &UsageEvent>::new();
    let mut conflicts = HashSet::new();
    let mut claims = HashMap::new();
    for receipt in observations.filter(|event| event.terminal_response.is_some()) {
        receipts
            .entry(receipt.original_id)
            .and_modify(|prior| {
                if prior.total != receipt.total
                    || prior.delta != receipt.delta
                    || prior.turn != receipt.turn
                    || prior.date != receipt.date
                {
                    conflicts.insert(receipt.original_id);
                }
                if receipt.timestamp < prior.timestamp {
                    *prior = receipt;
                }
            })
            .or_insert(receipt);
        if let Some(key) = signature(receipt) {
            claims
                .entry(key)
                .and_modify(|claim| {
                    if *claim != Some(receipt.original_id) {
                        *claim = None;
                    }
                })
                .or_insert(Some(receipt.original_id));
        }
    }
    if receipts.is_empty() {
        return;
    }
    let mut matches = HashMap::new();
    for (i, event) in events.iter().enumerate() {
        if (event.delta.total_tokens > 0
            || event.count_uncertain
            || event.count_incomplete
            || event.count_pending
            || event.context_conflicts.any())
            && let Some(key) = signature(event)
        {
            matches
                .entry(key)
                .and_modify(|row| *row = None)
                .or_insert(Some(i));
        }
    }
    // 原始观察仅补正唯一配对的累计记录，不另生成消费事件或累计基线。
    // 独立入账需要完整会话投影，不能在局部日期窗口里推断。
    let pairs: Vec<_> = claims
        .into_iter()
        .filter_map(|(key, claim)| {
            let id = claim.filter(|id| !conflicts.contains(id))?;
            let i = matches.get(&key).copied().flatten()?;
            Some((i, receipts[&id]))
        })
        .collect();
    for (i, receipt) in pairs {
        apply_receipt_counts(&mut events[i], receipt);
    }
}

pub(super) fn apply_receipt_counts(event: &mut UsageEvent, receipt: &UsageEvent) -> bool {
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
        && event
            .delta
            .reasoning_output_tokens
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
