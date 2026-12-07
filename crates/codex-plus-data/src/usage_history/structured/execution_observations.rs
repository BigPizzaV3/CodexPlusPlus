use chrono::{DateTime, Local, NaiveDate};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::borrow::Cow;

pub(super) const DETAIL_MS: i64 = 86_400_000;
pub(super) const LIST_MS: i64 = 7 * DETAIL_MS;

#[derive(Deserialize)]
pub(super) struct Item<'a> {
    #[serde(rename = "type")]
    pub(super) kind: &'a str,
    #[serde(borrow)]
    call_id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    name: Option<&'a RawValue>,
    #[serde(borrow)]
    namespace: Option<&'a RawValue>,
    #[serde(borrow)]
    arguments: Option<&'a RawValue>,
    #[serde(borrow)]
    output: Option<&'a RawValue>,
    #[serde(rename = "isError", borrow)]
    failed: Option<&'a RawValue>,
    #[serde(borrow)]
    error: Option<&'a RawValue>,
}

impl Item<'_> {
    pub(super) fn call_id(&self) -> Option<&str> {
        self.call_id.as_deref().or(self.id.as_deref())
    }
}

#[derive(Default)]
pub(super) struct Batch {
    pub(super) now_ms: i64,
    pub(super) rows: Vec<Observation>,
}

pub(super) struct Observation {
    pub(super) call_id: String,
    pub(super) timestamp_ms: i64,
    pub(super) position: u64,
    pub(super) end: Option<u64>,
    pub(super) is_output: bool,
    pub(super) name: Option<String>,
    pub(super) namespace: Option<String>,
    pub(super) process: Option<String>,
    pub(super) outcome: Option<&'static str>,
}

impl Batch {
    pub(super) fn capture(
        &mut self,
        item: &Item<'_>,
        timestamp: Option<&str>,
        position: u64,
        end: u64,
        cutoff: NaiveDate,
        skip: bool,
    ) -> bool {
        let is_output = match item.kind {
            "function_call" | "custom_tool_call" | "local_shell_call" => false,
            "function_call_output" | "custom_tool_call_output" | "local_shell_call_output" => true,
            _ => return true,
        };
        let Some(at) = timestamp.and_then(|at| DateTime::parse_from_rfc3339(at).ok()) else {
            return false;
        };
        if at.with_timezone(&Local).date_naive() < cutoff {
            return true;
        }
        let timestamp_ms = at.timestamp_millis();
        let recent = timestamp_ms <= self.now_ms && timestamp_ms > self.now_ms - DETAIL_MS;
        let listed = timestamp_ms <= self.now_ms && timestamp_ms > self.now_ms - LIST_MS;
        if is_output && !listed {
            return true;
        }
        let Some(call_id) = item.call_id().filter(|id| !skip && !id.is_empty()) else {
            return false;
        };
        let mut name = (!is_output).then(|| {
            item.name
                .and_then(|name| serde_json::from_str(name.get()).ok())
                .unwrap_or_else(|| {
                    if item.kind == "local_shell_call" {
                        "local_shell".into()
                    } else {
                        String::new()
                    }
                })
        });
        let mut namespace = (!is_output).then(|| {
            item.namespace
                .and_then(|ns| serde_json::from_str::<String>(ns.get()).ok())
                .unwrap_or_default()
        });
        let poll = name
            .as_deref()
            .is_some_and(|name| name.rsplit('.').next() == Some("write_stdin"));
        if !is_output
            && timestamp_ms <= self.now_ms - LIST_MS
            && !poll
            && !name.as_deref().unwrap().starts_with("mcp__")
            && !namespace.as_deref().unwrap().starts_with("mcp__")
        {
            name = None;
            namespace = None;
        }
        let (outcome, process) = if is_output {
            output_outcome(item)
        } else if !listed || !poll {
            (None, None)
        } else {
            let process = item.arguments.and_then(|args| {
                let raw = args.get();
                if raw.starts_with('"') {
                    serde_json::from_str::<String>(raw)
                        .ok()
                        .and_then(|decoded| poll_session(&decoded))
                } else {
                    poll_session(raw)
                }
            });
            (None, process.map(|session| session.to_string()))
        };
        self.rows.push(Observation {
            call_id: call_id.to_owned(),
            timestamp_ms,
            position,
            end: recent.then_some(end),
            is_output,
            name,
            namespace,
            process,
            outcome,
        });
        true
    }
}

