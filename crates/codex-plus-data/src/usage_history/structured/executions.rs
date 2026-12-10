//! 分页读取已采集的工具、技能与 MCP 元数据，不读取原会话正文。
use super::execution_detail::{Position, Positions, Receipt};
use super::*;
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Serialize;
use std::borrow::Cow;

const DETAIL_MS: i64 = 86_400_000;
pub(super) const LIST_MS: i64 = 7 * DETAIL_MS;
const RETENTION_DAYS: u64 = 60;
pub(super) const MAX_CALL_ID_BYTES: usize = 8 * 1024;
const MAX_LABEL_BYTES: usize = 4 * 1024;
const MAX_PENDING_POLLS: usize = 4_096;
const MAX_SEARCH_BYTES: usize = 8 * 1024;
// Keep room for JSON escaping and Base64 encoding of a maximum-length call ID.
const MAX_CURSOR_BYTES: usize = 128 * 1024;

pub(super) fn retention_start(now: i64) -> NaiveDate {
    DateTime::from_timestamp_millis(now)
        .unwrap()
        .with_timezone(&Local)
        .date_naive()
        - chrono::Days::new(RETENTION_DAYS - 1)
}

#[derive(Deserialize)]
pub(super) struct Item<'a> {
    #[serde(rename = "type")]
    pub(super) kind: &'a str,
    #[serde(borrow)]
    call_id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
    #[serde(borrow)]
    namespace: Option<Cow<'a, str>>,
    #[serde(borrow)]
    arguments: Option<&'a RawValue>,
    #[serde(borrow)]
    output: Option<&'a RawValue>,
    #[serde(rename = "isError")]
    is_error: Option<bool>,
    #[serde(borrow)]
    error: Option<&'a RawValue>,
}

