//! 聚合中转在 200 流里偶发拒收 Codex 的工具声明时，在同一家供应商内自己恢复（#3565）。
//!
//! 有的中转同一个模型名后面挂着多条上游，其中一部分不认 `image_gen` 命名空间工具，
//! 会在 HTTP 200 的流里回 `response.failed`。这种失败取决于这次被分到哪条上游，
//! 没法按供应商一刀切关掉，所以：
//!
//! 1. 第一次被拒：把实际发出的请求体原样再发一次，换一条上游大概率就过了；
//! 2. 第二次还被拒：在不违反工具约束时去掉 `image_gen` 命名空间再发一次；
//! 3. 都不行：按原来的逻辑把失败交还给客户端。
//!
//! 同类的 `tools.defer_loading` 拒收只原样重发一次。只在还没向客户端写出任何内容时重试。

use serde_json::Value;

const IMAGE_NAMESPACE: &str = "image_gen";
const IMAGE_TOOL: &str = "image_gen.imagegen";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolRetryAction {
    /// 原样重发：拒收的是 `image_gen` 命名空间工具。
    ReplayImageGen,
    /// 原样重发：拒收的是延迟加载工具。
    ReplayDeferredTools,
    /// 去掉 `image_gen` 命名空间后重发。
    StripImageGen,
}

impl ToolRetryAction {
    /// 请求日志「重试」栏里的原因。
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::ReplayImageGen => "responses_image_gen_retry",
            Self::ReplayDeferredTools => "responses_defer_loading_retry",
            Self::StripImageGen => "responses_image_gen_stripped",
        }
    }

    /// 只认 `invalid_request_error` 加上精确的报错片段，不误伤其它 400。
    fn from_failure(code: Option<&str>, message: Option<&str>) -> Option<Self> {
        if code != Some("invalid_request_error") {
            return None;
        }
        let message = message?;
        if message.contains("Invalid Value: 'tools'.")
            && message.contains(&format!(
                "Custom tool '{IMAGE_TOOL}' is configured as a function with the configured schema"
            ))
        {
            Some(Self::ReplayImageGen)
        } else if message.contains("Invalid Value: 'tools.defer_loading'.")
            && message.contains("Deferred tools require tools.tool_search")
        {
            Some(Self::ReplayDeferredTools)
        } else {
            None
        }
    }
}

#[derive(Debug, Default)]
enum RetryState {
    #[default]
    Fresh,
    /// 下一次尝试要发的请求体（上一次实际发出的版本，或去掉生图工具后的版本）。
    Scheduled(ToolRetryAction, Value),
    /// 正在原样重发一次 `image_gen` 被拒的请求；再被拒就去掉生图工具。
    ReplayingImageGen,
    Exhausted,
}

/// 按候选成员记的重试状态：换到别的成员就从头算。
#[derive(Debug, Default)]
pub(super) struct ResponsesToolRetry {
    candidate: usize,
    state: RetryState,
}

impl ResponsesToolRetry {
    /// 每次尝试开始时调用：排好了重发就返回要原样发出的请求体（不再过中间件和兼容改写）。
    pub(super) fn begin_attempt(&mut self, candidate: usize) -> Option<Value> {
        if self.candidate != candidate {
            self.candidate = candidate;
            self.state = RetryState::Fresh;
        }
        match std::mem::replace(&mut self.state, RetryState::Exhausted) {
            RetryState::Fresh => {
                self.state = RetryState::Fresh;
                None
            }
            RetryState::Scheduled(action, body) => {
                if action == ToolRetryAction::ReplayImageGen {
                    self.state = RetryState::ReplayingImageGen;
                }
                Some(body)
            }
            RetryState::ReplayingImageGen | RetryState::Exhausted => None,
        }
    }

    /// 这个成员还能不能为工具拒收再发一次。
    pub(super) fn can_retry(&self) -> bool {
        matches!(self.state, RetryState::Fresh | RetryState::ReplayingImageGen)
    }

    /// 流内失败命中工具拒收时排一次重发，`body` 是刚刚实际发出的请求体（被取走）。
    /// 不命中或已经重试过时返回 `None`，`body` 不动。
    pub(super) fn prepare(
        &mut self,
        body: &mut Value,
        code: Option<&str>,
        message: Option<&str>,
    ) -> Option<ToolRetryAction> {
        let rejection = ToolRetryAction::from_failure(code, message)?;
        let action = match self.state {
            RetryState::Fresh => rejection,
            RetryState::ReplayingImageGen
                if rejection == ToolRetryAction::ReplayImageGen && strip_image_namespace(body) =>
            {
                ToolRetryAction::StripImageGen
            }
            _ => return None,
        };
        self.state = RetryState::Scheduled(action, std::mem::take(body));
        Some(action)
    }
}

