use serde_json::Value;

pub(super) fn completed_response_from_sse(sse: &str) -> Value {
    for block in sse.split("\n\n") {
        if !block.contains("event: response.completed") {
            continue;
        }
        let data = block
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("completed event should carry data");
        return serde_json::from_str(data).expect("completed event should be JSON");
    }
    panic!("SSE should contain one response.completed event");
}

pub(super) fn assert_summary_fallback_marker(response: &str) {
    let completed = completed_response_from_sse(response);
    let marker = completed["response"]["metadata"]["codex_plus_web_search"]
        .get("answer_source")
        .and_then(Value::as_str);
    assert_eq!(
        marker,
        Some("summary_fallback"),
        "completed response is missing the summary fallback marker: {completed}"
    );
}

pub(super) fn assert_no_summary_fallback_marker(response: &str) {
    let completed = completed_response_from_sse(response);
    assert!(
        completed["response"]["metadata"]
            .get("codex_plus_web_search")
            .is_none(),
        "normal answer must not carry the summary fallback marker: {completed}"
    );
}
