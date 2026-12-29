//! 记住哪些轮次刚刚「只输出了思考就 finish_reason=length」（#4024）。
//!
//! 同一轮第一次遇到时让客户端重发一次，客户端重发后仍是这样就终止，避免反复计费（#3301）。

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

const TTL: Duration = Duration::from_secs(10 * 60);
const CAPACITY: usize = 256;

type TurnKey = [u8; 32];

fn seen() -> &'static Mutex<VecDeque<(TurnKey, Instant)>> {
    static SEEN: OnceLock<Mutex<VecDeque<(TurnKey, Instant)>>> = OnceLock::new();
    SEEN.get_or_init(Default::default)
}

/// 会话标识 + 模型 + 历史长度与最后一项。Codex 重发时会把已输出的思考带进历史，所以思考项不算。
/// 没有会话标识时分不清是不是重发，返回 `None`。
pub(super) fn key(request: &Value) -> Option<TurnKey> {
    let conversation = request["prompt_cache_key"]
        .as_str()
        .map(str::trim)
        .filter(|key| !key.is_empty())?;
    let mut count = 0_u64;
    let mut last = None;
    for item in request["input"].as_array().into_iter().flatten() {
        if item["type"] != "reasoning" {
            count += 1;
            last = Some(item);
        }
    }
    let last = last.unwrap_or(&request["input"]).to_string();
    let mut hash = Sha256::new();
    for field in [
        conversation.as_bytes(),
        request["model"].as_str().unwrap_or_default().as_bytes(),
        &count.to_be_bytes(),
        last.as_bytes(),
    ] {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field);
    }
    Some(hash.finalize().into())
}

/// 这一轮是不是第一次出现。第二次返回 `false` 并忘掉它，用户之后手动重试又有一次机会。
pub(super) fn first_time(key: TurnKey) -> bool {
    let mut seen = seen().lock().unwrap_or_else(|error| error.into_inner());
    seen.retain(|(_, at)| at.elapsed() < TTL);
    if let Some(index) = seen.iter().position(|(entry, _)| *entry == key) {
        seen.remove(index);
        return false;
    }
    if seen.len() == CAPACITY {
        seen.pop_front();
    }
    seen.push_back((key, Instant::now()));
    true
}

#[cfg(test)]
mod tests {
    use super::super::ChatSseToResponsesConverter;
    use serde_json::{Value, json};

    fn run(request: &Value) -> String {
        let mut converter = ChatSseToResponsesConverter::with_request(request);
        let mut output = converter.push_bytes(
            b"data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hm\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
        );
        output.extend(converter.finish());
        assert!(converter.has_failed());
        assert!(converter.failure_reason().contains("finish_reason=length"));
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn reasoning_only_length_is_retried_once_per_turn() {
        let user = json!({"type":"message","role":"user","content":"go"});
        let request = json!({"model":"m","prompt_cache_key":"truncated-turn-test","input":[user]});
        assert!(run(&request).contains("\"code\":\"stream_incomplete\""));
        // Codex 重发时历史里多了一条已输出的思考，仍是同一轮。
        let mut replay = request.clone();
        replay["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"reasoning","summary":[]}));
        assert!(run(&replay).contains("\"code\":\"invalid_prompt\""));
        // 下一轮、别的会话各有自己的一次机会；认不出会话的请求照旧直接终止。
        let mut next = request.clone();
        next["input"].as_array_mut().unwrap().push(json!({
            "type":"function_call_output","call_id":"c","output":"ok"
        }));
        assert!(run(&next).contains("stream_incomplete"));
        let mut other = request.clone();
        other["prompt_cache_key"] = json!("truncated-turn-test-2");
        assert!(run(&other).contains("stream_incomplete"));
        let mut unknown = request;
        unknown.as_object_mut().unwrap().remove("prompt_cache_key");
        assert!(run(&unknown).contains("invalid_prompt"));
    }
}