fn output_outcome(item: &Item<'_>) -> (Option<&'static str>, Option<String>) {
    if item.failed.is_some_and(|value| value.get() == "true")
        || item
            .error
            .is_some_and(|error| !matches!(error.get(), "null" | "false"))
    {
        return (Some("failed"), None);
    }
    let Some(raw) = item.output.map(RawValue::get).filter(|raw| *raw != "null") else {
        return (Some("unknown"), None);
    };
    let projected = if raw.len() <= super::tool_receipts::MAX_JSON_TEXT_BYTES {
        serde_json::from_str::<Value>(raw)
            .ok()
            .map(|value| super::tool_receipts::compact(&value, 0, false))
    } else if raw.starts_with('"') {
        super::oversized::raw_receipt(raw)
    } else {
        super::oversized::structured_output(raw, false)
    };
    let Some(projected) = projected else {
        return (Some("completed"), None);
    };
    let (status, process) = outcome_from_metadata(&projected);
    (Some(status), process)
}

pub(super) fn outcome_from_metadata(value: &Value) -> (&'static str, Option<String>) {
    if let Some((running, id)) = super::exec_receipt(value) {
        if running {
            return ("running", id.parse::<u64>().ok().map(|id| id.to_string()));
        }
        let success = value
            .as_str()
            .unwrap()
            .lines()
            .any(|line| line == "Process exited with code 0");
        return (if success { "success" } else { "failed" }, None);
    }
    if value["isError"] == true
        || value["error"] == true
        || value["success"] == false
        || value
            .as_str()
            .is_some_and(|text| text.starts_with("Error:"))
        || ["exit_code", "exitCode"]
            .iter()
            .any(|key| value[key].as_i64().is_some_and(|code| code != 0))
    {
        return ("failed", None);
    }
    let direct = match value["status"].as_str() {
        Some("failed" | "error" | "cancelled" | "canceled" | "interrupted") => (6, "failed"),
        Some("unknown") => (5, "unknown"),
        Some("running" | "in_progress") => (4, "running"),
        Some("pending") => (3, "pending"),
        Some("success") => (2, "success"),
        _ if value["success"] == true
            || value["isError"] == false
            || value["exit_code"] == 0
            || value["exitCode"] == 0 =>
        {
            (2, "success")
        }
        _ => (1, "completed"),
    };
    let (_, status, process) = value
        .as_array()
        .or_else(|| value["content"].as_array())
        .into_iter()
        .flatten()
        .chain(value.get("text"))
        .map(|part| {
            let (status, process) = outcome_from_metadata(part);
            let priority = match status {
                "failed" => 6,
                "unknown" => 5,
                "running" => 4,
                "pending" => 3,
                "success" => 2,
                _ => 1,
            };
            (priority, status, process)
        })
        .chain(std::iter::once((direct.0, direct.1, None)))
        .max_by_key(|(priority, _, process)| (*priority, process.is_some()))
        .unwrap();
    (status, process)
}

pub(super) fn poll_session(arguments: &str) -> Option<u64> {
    #[derive(Deserialize)]
    struct Poll {
        session_id: u64,
    }
    serde_json::from_str::<Poll>(arguments)
        .ok()
        .map(|poll| poll.session_id)
}

impl Observation {
    pub(super) fn heap_bytes(&self) -> usize {
        self.call_id.capacity()
            + self.name.as_ref().map_or(0, String::capacity)
            + self.namespace.as_ref().map_or(0, String::capacity)
            + self.process.as_ref().map_or(0, String::capacity)
    }
}
