use serde_json::Value;

pub(super) fn web_search_diagnostic_events() -> Vec<Value> {
    crate::diagnostic_log::recent_diagnostic_records()
        .into_iter()
        .filter(|record| {
            record["event"]
                .as_str()
                .is_some_and(|event| event.starts_with("web_search."))
        })
        .collect()
}

fn web_search_retry_diagnostic(events: &[Value], search_round: u64) -> (Value, Value) {
    let decision = events
        .iter()
        .rev()
        .find(|record| {
            record["event"] == "web_search.followup_retry_decision"
                && record["detail"]["searchRound"] == search_round
                && record["detail"]["errorClass"] == "transient"
                && record["detail"]["statusCode"] == 503
        })
        .unwrap_or_else(|| panic!("missing transient retry decision: {events:?}"));
    assert_eq!(decision["detail"]["retry"], true);
    assert_eq!(decision["detail"]["delaySeconds"], 0);
    let result = events
        .iter()
        .rev()
        .find(|record| {
            record["event"] == "web_search.followup_retry_result"
                && record["detail"]["searchRound"] == search_round
        })
        .unwrap_or_else(|| panic!("missing transient retry result: {events:?}"));
    (decision.clone(), result.clone())
}

pub(super) fn assert_transient_followup_diagnostic(
    events: &[Value],
    diagnostic_baseline: usize,
    search_round: u64,
    retry_succeeded: bool,
    retry_status_code: Option<u16>,
) {
    let events = &events[diagnostic_baseline..];
    let (_, result) = web_search_retry_diagnostic(events, search_round);
    assert_eq!(result["detail"]["succeeded"], retry_succeeded);
    assert_eq!(
        result["detail"]["statusCode"].as_u64(),
        retry_status_code.map(u64::from)
    );
}

pub(super) fn sse_chat_answer(id: &str, text: &str) -> String {
    format!(
        "data: {{\"id\":\"{id}\",\"model\":\"fixture-model\",\"choices\":[{{\"delta\":{{\"content\":{}}}}}]}}\n\n\
         data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
         data: [DONE]\n\n",
        serde_json::to_string(text).unwrap(),
    )
}

pub(super) fn sse_chat_search_call(id: &str, call_id: &str, query: &str) -> String {
    let chunk = serde_json::json!({
        "id": id,
        "model": "fixture-model",
        "choices": [{
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "function": {
                        "name": "web_search",
                        "arguments": serde_json::json!({ "query": query }).to_string()
                    }
                }]
            }
        }]
    });
    format!(
        "data: {chunk}\n\n\
         data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}]}}\n\n\
         data: [DONE]\n\n"
    )
}
