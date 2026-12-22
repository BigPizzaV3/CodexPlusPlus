//! 拓展只读访问 Codex 会话历史：会话列表来自 Codex 的线程表，消息来自会话的 rollout 文件。
//!
//! 全程只读：数据库以只读方式打开（WAL 下用 immutable 兜底），rollout 只读不写。返回的是
//! 整理过的条目（消息、工具调用、工具结果、推理摘要），不含加密推理内容与 Codex 注入的环境上下文。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::Context;
use rusqlite::{Connection, OpenFlags, params_from_iter};
use serde_json::{Value, json};

/// 一页最多取多少条，防止拓展一次把超长会话全拉进页面。
pub const MAX_PAGE: usize = 500;
/// 单个条目文本的截断长度（工具输出可能极长）。
const MAX_TEXT: usize = 20_000;

static THREAD_NAMES: OnceLock<Mutex<crate::session_names::ThreadNameCache>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_THREAD_DB_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_EVENT_CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Codex 注入到用户消息里的上下文块，不是用户自己说的话。
pub(crate) const INJECTED_PREFIXES: &[&str] = &[
    "<environment_context>",
    "<user_instructions>",
    "<permissions instructions>",
    "<turn_aborted>",
    "# AGENTS.md instructions",
];

pub(crate) fn open_readonly(path: &Path) -> anyhow::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if let Ok(connection) = Connection::open_with_flags(path, flags) {
        match connection.query_row("SELECT 1 FROM threads LIMIT 1", [], |_| Ok(())) {
            Ok(()) | Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(connection),
            Err(_) => {}
        }
    }
    // WAL 模式下只读连接可能因为写不了 -shm 而打不开：退到 immutable（读到的是已落盘的内容）。
    let uri = format!("file:{}?mode=ro&immutable=1", path.display());
    Connection::open_with_flags(uri, flags).with_context(|| format!("无法只读打开 {}", path.display()))
}

pub(crate) fn table_columns(connection: &Connection) -> anyhow::Result<Vec<String>> {
    let mut statement = connection.prepare("PRAGMA table_info(threads)")?;
    let columns = statement.query_map([], |row| row.get::<_, String>(1))?.collect::<Result<Vec<_>, _>>()?;
    Ok(columns)
}

fn open_thread_db_with_path(home: &Path) -> anyhow::Result<(PathBuf, Connection, Vec<String>)> {
    #[cfg(test)]
    TEST_THREAD_DB_OPENS.with(|count| count.set(count.get() + 1));
    for path in crate::codex_sqlite::codex_session_db_paths_from_home(home) {
        if !path.exists() {
            continue;
        }
        if let Ok(connection) = open_readonly(&path) {
            let columns = table_columns(&connection)?;
            if columns.iter().any(|column| column == "id") && columns.iter().any(|column| column == "rollout_path") {
                return Ok((path, connection, columns));
            }
        }
    }
    anyhow::bail!("没有找到 Codex 的会话数据库")
}

pub(crate) fn thread_db(home: &Path) -> anyhow::Result<(Connection, Vec<String>)> {
    let (_, connection, columns) = open_thread_db_with_path(home)?;
    Ok((connection, columns))
}

/// 线程表里我们会读的列；旧版本缺的列按空值处理。
const THREAD_COLUMNS: &[&str] = &[
    "id", "title", "cwd", "model", "created_at", "updated_at", "archived", "first_user_message", "rollout_path", "git_branch",
];

fn select_list(columns: &[String]) -> String {
    THREAD_COLUMNS
        .iter()
        .map(|column| if columns.iter().any(|existing| existing == column) { (*column).to_string() } else { format!("NULL AS {column}") })
        .collect::<Vec<_>>()
        .join(", ")
}

fn thread_value(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Value, Option<String>)> {
    let text = |index: usize| row.get::<_, Option<String>>(index).ok().flatten();
    let number = |index: usize| row.get::<_, Option<i64>>(index).ok().flatten();
    let rollout = text(8);
    Ok((
        json!({
            "id": text(0).unwrap_or_default(),
            "title": text(1).unwrap_or_default(),
            "cwd": text(2).unwrap_or_default(),
            "model": text(3).unwrap_or_default(),
            "createdAt": number(4),
            "updatedAt": number(5),
            "archived": number(6).unwrap_or(0) != 0,
            "preview": truncate(&text(7).unwrap_or_default(), 200),
            "gitBranch": text(9).unwrap_or_default(),
        }),
        rollout,
    ))
}