impl Item<'_> {
    pub(super) fn is_call_kind(kind: &str) -> bool {
        matches!(
            kind,
            "function_call" | "custom_tool_call" | "local_shell_call"
        )
    }

    pub(super) fn is_call(&self) -> bool {
        Self::is_call_kind(self.kind)
    }

    pub(super) fn is_output(&self) -> bool {
        matches!(
            self.kind,
            "function_call_output" | "custom_tool_call_output" | "local_shell_call_output"
        )
    }

    pub(super) fn call_id(&self) -> Option<&str> {
        self.call_id.as_deref().or(self.id.as_deref())
    }

    pub(super) fn name(&self) -> &str {
        self.name
            .as_deref()
            .unwrap_or(if self.kind == "local_shell_call" {
                "local_shell"
            } else {
                ""
            })
    }

    pub(super) fn namespace(&self) -> &str {
        self.namespace.as_deref().unwrap_or("")
    }

    pub(super) fn is_poll(&self) -> bool {
        self.name().rsplit('.').next() == Some("write_stdin")
    }

    pub(super) fn needs_activity_payload(&self, state: &FileState) -> bool {
        if self.is_call()
            && (self
                .call_id()
                .is_none_or(|id| id.is_empty() || id.len() > MAX_CALL_ID_BYTES)
                || self.name().len() > MAX_LABEL_BYTES
                || self.namespace().len() > MAX_LABEL_BYTES)
        {
            return false;
        }
        match self.kind {
            "function_call" | "custom_tool_call" if self.is_poll() => !state.exec_skills.is_empty(),
            "function_call" | "custom_tool_call" => {
                self.name().starts_with("mcp__")
                    || self.namespace().starts_with("mcp__")
                    || tool_receipts::may_read_skill(self.name())
            }
            "function_call_output" | "custom_tool_call_output" => {
                self.call_id().is_some_and(|id| {
                    state.calls.contains_key(id) || state.exec_polls.contains_key(id)
                })
            }
            _ => false,
        }
    }

    fn poll_process(&self) -> Option<u64> {
        #[derive(Deserialize)]
        struct Poll {
            session_id: u64,
        }
        let arguments = self.arguments?.get();
        let decoded;
        let arguments = if arguments.starts_with('"') {
            decoded = serde_json::from_str::<String>(arguments).ok()?;
            &decoded
        } else {
            arguments
        };
        serde_json::from_str::<Poll>(arguments)
            .ok()
            .map(|poll| poll.session_id)
    }

    fn failed(&self) -> bool {
        self.is_error == Some(true)
            || self
                .error
                .is_some_and(|error| !matches!(error.get(), "null" | "false"))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Status {
    #[default]
    Pending,
    Running(Option<u64>),
    Completed,
    Success,
    Failed,
    Unknown,
    Conflict,
}

impl Status {
    fn terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Success | Self::Failed)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running(_) => "running",
            Self::Completed => "completed",
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Unknown | Self::Conflict => "unknown",
        }
    }

    fn from_compact(value: &Value, shell: bool) -> Option<Self> {
        if shell && let Some((running, process)) = value.as_str().and_then(exec_receipt) {
            return if running {
                Some(Self::Running(process.parse().ok()))
            } else {
                let code = value.as_str()?.lines().find_map(|line| {
                    line.strip_prefix("Process exited with code ")?
                        .split_whitespace()
                        .next()?
                        .parse::<i32>()
                        .ok()
                })?;
                Some(if code == 0 {
                    Self::Success
                } else {
                    Self::Failed
                })
            };
        }
        if value
            .as_str()
            .is_some_and(|text| text.starts_with("Error:"))
        {
            return Some(Self::Failed);
        }
        let direct = if value["isError"] == true
            || value["error"] == true
            || value["success"] == false
            || ["exit_code", "exitCode"]
                .iter()
                .any(|key| value[key].as_i64().is_some_and(|code| code != 0))
        {
            Some(Self::Failed)
        } else {
            match value["status"].as_str() {
                Some("failed" | "error" | "cancelled" | "canceled" | "interrupted") => {
                    Some(Self::Failed)
                }
                Some("unknown") => Some(Self::Unknown),
                Some("pending") => Some(Self::Pending),
                Some("running" | "in_progress") => Some(Self::Running(None)),
                Some("success") => Some(Self::Success),
                Some("completed") => Some(Self::Completed),
                _ if value["success"] == true
                    || value["isError"] == false
                    || value["exit_code"] == 0
                    || value["exitCode"] == 0 =>
                {
                    Some(Self::Success)
                }
                _ => None,
            }
        };
        // 文本/数组形式的回执可能把执行状态包在 MCP content 中。
        value
            .as_array()
            .or_else(|| value["content"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|value| Self::from_compact(value, shell))
            .chain(
                value
                    .get("text")
                    .and_then(|value| Self::from_compact(value, shell)),
            )
            .chain(direct)
            .max_by_key(|status| match status {
                Self::Conflict => 7,
                Self::Failed => 6,
                Self::Unknown => 5,
                Self::Running(Some(_)) => 4,
                Self::Running(_) => 3,
                Self::Pending => 2,
                Self::Success => 1,
                Self::Completed => 0,
            })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Completion {
    status: Status,
    duration: Option<u64>,
}

impl Completion {
    fn from_output(output: &Value, failed: bool, shell: bool, start: i64, end: i64) -> Self {
        let compact = tool_receipts::compact(output, 0, false);
        Self::from_metadata(&compact, output.is_null(), failed, shell, start, end)
    }

    fn from_metadata(
        compact: &Value,
        absent: bool,
        failed: bool,
        shell: bool,
        start: i64,
        end: i64,
    ) -> Self {
        let status = if failed {
            Status::Failed
        } else {
            Status::from_compact(compact, shell).unwrap_or(if shell || absent {
                Status::Unknown
            } else {
                Status::Completed
            })
        };
        Self {
            status,
            duration: status
                .terminal()
                .then(|| u64::try_from(end - start).ok())
                .flatten(),
        }
    }

    // 不完整副本不覆盖已确认回执；两个相互冲突的完成回执不提供伪造状态或耗时。
    fn merge(self, other: Self) -> Self {
        use Status::{Conflict, Pending, Running, Unknown};
        match (self.status, other.status) {
            _ if self == other => self,
            (Conflict, _) | (_, Conflict) => Self {
                status: Conflict,
                duration: None,
            },
            (Pending, _) => other,
            (_, Pending) => self,
            (a, b) if a.terminal() && b.terminal() => Self {
                status: Conflict,
                duration: None,
            },
            (a, _) if a.terminal() => self,
            (_, b) if b.terminal() => other,
            (Running(_), Running(_)) => Self {
                status: Running(None),
                duration: None,
            },
            _ => Self {
                status: Unknown,
                duration: None,
            },
        }
    }
}

#[derive(Clone)]
pub(super) struct Observation {
    pub(super) at: i64,
    pub(super) session: String,
    pub(super) id: String,
    pub(super) positions: Option<Box<Positions>>,
    name: String,
    namespace: String,
    skills: Vec<String>,
    completion: Completion,
}

impl Observation {
    pub(super) fn capture(item: &Item<'_>, session: &str, at: i64, now: i64) -> Option<Self> {
        if session.is_empty()
            || item.name().is_empty() && item.namespace().is_empty()
            || item.name().len() > MAX_LABEL_BYTES
            || item.namespace().len() > MAX_LABEL_BYTES
        {
            return None;
        }
        let mut row = Self {
            at,
            session: session.to_owned(),
            id: item
                .call_id()
                .filter(|id| !id.is_empty() && id.len() <= MAX_CALL_ID_BYTES)?
                .to_owned(),
            name: item.name().to_owned(),
            namespace: item.namespace().to_owned(),
            skills: Vec::new(),
            completion: Completion::default(),
            positions: None,
        };
        row.compact(now);
        Some(row)
    }

    fn compact(&mut self, now: i64) {
        if self.at <= now - LIST_MS {
            self.positions = None;
        }
        if self.at <= now - LIST_MS && !self.is_mcp() {
            self.name = String::new();
            self.namespace = String::new();
            self.completion = Completion::default();
        }
    }

    pub(super) fn with_position(mut self, position: Option<Position>, now: i64) -> Self {
        if self.at > now - LIST_MS {
            self.positions = position.map(|call| Box::new(Positions::new(call)));
        }
        self
    }

    pub(super) fn matches_call(&self, item: &Item<'_>) -> bool {
        item.is_call()
            && item.call_id() == Some(&self.id)
            && item.name() == self.name
            && item.namespace() == self.namespace
    }

    pub(super) fn confirmed_duration(&self) -> Option<u64> {
        self.completion.duration
    }

    pub(super) fn completed(&self) -> bool {
        self.completion.status.terminal()
    }

    pub(super) fn heap_bytes(&self) -> usize {
        self.session.capacity()
            + self.id.capacity()
            + self.name.capacity()
            + self.namespace.capacity()
            + self.skills.capacity() * std::mem::size_of::<String>()
            + self.skills.iter().map(String::capacity).sum::<usize>()
    }

    pub(super) fn indexed_id_bytes(&self) -> usize {
        self.id.len()
    }

    pub(super) fn classify_skill(&mut self, id: &str, timestamp: &str, payload: &Value) {
        if self.id == id
            && DateTime::parse_from_rfc3339(timestamp)
                .is_ok_and(|time| time.timestamp_millis() == self.at)
        {
            self.skills = payload["arguments"]["skillNames"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
    }

    fn is_mcp(&self) -> bool {
        self.name.starts_with("mcp__") || self.namespace.starts_with("mcp__")
    }

    fn is_shell(&self) -> bool {
        !self.is_mcp()
            && matches!(
                self.name.rsplit('.').next(),
                Some("exec_command" | "shell" | "local_shell")
            )
    }

    fn metadata(&self, now: i64) -> (&str, &str) {
        if self.at <= now - LIST_MS && !self.is_mcp() {
            ("", "")
        } else {
            (&self.name, &self.namespace)
        }
    }
}

pub(super) fn push(state: &mut FileState, call: Observation) {
    state.execution_detail_bytes += call.positions.as_deref().map_or(0, Positions::heap_bytes);
    state
        .execution_by_id
        .insert(call.id.clone(), state.execution_calls.len());
    state.execution_calls.push(call);
}

pub(super) fn accept_receipt(
    state: &mut FileState,
    item: &Item<'_>,
    at: i64,
    now: i64,
    position: Option<Position>,
    projected: bool,
) {
    let Some(id) = item.call_id() else {
        return;
    };
    if item.is_call() && item.is_poll() {
        if state.execution_running.is_empty() {
            return;
        }
        if let Some(process) = item.poll_process() {
            let mut active = state
                .execution_running
                .range((process, 0)..=(process, usize::MAX))
                .map(|&(_, index)| &state.execution_calls[index])
                .filter(|call| call.session == state.session && call.at <= at);
            if let Some(call) = active.next()
                && active.next().is_none()
            {
                if state.skip_executions
                    || state.execution_polls.len() >= MAX_PENDING_POLLS
                    || id.len() > MAX_CALL_ID_BYTES
                {
                    state.execution_truncated = true;
                } else {
                    match state.execution_polls.entry(id.to_owned()) {
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            state.execution_poll_bytes += id.len() + call.id.len();
                            entry.insert((call.id.clone(), call.at, process));
                        }
                        std::collections::hash_map::Entry::Occupied(mut entry) => {
                            state.execution_poll_bytes = state.execution_poll_bytes
                                - entry.get().0.capacity()
                                + call.id.len();
                            entry.insert((call.id.clone(), call.at, process));
                        }
                    }
                }
            }
        }
        return;
    }
    let poll = state.execution_polls.remove_entry(id).map(|(poll, call)| {
        state.execution_poll_bytes -= poll.capacity() + call.0.capacity();
        call
    });
    let Some(&index) = state
        .execution_by_id
        .get(poll.as_ref().map_or(id, |p| &p.0))
    else {
        return;
    };
    let call = &mut state.execution_calls[index];
    if call.session != state.session
        || poll.as_ref().is_some_and(|(_, start, process)| {
            call.at != *start || call.completion.status != Status::Running(Some(*process))
        })
        || at < call.at
        || call.completion.status.terminal()
        || call.at <= now - LIST_MS && !call.is_mcp()
    {
        return;
    }
    let output = item.output.map_or(Value::Null, |raw| {
        if projected {
            // The long-line reader has already extracted the receipt metadata.
            serde_json::from_str(raw.get()).expect("valid projected receipt")
        } else {
            tool_receipts::execution_output(raw)
        }
    });
    let completion = Completion::from_metadata(
        &output,
        output.is_null(),
        item.failed(),
        call.is_shell(),
        call.at,
        at,
    );
    let terminal_poll = completion.status.terminal()
        && (output
            .as_str()
            .and_then(exec_receipt)
            .is_some_and(|(running, _)| !running)
            || output["exit_code"].is_number()
            || output["exitCode"].is_number());
    let progress_poll = poll
        .as_ref()
        .is_some_and(|(_, _, process)| completion.status == Status::Running(Some(*process)));
    if let Some(positions) = &mut call.positions
        && (poll.is_none() || terminal_poll || progress_poll)
    {
        if let Some(position) = position
            && !state.skip_executions
        {
            let before = positions.heap_bytes();
            positions.push(Receipt {
                at,
                position,
                poll_id: poll.as_ref().map(|_| id.into()),
            });
            state.execution_detail_bytes += positions.heap_bytes() - before;
        } else {
            positions.truncated = true;
        }
    }
    if poll.is_some() && !terminal_poll {
        // 轮询的进度回执可供展示，但只有退出回执才能结束原调用。
        return;
    }
    if let Status::Running(Some(process)) = call.completion.status {
        state.execution_running.remove(&(process, index));
    }
    call.completion = completion;
    if let Status::Running(Some(process)) = completion.status {
        state.execution_running.insert((process, index));
    }
}

pub(super) fn compact(state: &mut FileState, now: i64) {
    let cutoff = retention_start(now);
    let before = state.execution_calls.len();
    let mut compacted = false;
    state.execution_detail_bytes = 0;
    state.execution_calls.retain_mut(|call| {
        if DateTime::from_timestamp_millis(call.at)
            .unwrap()
            .with_timezone(&Local)
            .date_naive()
            < cutoff
        {
            return false;
        }
        compacted |= matches!(call.completion.status, Status::Running(Some(_)))
            && call.at <= now - LIST_MS
            && !call.is_mcp();
        call.compact(now);
        state.execution_detail_bytes += call.positions.as_deref().map_or(0, Positions::heap_bytes);
        true
    });
    if state.execution_calls.len() < before {
        state.execution_calls.shrink_to_fit();
        state.execution_by_id.clear();
        state.execution_by_id.extend(
            state
                .execution_calls
                .iter()
                .enumerate()
                .map(|(i, call)| (call.id.clone(), i)),
        );
        state.execution_by_id.shrink_to_fit();
        compacted = true;
    }
    if compacted {
        state.execution_running = state
            .execution_calls
            .iter()
            .enumerate()
            .filter_map(|(i, call)| match call.completion.status {
                Status::Running(Some(process)) => Some((process, i)),
                _ => None,
            })
            .collect();
    }
    state.execution_polls.retain(|poll, (id, start, process)| {
        let keep = state.execution_by_id.get(id).is_some_and(|&i| {
            let call = &state.execution_calls[i];
            call.session == state.session
                && call.id == *id
                && call.at == *start
                && call.completion.status == Status::Running(Some(*process))
        });
        if !keep {
            state.execution_poll_bytes -= poll.capacity() + id.capacity();
        }
        keep
    });
}

#[derive(Deserialize, Serialize)]
struct Cursor(i64, String, String);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ExecutionQuery {
    start_at: i64,
    end_at: i64,
    scope_session_id: Option<String>,
    #[serde(default = "default_limit")]
    limit: usize,
    revision: Option<i64>,
    cursor: Option<String>,
    #[serde(default)]
    search: String,
    kind: Option<String>,
    #[serde(default)]
    include_activity_summary: bool,
}

fn default_limit() -> usize {
    50
}

impl ExecutionQuery {
    pub(super) fn parse(request: &Value) -> Result<Self> {
        ensure!(
            request["search"]
                .as_str()
                .is_none_or(|s| s.len() <= MAX_SEARCH_BYTES),
            "工具搜索词过长"
        );
        ensure!(
            request["cursor"]
                .as_str()
                .is_none_or(|s| s.len() <= MAX_CURSOR_BYTES),
            "工具游标过长"
        );
        let mut query = Self::deserialize(request)?;
        ensure!(
            query.start_at < query.end_at
                && DateTime::from_timestamp_millis(query.start_at).is_some()
                && DateTime::from_timestamp_millis(query.end_at - 1).is_some(),
            "工具时间范围无效"
        );
        ensure!((1..=200).contains(&query.limit), "工具分页大小无效");
        ensure!(
            query
                .kind
                .as_deref()
                .is_none_or(|kind| matches!(kind, "tool" | "skill" | "mcp")),
            "工具类别无效"
        );
        ensure!(query.revision.is_none_or(|rev| rev >= 0), "工具版本无效");
        if let Some(scope) = &mut query.scope_session_id {
            *scope = super::super::normalize_session_id(scope).context("会话范围 ID 无效")?;
        }
        if query.cursor.is_some() {
            ensure!(query.revision.is_some(), "工具游标需要版本");
            query.cursor()?;
        }
        query.search = query.search.trim().to_lowercase();
        Ok(query)
    }

    fn cursor(&self) -> Result<Option<Cursor>> {
        let Some(cursor) = &self.cursor else {
            return Ok(None);
        };
        let cursor: Cursor = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(cursor)?)?;
        ensure!(
            super::super::normalize_session_id(&cursor.1).is_some()
                && (1..=MAX_CALL_ID_BYTES).contains(&cursor.2.len()),
            "工具游标无效"
        );
        Ok(Some(cursor))
    }

    pub(super) fn read_page(&self, snapshot: &Snapshot, processing: bool, now: i64) -> Value {
        let revision = snapshot.updated_at;
        if self.revision.is_some_and(|rev| rev != revision) {
            return json!({"status":"stale","complete":false,"revision":revision});
        }
        let scope = self
            .scope_session_id
            .as_ref()
            .map(|session| snapshot.scope_members(session).1);
        let cutoff = retention_start(now);
        let in_scope = |session: &str| scope.as_ref().is_none_or(|ids| ids.contains(session));
        let in_range = |at: i64| {
            (self.start_at..self.end_at).contains(&at)
                && at <= now
                && DateTime::from_timestamp_millis(at)
                    .is_some_and(|at| at.with_timezone(&Local).date_naive() >= cutoff)
        };
        let mut identities: BTreeMap<_, (Option<&Observation>, bool, Completion)> = BTreeMap::new();
        for row in &snapshot.execution_calls {
            if !in_scope(&row.session) {
                continue;
            }
            // 在时间筛选前核对副本，避免区间外的冲突伪装成唯一调用。
            let relevant = in_range(row.at);
            identities
                .entry((row.session.as_str(), row.id.as_str()))
                .and_modify(|(existing, in_range, completion)| {
                    *in_range |= relevant;
                    *completion = completion.merge(row.completion);
                    if existing.is_some_and(|old| {
                        old.at != row.at
                            || old.metadata(now) != row.metadata(now)
                            || old.skills != row.skills
                    }) {
                        *existing = None;
                    }
                })
                .or_insert((Some(row), relevant, row.completion));
        }
        let classified: BTreeMap<_, _> = snapshot
            .tools
            .iter()
            .filter_map(Execution::from_tool)
            .map(|record| ((record.session, record.id), record))
            .collect();
        let conflicts = identities
            .values()
            .filter(|(row, relevant, _)| row.is_none() && *relevant)
            .count();
        let mut records = Vec::new();
        for (key, (row, relevant, completion)) in &identities {
            let Some(row) = row.filter(|_| *relevant) else {
                continue;
            };
            if let Some(classification) = classified.get(key).filter(|tool| tool.at == row.at) {
                let mut record = classification.clone();
                if completion.status != Status::Pending {
                    record.completion = *completion;
                }
                records.push(record);
            } else {
                let (name, namespace) = row.metadata(now);
                records.push(Execution {
                    at: row.at,
                    session: &row.session,
                    id: &row.id,
                    kind: if !row.skills.is_empty() {
                        "skill"
                    } else if row.is_mcp() {
                        "mcp"
                    } else {
                        "tool"
                    },
                    name: if name.is_empty() {
                        row.skills.first().map_or("", String::as_str)
                    } else {
                        name
                    },
                    namespace,
                    skills: row.skills.iter().map(String::as_str).collect(),
                    completion: *completion,
                });
            }
        }
        // 部分覆盖时仍返回旧读器已经采集的技能/MCP 回执。
        records.extend(classified.into_values().filter(|record| {
            in_scope(record.session)
                && in_range(record.at)
                && !identities.contains_key(&(record.session, record.id))
        }));
        records.sort_unstable_by(|a, b| b.key().cmp(&a.key()));
        let mut skill = 0;
        let mut mcp = 0;
        let mut tool = 0;
        let mut recent_skill = 0;
        let mut recent_mcp = 0;
        let mut recent_tool = 0;
        for record in &records {
            let (total, recent) = match record.kind {
                "skill" => (&mut skill, &mut recent_skill),
                "mcp" => (&mut mcp, &mut recent_mcp),
                _ => (&mut tool, &mut recent_tool),
            };
            *total += 1;
            *recent += u64::from(record.at > now - DETAIL_MS);
        }
        let outside_retention = DateTime::from_timestamp_millis(self.start_at)
            .unwrap()
            .with_timezone(&Local)
            .date_naive()
            < cutoff;
        let indexed = snapshot.ready
            && !processing
            && snapshot.errors == 0
            && snapshot.issues == 0
            && !snapshot.activity_truncated
            && !snapshot.execution_truncated
            && conflicts == 0;
        let complete = indexed && !outside_retention;
        let reason = if outside_retention {
            "outside-retention"
        } else if conflicts > 0 {
            "identity-conflict"
        } else if !indexed {
            "discovery-unconfirmed"
        } else {
            "indexed"
        };
        let count = |value: u64| {
            if !complete && value == 0 {
                Value::Null
            } else {
                json!(value)
            }
        };
        let filtered: Vec<_> = records
            .iter()
            .filter(|record| {
                (record.kind != "tool" || record.at > now - LIST_MS)
                    && self.kind.as_deref().is_none_or(|kind| kind == record.kind)
                    && [record.name, record.namespace]
                        .into_iter()
                        .chain(record.skills.iter().copied())
                        .any(|text| text.to_lowercase().contains(&self.search))
            })
            .collect();
        let cursor = match self.cursor() {
            Ok(cursor) => cursor,
            Err(error) => {
                return json!({"status":"unavailable","complete":false,"message":error.to_string()});
            }
        };
        let mut page = filtered
            .iter()
            .filter(|record| {
                cursor
                    .as_ref()
                    .is_none_or(|key| record.key() < (key.0, key.1.as_str(), key.2.as_str()))
            })
            .take(self.limit + 1)
            .copied()
            .collect::<Vec<_>>();
        let next = if page.len() > self.limit {
            page.pop();
            let (at, session, id) = page.last().unwrap().key();
            Some(
                URL_SAFE_NO_PAD.encode(
                    serde_json::to_vec(&Cursor(at, session.to_owned(), id.to_owned()))
                        .expect("execution cursor serialization"),
                ),
            )
        } else {
            None
        };
        let activity = if self.include_activity_summary && self.search.is_empty() {
            Some(self.activity_summary(&filtered, complete))
        } else {
            None
        };
        json!({
            "status":if complete {"ok"} else {"partial"},"complete":complete,"revision":revision,
            "items":page.iter().map(|record| record.value()).collect::<Vec<_>>(),
            "nextCursor":next,
            "summary":{
                "total":count(skill+mcp+tool),"matched":filtered.len(),"conflicts":conflicts,
                "skill":count(skill),"mcp":count(mcp),"tool":count(tool),
                "recentSkill":count(recent_skill),"recentMcp":count(recent_mcp),"recentTool":count(recent_tool),
                "classificationComplete":complete
            },
            "dailySummaries":[],
            "activitySummary":activity,
            "searchApplied":!self.search.is_empty(),
            "coverage":{"complete":complete,"precision":"exact","reason":reason},
            "scan":{"processing":processing}
        })
    }

    fn activity_summary(&self, records: &[&Execution<'_>], complete: bool) -> Value {
        let span = self.end_at - self.start_at;
        let width = span / 64 + i64::from(span % 64 != 0);
        let mut groups: BTreeMap<_, BTreeMap<i64, (u64, i64)>> = BTreeMap::new();
        for record in records.iter().filter(|record| record.kind != "tool") {
            let bucket = (record.at - self.start_at) / width;
            let names: Vec<_> = if record.kind == "skill" {
                record.skills.iter().map(|name| (*name, "")).collect()
            } else {
                vec![(record.name, record.namespace)]
            };
            for (name, namespace) in names {
                let (count, first) = groups
                    .entry((record.kind, name, namespace))
                    .or_default()
                    .entry(bucket)
                    .or_insert((0, record.at));
                *count += 1;
                *first = (*first).min(record.at);
            }
        }
        let group_count = groups.len();
        let mut groups: Vec<_> = groups
            .into_iter()
            .map(|(key, timeline)| {
                let count = timeline.values().map(|(count, _)| count).sum::<u64>();
                (count, key, timeline)
            })
            .collect();
        groups.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let groups = groups
            .into_iter()
            .take(100)
            .map(|(count, (kind, name, namespace), timeline)| {
                json!({"kind":kind,"name":name,"namespace":namespace,"count":count,
                    "timeline":timeline.into_iter().map(|(bucket,(count,first))| {
                        json!([bucket,count,first])
                    }).collect::<Vec<_>>()})
            })
            .collect::<Vec<_>>();
        json!({"groups":groups,"groupCount":group_count,"startAt":self.start_at,
            "bucketWidthMs":width,"bucketCount":64,"complete":complete && group_count <= 100})
    }
}

#[derive(Clone)]
struct Execution<'a> {
    at: i64,
    session: &'a str,
    id: &'a str,
    kind: &'static str,
    name: &'a str,
    namespace: &'a str,
    skills: Vec<&'a str>,
    completion: Completion,
}

impl<'a> Execution<'a> {
    fn from_tool(tool: &'a ToolRecord) -> Option<Self> {
        let at = DateTime::parse_from_rfc3339(&tool.call.timestamp)
            .ok()?
            .timestamp_millis();
        let payload = &tool.call.payload;
        let mut skills: Vec<_> = payload["arguments"]["skillNames"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        skills.sort_unstable();
        skills.dedup();
        let namespace = payload["namespace"].as_str().unwrap_or("");
        let name = payload["name"].as_str().unwrap_or("");
        let kind = if !skills.is_empty() {
            "skill"
        } else if name.starts_with("mcp__") || namespace.starts_with("mcp__") {
            "mcp"
        } else {
            return None;
        };
        let shell =
            kind == "skill" && matches!(name.rsplit('.').next(), Some("exec_command" | "shell"));
        let completion = tool.output["timestamp"]
            .as_str()
            .and_then(|timestamp| DateTime::parse_from_rfc3339(timestamp).ok())
            .map_or_else(Completion::default, |end| {
                Completion::from_output(
                    &tool.output["output"],
                    tool.output["error"] == true || tool.output["isError"] == true,
                    shell,
                    at,
                    end.timestamp_millis(),
                )
            });
        Some(Self {
            at,
            session: &tool.call.session,
            id: &tool.id,
            kind,
            name: if name.is_empty() {
                skills.first().copied().unwrap_or("")
            } else {
                name
            },
            namespace,
            skills,
            completion,
        })
    }

    fn key(&self) -> (i64, &str, &str) {
        (self.at, self.session, self.id)
    }

    fn value(&self) -> Value {
        json!({"timestampMs":self.at,"sessionId":self.session,"id":self.id,
            "kind":self.kind,"name":self.name,"namespace":self.namespace,
            "status":self.completion.status.name(),"durationMs":self.completion.duration})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARENT: &str = "00000000-0000-4000-8000-000000000001";
    const CHILD: &str = "00000000-0000-4000-8000-000000000002";
    const OTHER: &str = "00000000-0000-4000-8000-000000000003";

    fn time(at: i64) -> String {
        DateTime::from_timestamp_millis(at).unwrap().to_rfc3339()
    }

    fn tool(
        session: &str,
        id: &str,
        at: i64,
        name: &str,
        skills: &[&str],
        status: &str,
    ) -> ToolRecord {
        ToolRecord {
            id: id.to_owned(),
            call: Call {
                timestamp: time(at),
                session: session.to_owned(),
                payload: json!({"name":name,"arguments":{"skillNames":skills,"cmd":"unexposed-body"}}),
            },
            output: json!({"timestamp":time(at+17),"output":{"status":status,"body":"unexposed-body"}}),
            date: Local::now().date_naive(),
        }
    }

    fn observed(session: &str, id: &str, at: i64, name: &str, namespace: &str) -> Observation {
        Observation {
            at,
            session: session.to_owned(),
            id: id.to_owned(),
            name: name.to_owned(),
            namespace: namespace.to_owned(),
            skills: Vec::new(),
            completion: Completion::default(),
            positions: None,
        }
    }

    #[test]
    fn paging_search_scope_and_timeline_preserve_known_metadata_only() -> Result<()> {
        let at = 1_790_000_000_000;
        let snapshot = Snapshot {
            ready: true,
            updated_at: 123,
            sessions: [PARENT, CHILD, OTHER]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            scope_parents: BTreeMap::from([(CHILD.to_owned(), PARENT.to_owned())]),
            tools: vec![
                tool(
                    PARENT,
                    "skill-1",
                    at,
                    "read_file",
                    &["alpha", "beta"],
                    "completed",
                ),
                tool(CHILD, "skill-2", at, "exec_command", &["alpha"], "pending"),
                tool(CHILD, "mcp-1", at + 3, "mcp__fixture", &[], "completed"),
                tool(OTHER, "outside", at + 4, "mcp__outside", &[], "completed"),
                tool(PARENT, "ordinary", at + 5, "apply_patch", &[], "completed"),
            ],
            execution_calls: vec![
                observed(PARENT, "skill-1", at, "read_file", ""),
                observed(CHILD, "skill-2", at, "exec_command", ""),
                observed(CHILD, "mcp-1", at + 3, "mcp__fixture", ""),
                observed(OTHER, "outside", at + 4, "mcp__outside", ""),
                observed(PARENT, "ordinary", at + 5, "apply_patch", ""),
            ],
            ..Snapshot::default()
        };
        let mut request = json!({"startAt":at,"endAt":at+64,"scopeSessionId":PARENT,
            "limit":1,"includeActivitySummary":true});
        let read = |request: &Value| -> Result<Value> {
            Ok(ExecutionQuery::parse(request)?.read_page(&snapshot, false, at + 64))
        };
        let first = read(&request)?;
        assert_eq!(first["status"], "ok");
        assert_eq!(first["summary"]["total"], 4);
        assert_eq!(first["summary"]["tool"], 1);
        assert_eq!(first["summary"]["skill"], 2);
        assert_eq!(first["summary"]["mcp"], 1);
        assert_eq!(first["summary"]["matched"], 4);
        assert_eq!(first["summary"]["classificationComplete"], true);
        assert_eq!(first["items"][0]["id"], "ordinary");
        assert_eq!(first["items"][0]["status"], "pending");
        assert_eq!(first["items"][0]["durationMs"], Value::Null);
        assert_eq!(first["activitySummary"]["groups"][0]["name"], "alpha");
        assert_eq!(
            first["activitySummary"]["groups"][0]["timeline"],
            json!([[0, 2, at]])
        );
        assert!(!first.to_string().contains("unexposed-body"));

        request["revision"] = first["revision"].clone();
        request["cursor"] = first["nextCursor"].clone();
        let second = read(&request)?;
        assert_eq!(second["items"][0]["id"], "mcp-1");
        assert_eq!(second["items"][0]["status"], "completed");
        assert_eq!(second["items"][0]["durationMs"], 17);
        request["cursor"] = second["nextCursor"].clone();
        let third = read(&request)?;
        assert_eq!(third["items"][0]["id"], "skill-2");
        assert_eq!(third["items"][0]["durationMs"], Value::Null);
        request["cursor"] = third["nextCursor"].clone();
        let fourth = read(&request)?;
        assert_eq!(fourth["items"][0]["id"], "skill-1");
        assert_eq!(fourth["nextCursor"], Value::Null);
        request["revision"] = json!(122);
        assert_eq!(read(&request)?["status"], "stale");

        let search =
            read(&json!({"startAt":at,"endAt":at+64,"scopeSessionId":PARENT,"search":"ALPHA"}))?;
        assert_eq!(search["summary"]["matched"], 2);
        assert_eq!(search["summary"]["skill"], 2);
        assert_eq!(search["summary"]["mcp"], 1);
        assert_eq!(search["items"].as_array().unwrap().len(), 2);
        let body = read(&json!({"startAt":at,"endAt":at+64,"search":"unexposed-body"}))?;
        assert_eq!(body["items"], json!([]));
        let ordinary = read(&json!({"startAt":at,"endAt":at+64,"kind":"tool"}))?;
        assert_eq!(ordinary["items"][0]["name"], "apply_patch");
        assert_eq!(ordinary["summary"]["tool"], 1);
        assert_eq!(ordinary["coverage"]["reason"], "indexed");
        assert!(
            ExecutionQuery::parse(&json!({"startAt":at,"endAt":at+64,"cursor":"invalid"})).is_err()
        );
        Ok(())
    }

    #[test]
    fn query_bounds_cover_search_and_round_trip_large_call_id() -> Result<()> {
        let read = |search: &str, cursor: &str| {
            ExecutionQuery::parse(&json!({"startAt":1,"endAt":2,"revision":0,
                "search":search,"cursor":cursor}))
        };
        let id = "\u{0001}".repeat(MAX_CALL_ID_BYTES);
        let cursor =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&Cursor(1, PARENT.into(), id.clone()))?);
        assert_eq!(read(&"查".repeat(1_000), &cursor)?.cursor()?.unwrap().2, id);
        assert!(read(&"a".repeat(MAX_SEARCH_BYTES + 1), &cursor).is_err());
        assert!(read("tool", &"a".repeat(MAX_CURSOR_BYTES + 1)).is_err());
        Ok(())
    }

    #[test]
    fn execution_list_matches_direct_and_background_receipts_without_copying_bodies() -> Result<()>
    {
        let now = Local::now().timestamp_millis();
        let at = now - 1_000;
        let mut state = FileState::default();
        let cutoff = retention_start(now);
        let line = |kind, timestamp, payload| {
            json!({"type":kind,"timestamp":time(at + timestamp),"payload":payload}).to_string()
        };
        state.accept(
            line("session_meta", 0, json!({"id":PARENT})).as_bytes(),
            cutoff,
        );
        let rows = [
            (
                1,
                json!({"type":"function_call","call_id":"ordinary","name":"apply_patch",
                       "arguments":"private-input"}),
            ),
            (
                14,
                json!({"type":"function_call_output","call_id":"ordinary",
                        "output":"private-output"}),
            ),
            (
                21,
                json!({"type":"custom_tool_call","call_id":"failed","name":"fixture"}),
            ),
            (
                35,
                json!({"type":"custom_tool_call_output","call_id":"failed","error":"private-error"}),
            ),
            (
                36,
                json!({"type":"local_shell_call","id":"shell","action":{"command":"private-shell"}}),
            ),
            (
                70,
                json!({"type":"local_shell_call_output","id":"shell",
                        "output":"Chunk ID: fixture\nWall time: 0.01 seconds\nProcess exited with code 2\nOutput:\nprivate-process"}),
            ),
            (
                80,
                json!({"type":"function_call","call_id":"unknown","name":"functions.exec_command",
                        "arguments":r#"{"cmd":"private-shell"}"#}),
            ),
            (
                90,
                json!({"type":"function_call_output","call_id":"unknown",
                        "output":"Output:\nProcess exited with code 0\nprivate-output"}),
            ),
            (
                91,
                json!({"type":"function_call","call_id":"background","name":"functions.exec_command",
                        "arguments":r#"{"cmd":"private-shell"}"#}),
            ),
            (
                92,
                json!({"type":"function_call_output","call_id":"background",
                        "output":"Process running with session ID 42\nOutput:\nprivate-output"}),
            ),
            (
                93,
                json!({"type":"function_call","call_id":"failed-poll","name":"functions.write_stdin",
                        "arguments":{"session_id":42,"chars":""}}),
            ),
            (
                94,
                json!({"type":"function_call_output","call_id":"failed-poll","isError":true,
                        "output":"Tool call error: private-poll-failure"}),
            ),
        ];
        for (offset, payload) in rows {
            state.accept(line("response_item", offset, payload).as_bytes(), cutoff);
        }
        let query = ExecutionQuery::parse(&json!({"startAt":at,"endAt":now}))?;
        let page = |state: &FileState| {
            let snapshot = Snapshot {
                ready: true,
                updated_at: now,
                execution_calls: state.execution_calls.clone(),
                ..Snapshot::default()
            };
            query.read_page(&snapshot, false, now)
        };
        let running = page(&state);
        assert_eq!(running["items"][0]["id"], "background");
        assert_eq!(running["items"][0]["status"], "running");
        assert!(running["items"][0]["durationMs"].is_null());
        assert!(state.execution_polls.is_empty());
        for (offset, payload) in [
            (
                110,
                json!({"type":"function_call","call_id":"poll","name":"functions.write_stdin",
                         "arguments":r#"{"session_id":42,"chars":""}"#}),
            ),
            (
                125,
                json!({"type":"function_call_output","call_id":"poll",
                         "output":"Process exited with code 0\nOutput:\nprivate-output"}),
            ),
        ] {
            state.accept(line("response_item", offset, payload).as_bytes(), cutoff);
        }
        let complete = page(&state);
        assert_eq!(complete["summary"]["tool"], 5);
        let rows = complete["items"].as_array().unwrap();
        for (id, status, duration) in [
            ("background", "success", json!(34)),
            ("unknown", "unknown", Value::Null),
            ("shell", "failed", json!(34)),
            ("failed", "failed", json!(14)),
            ("ordinary", "completed", json!(13)),
        ] {
            let row = rows.iter().find(|row| row["id"] == id).unwrap();
            assert_eq!(row["status"], status, "{id}");
            assert_eq!(row["durationMs"], duration, "{id}");
        }
        assert!(state.execution_polls.is_empty());
        assert!(state.tools.is_empty());
        assert!(!complete.to_string().contains("private-"));
        Ok(())
    }

    #[test]
    fn bounded_polls_require_an_unambiguous_running_call() {
        let now = Local::now().timestamp_millis();
        let mut state = FileState {
            session: PARENT.into(),
            ..FileState::default()
        };
        let mut original = observed(PARENT, "started", now - 10, "exec_command", "");
        original.completion.status = Status::Running(Some(7));
        push(&mut state, original);
        state.execution_running.insert((7, 0));
        let raw = |id: &str| {
            format!(
                r#"{{"type":"function_call","call_id":"{id}","name":"write_stdin","arguments":{{"session_id":7}}}}"#
            )
        };
        for i in 0..MAX_PENDING_POLLS {
            accept_receipt(
                &mut state,
                &serde_json::from_str(&raw(&i.to_string())).unwrap(),
                now,
                now,
                None,
                false,
            );
        }
        let before = state.execution_poll_bytes;
        accept_receipt(
            &mut state,
            &serde_json::from_str(&raw("overflow")).unwrap(),
            now,
            now,
            None,
            false,
        );
        assert_eq!(state.execution_polls.len(), MAX_PENDING_POLLS);
        assert_eq!(state.execution_poll_bytes, before);
        assert!(state.execution_truncated);
        let last = r#"{"type":"function_call_output","call_id":"0","output":{"exit_code":0}}"#;
        accept_receipt(
            &mut state,
            &serde_json::from_str(last).unwrap(),
            now,
            now,
            None,
            false,
        );
        assert_eq!(state.execution_calls[0].completion.status, Status::Success);
        assert_eq!(state.execution_calls[0].completion.duration, Some(10));
        compact(&mut state, now);
        assert!(state.execution_polls.is_empty());
        assert_eq!(state.execution_poll_bytes, 0);

        for name in ["first", "second"] {
            let mut call = observed(PARENT, name, now, "exec_command", "");
            call.completion.status = Status::Running(Some(7));
            state
                .execution_running
                .insert((7, state.execution_calls.len()));
            push(&mut state, call);
        }
        accept_receipt(
            &mut state,
            &serde_json::from_str(&raw("ambiguous")).unwrap(),
            now,
            now,
            None,
            false,
        );
        assert!(state.execution_polls.is_empty());
    }

    #[test]
    fn expired_names_preserve_counts_but_not_search_results_and_conflicts_remain_partial()
    -> Result<()> {
        let now = 1_790_000_000_000;
        let boundary = now - LIST_MS;
        let old = observed(PARENT, "old", boundary, "apply_patch", "functions");
        let mut compacted = old.clone();
        compacted.compact(now);
        assert!(compacted.name.is_empty());
        assert!(compacted.namespace.is_empty());
        let mut snapshot = Snapshot {
            ready: true,
            updated_at: now,
            execution_calls: vec![
                old,
                compacted,
                observed(PARENT, "new", boundary + 1, "read_file", "functions"),
                observed(PARENT, "mcp", boundary - 1, "query", "mcp__fixture"),
                observed(PARENT, "expired", now - 70 * DETAIL_MS, "old", ""),
            ],
            ..Snapshot::default()
        };
        let request = json!({"startAt":boundary-2,"endAt":now,"includeActivitySummary":true});
        let query = ExecutionQuery::parse(&request)?;
        let page = query.read_page(&snapshot, false, now);
        assert_eq!(page["summary"]["total"], 3);
        assert_eq!(page["summary"]["tool"], 2);
        assert_eq!(page["summary"]["matched"], 2);
        assert_eq!(page["items"][0]["id"], "new");
        assert_eq!(page["items"][1]["id"], "mcp");
        assert_eq!(
            page["activitySummary"]["groups"][0]["namespace"],
            "mcp__fixture"
        );
        let search = ExecutionQuery::parse(
            &json!({"startAt":boundary-2,"endAt":now,"search":"apply_patch"}),
        )?
        .read_page(&snapshot, false, now);
        assert_eq!(search["summary"]["matched"], 0);
        assert_eq!(search["summary"]["total"], 3);
        snapshot.execution_calls.push(observed(
            PARENT,
            "new",
            boundary - 10,
            "read_file",
            "functions",
        ));
        let conflicted = query.read_page(&snapshot, false, now);
        assert_eq!(conflicted["summary"]["conflicts"], 1);
        assert_eq!(conflicted["summary"]["classificationComplete"], false);
        assert_eq!(conflicted["summary"]["total"], 2);
        assert_eq!(conflicted["summary"]["matched"], 1);
        assert_eq!(conflicted["coverage"]["reason"], "identity-conflict");
        let old_range = ExecutionQuery::parse(&json!({"startAt":now-80*DETAIL_MS,"endAt":now}))?
            .read_page(&snapshot, false, now);
        assert_eq!(old_range["coverage"]["reason"], "outside-retention");
        assert_eq!(old_range["summary"]["total"], 2);
        Ok(())
    }

    #[test]
    fn incremental_reader_captures_pending_and_ordinary_calls_without_retaining_body() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let at = Local::now();
        let body = "private-tool-input".repeat(4_500);
        let wrap =
            |payload| json!({"type":"response_item","timestamp":at.to_rfc3339(),"payload":payload});
        let rows = [
            json!({"type":"session_meta","timestamp":at.to_rfc3339(),"payload":{"id":PARENT}}),
            wrap(
                json!({"type":"function_call","call_id":"ordinary","name":"apply_patch",
                "arguments":body}),
            ),
            wrap(json!({"type":"function_call_output","call_id":"ordinary","output":body})),
            wrap(json!({"type":"local_shell_call","id":"shell","action":{"command":body}})),
            wrap(
                json!({"type":"function_call","call_id":"pending","name":"functions.exec_command",
                "arguments":{"cmd":"cat /skills/fixture/SKILL.md"}}),
            ),
            wrap(
                json!({"type":"function_call","call_id":"mcp","name":"query","namespace":"mcp__fixture",
                "arguments":{"secret":body}}),
            ),
            wrap(
                json!({"type":"function_call","call_id":"poll","name":"functions.write_stdin",
                "arguments":{"session_id":42,"chars":""}}),
            ),
        ];
        let text = rows
            .iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>();
        let path = temp.path().canonicalize()?.join("rollout.jsonl");
        fs::write(&path, text)?;
        let mut state = FileState::default();
        assert!(state.read_with_budget(
            &path,
            at.date_naive(),
            &mut index_budget::Budget::new(std::iter::empty()),
        )?);
        assert_eq!(state.execution_calls.len(), 4);
        assert_eq!(state.execution_calls[2].skills, ["fixture"]);
        assert!(
            state
                .execution_calls
                .iter()
                .all(|row| row.heap_bytes() < 200)
        );
        assert!(!state.execution_truncated);
        assert!(state.tools.is_empty());
        let mut snapshot = Snapshot {
            ready: true,
            updated_at: at.timestamp_millis(),
            execution_calls: state.execution_calls,
            ..Snapshot::default()
        };
        let query = ExecutionQuery::parse(&json!({
            "startAt":at.timestamp_millis()-1,"endAt":at.timestamp_millis()+1,
            "includeActivitySummary":true
        }))?;
        let page = query.read_page(&snapshot, false, at.timestamp_millis());
        assert_eq!(page["summary"]["total"], 4);
        assert_eq!(page["summary"]["tool"], 2);
        assert_eq!(page["summary"]["mcp"], 1);
        assert_eq!(page["summary"]["skill"], 1);
        assert_eq!(page["summary"]["classificationComplete"], true);
        assert!(!page.to_string().contains("private-tool-input"));
        assert!(
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["id"] != "poll")
        );
        snapshot.execution_truncated = true;
        let partial = query.read_page(&snapshot, false, at.timestamp_millis());
        assert_eq!(partial["summary"]["total"], 4);
        assert_eq!(partial["summary"]["classificationComplete"], false);
        Ok(())
    }
}