fn is_image_namespace(tool: &Value) -> bool {
    tool.get("type").and_then(Value::as_str) == Some("namespace")
        && tool.get("name").and_then(Value::as_str) == Some(IMAGE_NAMESPACE)
}

/// `tool_choice`（或 `allowed_tools` 里的一项）是否指向生图工具。
fn selects_image_namespace(choice: &Value) -> bool {
    if is_image_namespace(choice) {
        return true;
    }
    match choice.get("type").and_then(Value::as_str) {
        Some("function" | "custom") => match super::chat_function_namespace(choice) {
            "" => super::chat_function_name(choice) == Some(IMAGE_TOOL),
            namespace => namespace == IMAGE_NAMESPACE,
        },
        _ => false,
    }
}

/// 去掉 `tools` 里的 `image_gen` 命名空间，并同步清理指向它的 `tool_choice`；
/// 强制条件无法满足时保留原请求，让上层将拒绝原因交还客户端。
fn strip_image_namespace(body: &mut Value) -> bool {
    let Some(object) = body.as_object_mut() else {
        return false;
    };
    if !super::response_tool_declarations(object).any(is_image_namespace) {
        return false;
    }
    let has_tools = super::response_tool_declarations(object).any(|tool| !is_image_namespace(tool));
    if let Some(choice) = object.get_mut("tool_choice")
        && super::filter_tool_choice(choice, has_tools, selects_image_namespace).is_err()
    {
        return false;
    }
    let disabled = object
        .get("tool_choice")
        .is_some_and(|choice| choice == "none");
    if let Some(Value::Array(items)) = object.get_mut("input") {
        items.retain_mut(|item| {
            if item["type"] != "additional_tools" {
                return true;
            }
            if disabled {
                return false;
            }
            if let Some(tools) = item["tools"].as_array_mut() {
                tools.retain(|tool| !is_image_namespace(tool));
                return !tools.is_empty();
            }
            true
        });
    }
    if !has_tools || disabled {
        object.remove("tools");
        if object
            .get("tool_choice")
            .is_some_and(|choice| choice == "auto")
        {
            object.remove("tool_choice");
        }
    } else if let Some(Value::Array(tools)) = object.get_mut("tools") {
        tools.retain(|tool| !is_image_namespace(tool));
        if tools.is_empty() {
            object.remove("tools");
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const IMAGE_REJECTED: &str = "Invalid Value: 'tools'. Custom tool 'image_gen.imagegen' is configured as a function with the configured schema.";
    const DEFER_REJECTED: &str =
        "Invalid Value: 'tools.defer_loading'. Deferred tools require tools.tool_search";

    fn body() -> Value {
        json!({
            "model": "m",
            "tools": [
                {"type": "function", "name": "shell"},
                {"type": "namespace", "name": "image_gen", "tools": [{"type": "function", "name": "imagegen"}]}
            ],
            "tool_choice": {"type": "allowed_tools", "mode": "auto", "tools": [
                {"type": "function", "name": "shell"},
                {"type": "function", "namespace": "image_gen", "name": "imagegen"}
            ]}
        })
    }

    fn reject(retry: &mut ResponsesToolRetry, sent: &mut Value, message: &str) -> Option<ToolRetryAction> {
        retry.prepare(sent, Some("invalid_request_error"), Some(message))
    }

    #[test]
    fn image_gen_rejection_replays_once_then_strips_the_namespace() {
        let mut retry = ResponsesToolRetry::default();
        assert!(retry.begin_attempt(0).is_none());
        let mut sent = body();
        assert_eq!(reject(&mut retry, &mut sent, IMAGE_REJECTED), Some(ToolRetryAction::ReplayImageGen));
        // 第一次：原样重发。
        let mut replay = retry.begin_attempt(0).expect("replay body");
        assert_eq!(replay, body());
        assert!(retry.can_retry());
        // 第二次还被拒：去掉生图命名空间，tool_choice 里指向它的项也去掉。
        assert_eq!(reject(&mut retry, &mut replay, IMAGE_REJECTED), Some(ToolRetryAction::StripImageGen));
        let stripped = retry.begin_attempt(0).expect("stripped body");
        assert_eq!(stripped["tools"].as_array().unwrap().len(), 1);
        assert_eq!(stripped["tool_choice"]["tools"].as_array().unwrap().len(), 1);
        // 都不行：不再重试。
        assert!(!retry.can_retry());
        let mut again = stripped.clone();
        assert_eq!(reject(&mut retry, &mut again, IMAGE_REJECTED), None);
        assert!(retry.begin_attempt(0).is_none());
    }

    #[test]
    fn deferred_tools_rejection_replays_only_once() {
        let mut retry = ResponsesToolRetry::default();
        retry.begin_attempt(0);
        let mut sent = body();
        assert_eq!(reject(&mut retry, &mut sent, DEFER_REJECTED), Some(ToolRetryAction::ReplayDeferredTools));
        let mut replay = retry.begin_attempt(0).unwrap();
        assert!(!retry.can_retry());
        assert_eq!(reject(&mut retry, &mut replay, DEFER_REJECTED), None);
    }

    #[test]
    fn a_different_error_on_replay_does_not_strip_tools() {
        let mut retry = ResponsesToolRetry::default();
        retry.begin_attempt(0);
        let mut sent = body();
        reject(&mut retry, &mut sent, IMAGE_REJECTED);
        let mut replay = retry.begin_attempt(0).unwrap();
        assert_eq!(reject(&mut retry, &mut replay, DEFER_REJECTED), None);
        assert_eq!(replay, body(), "没命中时请求体不动");
    }

    #[test]
    fn unrelated_failures_pass_through() {
        let mut retry = ResponsesToolRetry::default();
        retry.begin_attempt(0);
        let mut sent = body();
        assert_eq!(retry.prepare(&mut sent, Some("server_error"), Some(IMAGE_REJECTED)), None);
        assert_eq!(retry.prepare(&mut sent, Some("invalid_request_error"), Some("bad input")), None);
        assert_eq!(retry.prepare(&mut sent, None, None), None);
        assert_eq!(sent, body());
    }

    #[test]
    fn switching_candidates_starts_over() {
        let mut retry = ResponsesToolRetry::default();
        retry.begin_attempt(0);
        let mut sent = body();
        reject(&mut retry, &mut sent, DEFER_REJECTED);
        retry.begin_attempt(0);
        assert!(!retry.can_retry());
        assert!(retry.begin_attempt(1).is_none());
        assert!(retry.can_retry());
    }

    #[test]
    fn stripping_the_only_tool_drops_tool_choice() {
        let mut only = json!({
            "tools": [{"type": "namespace", "name": "image_gen", "tools": []}],
            "tool_choice": "auto"
        });
        assert!(strip_image_namespace(&mut only));
        assert!(only.get("tools").is_none());
        assert!(only.get("tool_choice").is_none());

        let mut pinned = json!({
            "tools": [{"type": "function", "name": "shell"}, {"type": "namespace", "name": "image_gen"}],
            "tool_choice": {"type": "function", "name": "image_gen.imagegen"}
        });
        let original = pinned.clone();
        assert!(!strip_image_namespace(&mut pinned));
        assert_eq!(pinned, original);

        let mut none = json!({"tools": [{"type": "function", "name": "shell"}]});
        assert!(!strip_image_namespace(&mut none));
    }

    #[test]
    fn additional_tool_declarations_do_not_reopen_a_disabled_allow_list() {
        let mut request = body();
        request["input"] = json!([
            {"type":"message","role":"user","content":"hi"},
            {"type":"additional_tools","tools":request["tools"]}
        ]);
        request.as_object_mut().unwrap().remove("tools");
        request["tool_choice"]["tools"]
            .as_array_mut()
            .unwrap()
            .remove(0);
        let mut required = request.clone();
        required["tool_choice"]["mode"] = json!("required");
        let original = required.clone();
        assert!(!strip_image_namespace(&mut required));
        assert_eq!(required, original);
        assert!(strip_image_namespace(&mut request));
        assert_eq!(request["tool_choice"], "none");
        assert_eq!(request["input"].as_array().unwrap().len(), 1);
        assert_eq!(request["input"][0]["type"], "message");
    }

    #[test]
    fn stripping_never_expands_the_allowed_set() {
        let image = json!({"type":"function","namespace":"image_gen","name":"imagegen"});
        for choice in [
            image.clone(),
            json!({"type":"allowed_tools","mode":"required","tools":[image]}),
            json!({"type":"allowed_tools","allowed_tools":{"mode":"required","tools":[image]}}),
            json!({"type":"allowed_tools","mode":"auto","tools":[image]}),
        ] {
            let mut request = body();
            request["tool_choice"] = choice.clone();
            let mut retry = ResponsesToolRetry::default();
            retry.begin_attempt(0);
            reject(&mut retry, &mut request, IMAGE_REJECTED);
            let mut replay = retry.begin_attempt(0).unwrap();
            let action = reject(&mut retry, &mut replay, IMAGE_REJECTED);
            if choice["mode"] == "auto" {
                assert_eq!(action, Some(ToolRetryAction::StripImageGen));
                let stripped = retry.begin_attempt(0).unwrap();
                assert_eq!(stripped["tool_choice"], "none");
                assert!(stripped.get("tools").is_none());
            } else {
                assert!(action.is_none());
                assert_eq!(replay["tool_choice"], choice);
                assert!(retry.begin_attempt(0).is_none());
            }
        }
    }
}