/// 会话列表：`{ search?, archived?, limit?, offset? }`，按更新时间倒序。
pub fn list_sessions(home: &Path, query: &Value) -> anyhow::Result<Value> {
    let (connection, columns) = thread_db(home)?;
    let has = |column: &str| columns.iter().any(|existing| existing == column);
    let limit = query.get("limit").and_then(Value::as_u64).unwrap_or(50).clamp(1, MAX_PAGE as u64) as usize;
    let offset = query.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let mut conditions = Vec::new();
    let mut values: Vec<String> = Vec::new();
    if has("archived") {
        match query.get("archived").and_then(Value::as_bool) {
            Some(true) => conditions.push("archived != 0".to_string()),
            Some(false) | None => conditions.push("(archived = 0 OR archived IS NULL)".to_string()),
        }
    }
    if let Some(search) = query.get("search").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty()) {
        let fields = ["title", "first_user_message", "cwd"].into_iter().filter(|column| has(column)).collect::<Vec<_>>();
        if !fields.is_empty() {
            let pattern = format!("%{}%", search.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
            conditions.push(format!(
                "({})",
                fields.iter().map(|column| format!("{column} LIKE ? ESCAPE '\\'")).collect::<Vec<_>>().join(" OR ")
            ));
            values.extend(std::iter::repeat_n(pattern, fields.len()));
        }
    }
    let filter = if conditions.is_empty() { String::new() } else { format!(" WHERE {}", conditions.join(" AND ")) };
    let order = if has("updated_at") { " ORDER BY updated_at DESC" } else { "" };
    let total: i64 = connection.query_row(&format!("SELECT count(*) FROM threads{filter}"), params_from_iter(values.iter()), |row| row.get(0))?;
    let sql = format!("SELECT {} FROM threads{filter}{order} LIMIT {limit} OFFSET {offset}", select_list(&columns));
    let mut statement = connection.prepare(&sql)?;
    let sessions = statement
        .query_map(params_from_iter(values.iter()), thread_value)?
        .filter_map(Result::ok)
        .map(|(session, _)| session)
        .collect::<Vec<_>>();
    Ok(json!({ "sessions": sessions, "total": total, "offset": offset, "limit": limit }))
}

/// 按条件筛会话：条件下推到 SQL，不受「最近 500 条」限制。
/// `{ id?, cwd?（前缀）, archived?, createdAfter?, createdBefore?, limit? }`
fn filter_sessions(home: &Path, options: &Value) -> anyhow::Result<Value> {
    let (connection, columns) = thread_db(home)?;
    let has = |column: &str| columns.iter().any(|existing| existing == column);
    let mut conditions = Vec::new();
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(id) = options.get("id").and_then(Value::as_str) {
        conditions.push("id = ?".to_string());
        values.push(id.to_string().into());
    }
    if has("archived") {
        match options.get("archived").and_then(Value::as_bool) {
            Some(true) => conditions.push("archived != 0".to_string()),
            Some(false) => conditions.push("(archived = 0 OR archived IS NULL)".to_string()),
            // 按 id 精确查时不限归档状态；其余默认只看未归档。
            None if options.get("id").is_some() => {}
            None => conditions.push("(archived = 0 OR archived IS NULL)".to_string()),
        }
    }
    if let (Some(cwd), true) = (options.get("cwd").and_then(Value::as_str), has("cwd")) {
        conditions.push("cwd LIKE ? ESCAPE '\\'".to_string());
        values.push(format!("{}%", cwd.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")).into());
    }
    if has("created_at") {
        if let Some(after) = options.get("createdAfter").and_then(Value::as_i64) {
            conditions.push("created_at >= ?".to_string());
            values.push(after.into());
        }
        if let Some(before) = options.get("createdBefore").and_then(Value::as_i64) {
            conditions.push("created_at < ?".to_string());
            values.push(before.into());
        }
    }
    let limit = options.get("limit").and_then(Value::as_u64).unwrap_or(MAX_PAGE as u64).clamp(1, MAX_PAGE as u64);
    let filter = if conditions.is_empty() { String::new() } else { format!(" WHERE {}", conditions.join(" AND ")) };
    let order = if has("updated_at") { " ORDER BY updated_at DESC" } else { "" };
    let sql = format!("SELECT {} FROM threads{filter}{order} LIMIT {limit}", select_list(&columns));
    let mut statement = connection.prepare(&sql)?;
    let sessions = statement
        .query_map(params_from_iter(values.iter()), thread_value)?
        .filter_map(Result::ok)
        .map(|(session, _)| session)
        .collect::<Vec<_>>();
    Ok(Value::Array(sessions))
}

fn find_thread(home: &Path, id: &str) -> anyhow::Result<(Value, Option<PathBuf>)> {
    let (connection, columns) = thread_db(home)?;
    let sql = format!("SELECT {} FROM threads WHERE id = ?1", select_list(&columns));
    let (session, rollout) = connection
        .query_row(&sql, [id], thread_value)
        .map_err(|_| anyhow::anyhow!("没有找到会话 {id}"))?;
    Ok((session, rollout.filter(|path| !path.is_empty()).map(PathBuf::from)))
}

/// 单个会话的元信息。
pub fn get_session(home: &Path, id: &str) -> anyhow::Result<Value> {
    Ok(find_thread(home, id)?.0)
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut cut = text.chars().take(limit).collect::<String>();
    cut.push('…');
    cut
}

fn content_text(content: &Value) -> String {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| match block.get("type").and_then(Value::as_str)? {
            "input_text" | "output_text" | "text" => block.get("text").and_then(Value::as_str).map(str::to_string),
            "input_image" => Some("[图片]".to_string()),
            _ => None,
        })
        .filter(|text| {
            let trimmed = text.trim_start();
            !trimmed.is_empty() && !INJECTED_PREFIXES.iter().any(|prefix| trimmed.starts_with(prefix))
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn output_text(output: &Value) -> String {
    match output {
        Value::String(text) => text.clone(),
        Value::Array(_) => content_text(output),
        Value::Object(object) => object
            .get("content")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| output.to_string()),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// 把 rollout 整理成事件日志：`{ type, seq, time, data }`，seq 从 0 连续编号。
/// 类型：`turn/start`、`user/message`、`assistant/message`、`assistant/reasoning`、`tool/call`、`tool/result`、
/// `turn/complete`（含耗时）、`turn/aborted`（含原因）、`token/usage`、`session/compacted`。
fn parse_rollout_line(line: &str, base_seq: usize, turn: &mut String, events: &mut Vec<Value>) {
    let push = |events: &mut Vec<Value>, kind: &str, time: &str, data: Value| {
        let seq = base_seq + events.len();
        events.push(json!({ "type": kind, "seq": seq, "time": time, "data": data }));
    };
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let payload = &event["payload"];
    let time = event.get("timestamp").and_then(Value::as_str).unwrap_or_default();
    match (event["type"].as_str(), payload["type"].as_str()) {
        (Some("turn_context"), _) | (Some("event_msg"), Some("task_started")) => {
            if let Some(id) = payload["turn_id"].as_str().filter(|id| *id != turn.as_str()) {
                *turn = id.to_string();
                push(events, "turn/start", time, json!({ "turn": turn }));
            }
        }
        (Some("response_item"), Some("message")) => {
            let role = payload["role"].as_str().unwrap_or_default();
            if role != "user" && role != "assistant" {
                return;
            }
            let text = content_text(&payload["content"]);
            if text.trim().is_empty() {
                return;
            }
            let mut data = json!({ "turn": turn, "id": payload["id"].as_str().unwrap_or_default(), "text": truncate(&text, MAX_TEXT) });
            if role == "assistant" {
                data["phase"] = payload.get("phase").cloned().unwrap_or(Value::Null);
            }
            push(events, if role == "user" { "user/message" } else { "assistant/message" }, time, data);
        }
        (Some("response_item"), Some(kind @ ("function_call" | "custom_tool_call"))) => {
            let input = if kind == "function_call" { &payload["arguments"] } else { &payload["input"] };
            let input = input.as_str().map(str::to_string).unwrap_or_else(|| input.to_string());
            push(events, "tool/call", time, json!({
                "turn": turn, "name": payload["name"].as_str().unwrap_or_default(),
                "callId": payload["call_id"].as_str().unwrap_or_default(), "input": truncate(&input, MAX_TEXT),
            }));
        }
        (Some("response_item"), Some("function_call_output" | "custom_tool_call_output")) => {
            push(events, "tool/result", time, json!({
                "turn": turn, "callId": payload["call_id"].as_str().unwrap_or_default(),
                "output": truncate(&output_text(&payload["output"]), MAX_TEXT),
            }));
        }
        (Some("event_msg"), Some("task_complete")) => {
            push(events, "turn/complete", time, json!({
                "turn": payload["turn_id"].as_str().unwrap_or(turn.as_str()),
                "durationMs": payload.get("duration_ms").cloned().unwrap_or(Value::Null),
                "lastMessage": truncate(payload["last_agent_message"].as_str().unwrap_or_default(), MAX_TEXT),
            }));
        }
        (Some("event_msg"), Some("turn_aborted")) => {
            push(events, "turn/aborted", time, json!({
                "turn": payload["turn_id"].as_str().unwrap_or(turn.as_str()),
                "reason": payload.get("reason").cloned().unwrap_or(Value::Null),
            }));
        }
        (Some("event_msg"), Some("token_count")) => {
            if let Some(info) = payload.get("info").filter(|info| !info.is_null()) {
                push(events, "token/usage", time, json!({
                    "turn": turn,
                    "total": info.get("total_token_usage").cloned().unwrap_or(Value::Null),
                    "last": info.get("last_token_usage").cloned().unwrap_or(Value::Null),
                    "contextWindow": info.get("model_context_window").cloned().unwrap_or(Value::Null),
                }));
            }
        }
        (Some("compacted"), _) | (Some("event_msg"), Some("context_compacted")) => {
            push(events, "session/compacted", time, json!({ "turn": turn }));
        }
        (Some("response_item"), Some("reasoning")) => {
            let summary = payload["summary"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n\n");
            if !summary.trim().is_empty() {
                push(events, "assistant/reasoning", time, json!({ "turn": turn, "text": truncate(&summary, MAX_TEXT) }));
            }
        }
        _ => {}
    }
}

mod rollout_cache;
use rollout_cache::cached_rollout_events;

/// 线程 rollout 路径缓存：(home, thread_id) → (db_path, db+wal 文件指纹, rollout_path)。
/// 仅在数据库主文件与 WAL 文件指纹未变且 rollout 仍存在时跳过打开 SQLite。
const ROLLOUT_PATH_CACHE_LIMIT: usize = 256;
type FileStamp = Option<(Option<std::time::SystemTime>, u64)>;
type DbStamp = (FileStamp, FileStamp);
type CachedRolloutPath = (PathBuf, DbStamp, PathBuf);
static ROLLOUT_PATH_CACHE: std::sync::LazyLock<
    std::sync::Mutex<(
        std::collections::HashMap<(PathBuf, String), CachedRolloutPath>,
        std::collections::VecDeque<(PathBuf, String)>,
    )>,
> = std::sync::LazyLock::new(Default::default);

fn file_stamp(path: &Path) -> FileStamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

fn db_file_stamp(db_path: &Path) -> DbStamp {
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    (file_stamp(db_path), file_stamp(Path::new(&wal)))
}

fn rollout_path_for_thread(home: &Path, id: &str) -> anyhow::Result<PathBuf> {
    let key = (home.to_path_buf(), id.to_string());
    {
        let cache = ROLLOUT_PATH_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((db_path, cached_stamp, rollout_path)) = cache.0.get(&key)
            && db_file_stamp(db_path) == *cached_stamp
            && rollout_path.is_file()
        {
            return Ok(rollout_path.clone());
        }
    }
    let (db_path, connection, _) = open_thread_db_with_path(home)?;
    let rollout: Option<String> = connection
        .query_row("SELECT rollout_path FROM threads WHERE id = ?1", [id], |row| row.get(0))
        .map_err(|_| anyhow::anyhow!("没有找到会话 {id}"))?;
    let rollout = rollout
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .with_context(|| format!("会话 {id} 没有 rollout 文件"))?;
    let stamp = db_file_stamp(&db_path);
    let mut cache = ROLLOUT_PATH_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (map, order) = &mut *cache;
    if map.insert(key.clone(), (db_path, stamp, rollout.clone())).is_none() {
        order.push_back(key);
    }
    while order.len() > ROLLOUT_PATH_CACHE_LIMIT {
        if let Some(oldest) = order.pop_front() {
            map.remove(&oldest);
        }
    }
    Ok(rollout)
}

fn clone_event(event: &Value) -> Value {
    #[cfg(test)]
    TEST_EVENT_CLONES.with(|count| count.set(count.get() + 1));
    event.clone()
}

fn session_events(home: &Path, id: &str) -> anyhow::Result<(Value, std::sync::Arc<Vec<Value>>)> {
    let (session, rollout) = find_thread(home, id)?;
    let rollout = rollout.with_context(|| format!("会话 {id} 没有 rollout 文件"))?;
    let events = cached_rollout_events(&rollout)?;
    Ok((session, events))
}

fn session_events_only(home: &Path, id: &str) -> anyhow::Result<std::sync::Arc<Vec<Value>>> {
    let rollout = rollout_path_for_thread(home, id)?;
    cached_rollout_events(&rollout)
}

/// 事件里可供文本检索的内容。
fn event_text(event: &Value) -> String {
    let data = &event["data"];
    ["text", "input", "output", "name"]
        .iter()
        .filter_map(|key| data.get(*key).and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

fn type_filter(params: &Value) -> Option<Vec<String>> {
    match params.get("types") {
        Some(Value::String(kind)) => Some(vec![kind.clone()]),
        Some(Value::Array(kinds)) => Some(kinds.iter().filter_map(Value::as_str).map(str::to_string).collect()),
        _ => None,
    }
}

fn matches_types(event: &Value, types: &Option<Vec<String>>) -> bool {
    types.as_ref().is_none_or(|types| types.iter().any(|kind| event["type"].as_str() == Some(kind.as_str())))
}

/// 轻量事件：长文本只留前 200 字，供列表浏览。
fn lightweight(mut event: Value) -> Value {
    if let Some(data) = event.get_mut("data").and_then(Value::as_object_mut) {
        for key in ["text", "input", "output"] {
            if let Some(text) = data.get(key).and_then(Value::as_str) {
                let short = truncate(text, 200);
                data.insert(key.to_string(), json!(short));
            }
        }
    }
    event
}

fn page(params: &Value, default_limit: usize) -> (usize, usize) {
    let limit = params.get("limit").and_then(Value::as_u64).map(|limit| limit as usize).unwrap_or(default_limit).clamp(1, MAX_PAGE);
    let offset = params
        .get("cursor")
        .and_then(|cursor| cursor.as_str().and_then(|text| text.parse().ok()).or_else(|| cursor.as_u64()))
        .or_else(|| params.get("offset").and_then(Value::as_u64))
        .unwrap_or(0) as usize;
    (offset, limit)
}

fn lowercase_contains(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// 按方法名分派，方法与参数形状对齐会话查询服务：
/// - `listSessions({ archived?, limit?, offset? })` → 会话数组（新到旧）
/// - `filterSessions({ id?, cwd?, archived?, createdAfter?, createdBefore?, limit? })` → 会话数组
/// - `readSession(id)` → `{ session, events }`
/// - `readTitle(id)` → 标题字符串
/// - `listEvents(id, { types?, offset?, limit?, fromEnd? })` → 轻量事件数组
/// - `filterEvents(id, { types?, text?, limit? })` → 事件数组
/// - `readEvent({ sessionId, seq, before?, after? })` → 以 seq 为中心的事件窗口
/// - `readEventsSince({ sessionId, seq, limit? })` → seq 及之后的完整事件（订阅会话用）
/// - `searchSessions({ query, limit?, cursor? })` → `{ items, nextCursor }`
/// - `searchEvents({ query, sessionId?, types?, limit?, cursor? })` → `{ items: [{ sessionId, event }], nextCursor }`
pub fn call(home: &Path, method: &str, params: &Value) -> anyhow::Result<Value> {
    let id_param = || -> anyhow::Result<String> {
        params
            .as_str()
            .or_else(|| params.get("id").and_then(Value::as_str))
            .or_else(|| params.get("sessionId").and_then(Value::as_str))
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .context("缺少会话 id")
    };
    let options = params.get("options").cloned().unwrap_or_else(|| params.clone());
    Ok(match method {
        "listSessions" => list_sessions(home, &options)?["sessions"].take(),
        "filterSessions" => filter_sessions(home, &options)?,
        "readSession" => {
            let (session, events) = session_events(home, &id_param()?)?;
            json!({ "session": session, "events": events.as_ref() })
        }
        "readTitle" => {
            let id = id_param()?;
            let mut title = get_session(home, &id)?["title"].take();
            let mut names = THREAD_NAMES.get_or_init(Default::default).lock()
                .map_err(|_| anyhow::anyhow!("会话名称缓存不可用"))?;
            if let Some(name) = names.names(&home.join("session_index.jsonl")).get(&id) {
                title = Value::String(name.clone());
            }
            title
        }
        "listEvents" => {
            let types = type_filter(&options);
            let (offset, limit) = page(&options, 100);
            let from_end = options.get("fromEnd").and_then(Value::as_bool).unwrap_or(false);
            let path = rollout_path_for_thread(home, &id_param()?)?;
            let (first, events) = if from_end && types.is_none() && offset == 0 && limit == 1 {
                (0, rollout_cache::cached_rollout_tail(&path)?)
            } else if !from_end && types.is_none() {
                // 预热发现新事件时会按绝对偏移往前回补。按类型筛选后的偏移不再等于 seq。
                rollout_cache::cached_rollout_window(&path, offset)?
            } else {
                (0, cached_rollout_events(&path)?)
            };
            let matched = events.iter().filter(|event| matches_types(event, &types));
            let light = |event: &Value| lightweight(clone_event(event));
            if from_end {
                // watcher 只要末尾一条，不用在每次注入时收集整份会话的事件引用。
                let mut page: Vec<_> = matched.rev().skip(offset).take(limit).map(light).collect();
                page.reverse();
                Value::Array(page)
            } else {
                Value::Array(matched.skip(offset - first).take(limit).map(light).collect())
            }
        }
        "filterEvents" => {
            let events = session_events_only(home, &id_param()?)?;
            let types = type_filter(&options);
            let text = options.get("text").and_then(Value::as_str).filter(|text| !text.is_empty());
            let limit = options.get("limit").and_then(Value::as_u64).unwrap_or(MAX_PAGE as u64) as usize;
            Value::Array(
                events
                    .iter()
                    .filter(|event| matches_types(event, &types))
                    .filter(|event| text.is_none_or(|text| lowercase_contains(&event_text(event), text)))
                    .take(limit)
                    .map(clone_event)
                    .collect(),
            )
        }
        "readEventsSince" => {
            let seq = options.get("seq").and_then(Value::as_u64).unwrap_or(0) as usize;
            let path = rollout_path_for_thread(home, &id_param()?)?;
            let (first, events) = rollout_cache::cached_rollout_window(&path, seq)?;
            let limit = options.get("limit").and_then(Value::as_u64).unwrap_or(MAX_PAGE as u64).min(MAX_PAGE as u64) as usize;
            let slice = events.get(seq - first..).unwrap_or(&[]);
            Value::Array(slice.iter().take(limit).map(clone_event).collect())
        }
        "readEvent" => {
            let events = session_events_only(home, &id_param()?)?;
            let seq = options.get("seq").and_then(Value::as_u64).context("缺少 seq")? as usize;
            let before = options.get("before").and_then(Value::as_u64).unwrap_or(0).min(50) as usize;
            let after = options.get("after").and_then(Value::as_u64).unwrap_or(0).min(50) as usize;
            if seq >= events.len() {
                anyhow::bail!("会话里没有 seq {seq}");
            }
            let start = seq.saturating_sub(before);
            let end = (seq + after + 1).min(events.len());
            Value::Array(events[start..end].iter().map(clone_event).collect())
        }
        "searchSessions" => {
            let query = options.get("query").and_then(Value::as_str).unwrap_or_default();
            let (offset, limit) = page(&options, 20);
            let found = list_sessions(home, &json!({ "search": query, "archived": options.get("archived"), "limit": limit, "offset": offset }))?;
            let total = found["total"].as_u64().unwrap_or(0) as usize;
            let next = (offset + limit < total).then(|| (offset + limit).to_string());
            json!({ "items": found["sessions"], "nextCursor": next })
        }
        "searchEvents" => {
            let query = options.get("query").and_then(Value::as_str).filter(|text| !text.is_empty()).context("缺少 query")?;
            let types = type_filter(&options);
            let (offset, limit) = page(&options, 20);
            // 不给 sessionId 时按新到旧扫全部会话（archived: true 时扫归档的），找够一页就停；解析结果有缓存。
            let sessions = match options.get("sessionId").and_then(Value::as_str) {
                Some(id) => vec![id.to_string()],
                None => all_session_ids(home, options.get("archived").and_then(Value::as_bool).unwrap_or(false))?
            };
            let mut matches = Vec::new();
            for id in sessions {
                let Ok(events) = session_events_only(home, &id) else {
                    continue;
                };
                for event in events.iter() {
                    if matches_types(event, &types) && lowercase_contains(&event_text(event), query) {
                        matches.push(json!({ "sessionId": id, "event": lightweight(clone_event(event)) }));
                    }
                }
                if matches.len() > offset + limit {
                    break;
                }
            }
            let next = (matches.len() > offset + limit).then(|| (offset + limit).to_string());
            json!({ "items": matches.into_iter().skip(offset).take(limit).collect::<Vec<_>>(), "nextCursor": next })
        }
        other => anyhow::bail!("会话查询没有方法 {other}"),
    })
}

/// 全部会话 id（新到旧），不受单页上限限制。
fn all_session_ids(home: &Path, archived: bool) -> anyhow::Result<Vec<String>> {
    let (connection, columns) = thread_db(home)?;
    let has = |column: &str| columns.iter().any(|existing| existing == column);
    let filter = if has("archived") {
        if archived { " WHERE archived != 0" } else { " WHERE (archived = 0 OR archived IS NULL)" }
    } else {
        ""
    };
    let order = if has("updated_at") { " ORDER BY updated_at DESC" } else { "" };
    let mut statement = connection.prepare(&format!("SELECT id FROM threads{filter}{order}"))?;
    let ids = statement.query_map([], |row| row.get::<_, String>(0))?.filter_map(Result::ok).collect();
    Ok(ids)
}

/// 桥接路由 `/extensions/history`：`{ method, params }`。
pub fn route(payload: &Value) -> anyhow::Result<Value> {
    route_at(&crate::codex_sqlite::default_codex_home_dir(), payload)
}

pub fn route_at(home: &Path, payload: &Value) -> anyhow::Result<Value> {
    let method = payload.get("method").and_then(Value::as_str).context("缺少方法名")?;
    let result = call(home, method, payload.get("params").unwrap_or(&Value::Null))?;
    Ok(json!({ "status": "ok", "result": result }))
}

#[cfg(test)]
mod performance_tests {
    use super::*;
    use std::io::Write;

    /// 同一份长会话，先预热再逐条落盘，每条后立即按序号取增量，包含真实线程表查询。
    #[test]
    #[ignore = "manual history append latency measurement"]
    fn history_append_latency() {
        let home = tempfile::tempdir().unwrap();
        let rollout = home.path().join("long.jsonl");
        let db = Connection::open(home.path().join("state_5.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, updated_at INTEGER, archived INTEGER);").unwrap();
        db.execute("INSERT INTO threads VALUES ('bench', ?1, 1, 0)", [rollout.to_str().unwrap()]).unwrap();
        let record = json!({
            "type": "response_item",
            "payload": {"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "fixture ".repeat(96)}]}
        }).to_string() + "\n";
        const INITIAL: usize = 12_000;
        std::fs::write(&rollout, record.repeat(INITIAL)).unwrap();
        let poll = |seq: usize| {
            let reply = route_at(home.path(), &json!({
                "method": "readEventsSince", "params": {"sessionId": "bench", "seq": seq, "limit": 200}
            })).unwrap();
            assert_eq!(reply["result"].as_array().unwrap().len(), 1);
            assert_eq!(reply["result"][0]["seq"], seq);
        };
        let start = std::time::Instant::now();
        poll(INITIAL - 1);
        let cold = start.elapsed();
        let mut file = std::fs::OpenOptions::new().append(true).open(&rollout).unwrap();
        let mut durations = Vec::new();
        for n in 0..40 {
            file.write_all(record.as_bytes()).unwrap();
            let start = std::time::Instant::now();
            poll(INITIAL + n);
            durations.push(start.elapsed());
        }
        durations.sort();
        eprintln!("history append: initial_bytes={} cold_us={} median_us={} p95_us={} max_us={}",
            record.len() * INITIAL, cold.as_micros(), durations[19].as_micros(),
            durations[37].as_micros(), durations[39].as_micros());
    }

    #[test]
    fn read_events_since_avoids_reopening_db_and_cloning_all_events_on_idle_polls() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let rollout = home.join("rollout-long.jsonl");
        let mut lines = Vec::new();
        for index in 0..500 {
            lines.push(
                json!({
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "id": format!("u-{index}"),
                        "content": [{"type": "input_text", "text": format!("msg-{index}")}]
                    }
                })
                .to_string(),
            );
        }
        std::fs::write(&rollout, lines.join("\n") + "\n").unwrap();
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT, cwd TEXT, model TEXT, created_at INTEGER, updated_at INTEGER, archived INTEGER, first_user_message TEXT);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES ('t-long', ?1, '长会话', '/work', 'gpt', 1, 10, 0, 'hi')",
            [rollout.to_string_lossy().to_string()],
        )
        .unwrap();

        // 首轮读取末尾 1 条建立缓存。
        let tail = call(home, "listEvents", &json!({"id": "t-long", "options": {"fromEnd": true, "limit": 1}})).unwrap();
        assert_eq!(tail.as_array().unwrap().len(), 1);
        let next_seq = tail[0]["seq"].as_u64().unwrap() + 1;
        assert_eq!(next_seq, 500);

        TEST_THREAD_DB_OPENS.with(|c| c.set(0));
        TEST_EVENT_CLONES.with(|c| c.set(0));

        // 连续空轮询 readEventsSince 不应反复打开 SQLite，也不应深拷贝整会话事件。
        for _ in 0..5 {
            let empty = call(home, "readEventsSince", &json!({"sessionId": "t-long", "seq": next_seq, "limit": 200})).unwrap();
            assert_eq!(empty.as_array().unwrap().len(), 0);
        }
        assert_eq!(
            TEST_THREAD_DB_OPENS.with(|c| c.get()),
            0,
            "rollout 路径已缓存且数据库未变更时，readEventsSince 不应重复打开 SQLite"
        );
        assert_eq!(
            TEST_EVENT_CLONES.with(|c| c.get()),
            0,
            "无新增事件时不应整表深拷贝 cached_rollout_events"
        );

        // 追加一条新事件后，应仅拷贝新增的 1 条事件并返回。
        let mut file = std::fs::OpenOptions::new().append(true).open(&rollout).unwrap();
        writeln!(
            file,
            "{}",
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "id": "a-new",
                    "content": [{"type": "output_text", "text": "done"}]
                }
            })
        )
        .unwrap();
        drop(file);

        let delta = call(home, "readEventsSince", &json!({"sessionId": "t-long", "seq": next_seq, "limit": 200})).unwrap();
        assert_eq!(delta.as_array().unwrap().len(), 1);
        assert_eq!(delta[0]["data"]["text"], "done");
        assert_eq!(
            TEST_EVENT_CLONES.with(|c| c.get()),
            1,
            "仅应克隆返回给调用方的新增 1 条事件"
        );
        let page = call(home, "listEvents", &json!({"id":"t-long","options":{"offset":468,"limit":32}})).unwrap();
        assert_eq!(page[0]["seq"], 468);
        assert_eq!(page[31]["seq"], 499);
        // 早于已缓存尾部的请求不得丢失历史，类型过滤发生在分页之前。
        let filtered = call(home, "listEvents", &json!({
            "id":"t-long","options":{"types":["user/message"],"fromEnd":true,"offset":499,"limit":1}
        })).unwrap();
        assert_eq!(filtered[0]["seq"], 0);
        let earlier = call(home, "readEventsSince", &json!({"sessionId": "t-long", "seq": 1, "limit": 3})).unwrap();
        assert_eq!(earlier[0]["data"]["text"], "msg-1");
        assert_eq!(earlier[2]["seq"], 3);
        let first = call(home, "listEvents", &json!({"id": "t-long", "options": {"limit": 1}})).unwrap();
        assert_eq!(first[0]["seq"], 0);
    }
}
