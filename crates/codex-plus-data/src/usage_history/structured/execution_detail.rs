//! 从工具列表快照定位单个调用，按需回读正文，不在索引内保留正文或图片。
use super::executions::{Item, MAX_CALL_ID_BYTES, Observation};
use super::{MAX_LINE, Snapshot, homes, log_file, read_usage_permissions};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Local};
use codex_plus_core::codex_sqlite::opened_file_identity;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

// 留出回调表达式和 CDP 命令包装；正文按实际双层 JSON 转义长度计量。
const RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const ARCHIVE_READ_BYTES: u64 = 256 * 1024 * 1024;
const DETAIL_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Copy)]
pub(super) struct Position {
    start: u64,
    end: u64,
}

impl Position {
    pub(super) fn at_end(end: u64, length: usize) -> Option<Self> {
        end.checked_sub(length as u64)
            .map(|start| Self { start, end })
    }
}

#[derive(Clone)]
pub(super) struct Receipt {
    pub(super) at: i64,
    pub(super) position: Position,
    pub(super) poll_id: Option<Box<str>>,
}

#[derive(Clone)]
pub(super) struct Positions {
    call: Position,
    outputs: Vec<Receipt>,
    poll_id_bytes: usize,
    pub(super) truncated: bool,
}

impl Positions {
    pub(super) fn new(call: Position) -> Self {
        Self {
            call,
            outputs: Vec::new(),
            poll_id_bytes: 0,
            truncated: false,
        }
    }

    pub(super) fn push(&mut self, receipt: Receipt) {
        self.poll_id_bytes += receipt.poll_id.as_ref().map_or(0, |id| id.len());
        if self.outputs.is_empty() {
            self.outputs.reserve_exact(1);
        }
        self.outputs.push(receipt);
    }

    pub(super) fn heap_bytes(&self) -> usize {
        size_of::<Self>() + self.outputs.capacity() * size_of::<Receipt>() + self.poll_id_bytes
    }
}

pub(super) struct Source {
    pub(super) calls: Range<usize>,
    pub(super) path: PathBuf,
    pub(super) stamp: (u64, Option<SystemTime>, Option<(u64, u64)>),
    pub(super) header: Position,
    pub(super) committed_end: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request<'a> {
    session_id: &'a str,
    id: &'a str,
    revision: i64,
}

fn permission_error(settings: &Path) -> Option<Value> {
    match read_usage_permissions(settings) {
        Ok(p) if p.usage_history_enabled && p.usage_execution_detail_enabled => None,
        Ok(p) if p.usage_history_enabled => Some(json!({
            "status":"unavailable","enabled":false,"permission":"execution-detail",
            "message":"请在「设置 → 拓展权限」开启「工具调用原文与图片」",
        })),
        Ok(_) => Some(json!({
            "status":"unavailable","enabled":false,"permission":"history",
            "message":"请在「设置 → 拓展权限」开启「本机用量历史」",
        })),
        Err(error) => Some(unavailable(error)),
    }
}

fn unavailable(error: impl std::fmt::Display) -> Value {
    json!({"status":"unavailable","message":error.to_string()})
}

pub(in crate::usage_history) fn query(home: &Path, settings: &Path, raw: &Value) -> Value {
    if let Some(error) = permission_error(settings) {
        return error;
    }
    let result = (|| -> Result<Value> {
        let request = Request::deserialize(raw).context("工具详情请求无效")?;
        let session =
            super::super::normalize_session_id(request.session_id).context("会话 ID 无效")?;
        ensure!(
            (1..=MAX_CALL_ID_BYTES).contains(&request.id.len()) && request.revision >= 0,
            "工具调用 ID 或版本无效"
        );
        let snapshot = {
            let caches = homes()
                .lock()
                .map_err(|_| anyhow::anyhow!("用量缓存已不可用"))?;
            let cache = caches
                .get(&(home.to_owned(), false))
                .context("请先读取工具列表")?;
            let mut cache = cache
                .lock()
                .map_err(|_| anyhow::anyhow!("用量缓存已不可用"))?;
            ensure!(cache.settings_path == settings, "用量快照已不可用");
            cache.touched = Instant::now();
            cache.snapshot.clone()
        };
        from_snapshot(home, &snapshot, &session, &request)
    })();
    // 原文回读可能跨过开关撤回；不能只依赖进入路由时的许可。
    if let Some(error) = permission_error(settings) {
        return error;
    }
    result.unwrap_or_else(unavailable)
}

fn from_snapshot(
    home: &Path,
    snapshot: &Snapshot,
    session: &str,
    request: &Request<'_>,
) -> Result<Value> {
    let revision = snapshot.updated_at;
    if request.revision != revision {
        return Ok(json!({"status":"stale","revision":revision}));
    }
    let now = Local::now().timestamp_millis();
    let mut matches = snapshot
        .execution_calls
        .iter()
        .enumerate()
        .filter(|(_, row)| row.session == session && row.id == request.id);
    let Some((index, call)) = matches.next() else {
        return Ok(json!({"status":"not_found","revision":revision}));
    };
    if matches.next().is_some() {
        return Ok(
            json!({"status":"unavailable","revision":revision,"reason":"identity-conflict"}),
        );
    }
    if !recent(call.at, now) {
        return Ok(json!({"status":"not_found","revision":revision,"reason":"outside-retention"}));
    }
    let Some((positions, source)) = call.positions.as_deref().zip(
        snapshot
            .execution_sources
            .iter()
            .find(|source| source.calls.contains(&index)),
    ) else {
        return Ok(json!({"status":"not_found","revision":revision,"reason":"not-indexed"}));
    };
    let detail = read(home, source, call, positions, now)?;
    if !recent(call.at, Local::now().timestamp_millis()) {
        return Ok(json!({"status":"not_found","revision":revision,"reason":"outside-retention"}));
    }
    Ok(json!({
        "status":if detail["partial"] == true {"partial"} else {"ok"},
        "revision":revision,
        "detail":detail,
    }))
}

fn recent(at: i64, now: i64) -> bool {
    at <= now && at > now - DETAIL_MS
}

impl Source {
    fn open(&self, home: &Path, compressed: bool) -> Result<File> {
        ensure!(
            (self.path.starts_with(home.join("sessions"))
                || self.path.starts_with(home.join("archived_sessions")))
                && log_file(&self.path)
                && fs::canonicalize(&self.path)? == self.path
                && fs::symlink_metadata(&self.path)?.is_file(),
            "工具详情的会话文件已改变"
        );
        let file = File::open(&self.path)?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file()
                && Some(opened_file_identity(&file)?) == self.stamp.2
                && metadata.len() >= self.stamp.0
                && if compressed || metadata.len() == self.stamp.0 {
                    metadata.len() == self.stamp.0 && metadata.modified().ok() == self.stamp.1
                } else {
                    metadata.len() >= self.committed_end
                },
            "工具详情的会话文件已改变"
        );
        Ok(file)
    }
}

enum Reader {
    Plain(File),
    Archive {
        stream: zstd::stream::read::Decoder<'static, io::BufReader<File>>,
        offset: u64,
    },
}

impl Reader {
    fn row(&mut self, position: Position, committed_end: u64) -> Result<Vec<u8>> {
        let length = position
            .end
            .checked_sub(position.start)
            .context("工具详情位置无效")?;
        ensure!(
            length > 0 && length <= MAX_LINE as u64 && position.end <= committed_end,
            "工具详情不在已读取的会话范围内"
        );
        let mut bytes = vec![0; length as usize];
        match self {
            Reader::Plain(file) => {
                file.seek(SeekFrom::Start(position.start))?;
                file.read_exact(&mut bytes)?;
            }
            Reader::Archive { stream, offset } => {
                ensure!(position.end <= ARCHIVE_READ_BYTES, "工具详情超过单次归档解压范围");
                let skip = position
                    .start
                    .checked_sub(*offset)
                    .context("工具详情位置无效")?;
                ensure!(
                    io::copy(&mut stream.by_ref().take(skip), &mut io::sink())? == skip,
                    "归档会话未包含已读取位置"
                );
                stream.read_exact(&mut bytes)?;
                *offset = position.end;
            }
        }
        Ok(bytes)
    }
}

#[derive(Deserialize)]
struct Row<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    timestamp: Option<&'a str>,
    #[serde(borrow)]
    payload: &'a RawValue,
}

impl<'a> Row<'a> {
    fn item(&self, at: i64) -> Result<Item<'a>> {
        ensure!(
            self.kind == "response_item"
                && self
                    .timestamp
                    .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
                    .is_some_and(|time| time.timestamp_millis() == at),
            "工具详情的记录位置已改变"
        );
        Ok(serde_json::from_str(self.payload.get())?)
    }
}

#[derive(Default)]
struct WireBytes(usize);

impl Write for WireBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len() + bytes.iter().filter(|b| matches!(b, b'"' | b'\\')).count();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn read(
    home: &Path,
    source: &Source,
    call: &Observation,
    positions: &Positions,
    now: i64,
) -> Result<Value> {
    let compressed = source.path.extension().is_some_and(|ext| ext == "zst");
    let file = source.open(home, compressed)?;
    let mut reader = if compressed {
        Reader::Archive {
            stream: zstd::stream::read::Decoder::new(file)?,
            offset: 0,
        }
    } else {
        Reader::Plain(file)
    };
    ensure!(
        source.header.end <= positions.call.start,
        "工具调用在会话头之前"
    );
    let header_bytes = reader.row(source.header, source.committed_end)?;
    let header: Row<'_> = serde_json::from_slice(&header_bytes)?;
    let identity: Value = serde_json::from_str(header.payload.get())?;
    ensure!(
        header.kind == "session_meta"
            && identity["id"]
                .as_str()
                .and_then(super::super::normalize_session_id)
                .or_else(|| identity["session_id"]
                    .as_str()
                    .and_then(super::super::normalize_session_id))
                .as_deref()
                == Some(&call.session),
        "工具详情的会话 ID 已改变"
    );
    let call_bytes = reader.row(positions.call, source.committed_end)?;
    let row: Row<'_> = serde_json::from_slice(&call_bytes)?;
    ensure!(call.matches_call(&row.item(call.at)?), "工具调用记录已改变");
    let mut item: serde_json::Map<String, Value> = serde_json::from_str(row.payload.get())?;
    let input = match item
        .remove("arguments")
        .or_else(|| item.remove("input"))
        .or_else(|| item.remove("action"))
    {
        Some(Value::String(text)) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
        Some(value) => value,
        None => Value::Null,
    };
    let mut used = WireBytes::default();
    serde_json::to_writer(&mut used, &input)?;
    ensure!(used.0 <= RESPONSE_BYTES, "工具输入超过桥接传输容量");
    let mut output = Vec::new();
    let mut partial = positions.truncated || !call.completed();
    let mut min_start = positions.call.end;
    for receipt in &positions.outputs {
        if !recent(receipt.at, now) || compressed && receipt.position.end > ARCHIVE_READ_BYTES {
            partial = true;
            break;
        }
        ensure!(receipt.position.start >= min_start, "工具回执位置已改变");
        let output_bytes = reader.row(receipt.position, source.committed_end)?;
        min_start = receipt.position.end;
        let row: Row<'_> = serde_json::from_slice(&output_bytes)?;
        let item = row.item(receipt.at)?;
        ensure!(
            item.is_output()
                && item.call_id() == Some(receipt.poll_id.as_deref().unwrap_or(&call.id)),
            "工具调用回执已改变"
        );
        let mut item: serde_json::Map<String, Value> = serde_json::from_str(row.payload.get())?;
        let value = item
            .remove("output")
            .or_else(|| item.remove("error"))
            .unwrap_or(Value::Null);
        let mut bytes = WireBytes(1); // 数组逗号
        serde_json::to_writer(&mut bytes, &value)?;
        if used.0 + bytes.0 > RESPONSE_BYTES {
            partial = true;
            break;
        }
        used.0 += bytes.0;
        output.push(value);
    }
    source.open(home, compressed)?;
    partial |= output.is_empty();
    Ok(json!({
        "input":input,
        "output":output,
        "durationMs":(!partial).then(|| call.confirmed_duration()).flatten(),
        "partial":partial,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::executions::LIST_MS;
    use codex_plus_core::bridge::CDP_MAX_MESSAGE_BYTES;
    use super::super::{FileState, Index, executions, index_budget};
    use super::*;

    const SESSION: &str = "00000000-0000-4000-8000-000000000001";
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVQI12P4z8AAAAMBAQAYLUxZAAAAAElFTkSuQmCC";

    fn envelope(kind: &str, at: i64, item: Value) -> Value {
        json!({
            "type":kind,
            "timestamp":DateTime::from_timestamp_millis(at).unwrap().to_rfc3339(),
            "payload":item
        })
    }

    fn fixture(
        compressed: bool,
        at: i64,
        items: &[(i64, Value)],
    ) -> Result<(tempfile::TempDir, PathBuf, PathBuf)> {
        let root = tempfile::tempdir()?;
        let home = root.path().canonicalize()?;
        let archive = if compressed {
            "archived_sessions"
        } else {
            "sessions"
        };
        fs::create_dir(home.join(archive))?;
        let path = home.join(archive).join(if compressed {
            "rollout-detail.jsonl.zst"
        } else {
            "rollout-detail.jsonl"
        });
        let file = File::create(&path)?;
        let mut writer: Box<dyn Write> = if compressed {
            Box::new(zstd::stream::write::Encoder::new(file, 1)?.auto_finish())
        } else {
            Box::new(io::BufWriter::new(file))
        };
        writeln!(
            writer,
            "{}",
            envelope("session_meta", at, json!({"id":SESSION}))
        )?;
        for (offset, value) in items {
            writeln!(
                writer,
                "{}",
                envelope("response_item", at + offset, value.clone())
            )?;
        }
        writer.flush()?;
        drop(writer);
        Ok((root, home, path.canonicalize()?))
    }

    #[test]
    fn snapshot_reads_original_tool_content_without_retaining_it_or_mixing_calls() -> Result<()> {
        let at = Local::now().timestamp_millis() - 1000;
        let data_url = format!("data:image/png;base64,{PNG}");
        for compressed in [false, true] {
            let (_root, home, _) = fixture(
                compressed,
                at,
                &[
                    (
                        1,
                        json!({"type":"function_call","call_id":"image","name":"view_image",
                    "arguments":"{\"path\":\"fixture-only.png\"}"}),
                    ),
                    (
                        2,
                        json!({"type":"function_call","call_id":"other","name":"read_file",
                    "arguments":"unrelated-input"}),
                    ),
                    (
                        3,
                        json!({"type":"function_call_output","call_id":"other","output":"unrelated-output"}),
                    ),
                    (
                        4,
                        json!({"type":"function_call_output","call_id":"image","output":{
                            "content":[{"type":"input_image","image_url":data_url},
                                {"type":"image","mimeType":"image/png","data":PNG}]
                        }}),
                    ),
                ],
            )?;
            let mut index = Index::default();
            let mut snapshot = index.update_with_request_log(&home, &home.join("requests.jsonl"));
            let list = executions::ExecutionQuery::parse(&json!({"startAt":at,"endAt":at+5}))?
                .read_page(&snapshot, false, at + 6);
            assert_eq!(list["items"].as_array().unwrap().len(), 2);
            assert!(!list.to_string().contains("fixture-only.png"));
            assert!(!list.to_string().contains(PNG));
            let mut request = Request {
                session_id: SESSION,
                id: "image",
                revision: list["revision"].as_i64().unwrap(),
            };
            let detail = from_snapshot(&home, &snapshot, SESSION, &request)?;
            assert_eq!(detail["status"], "ok", "{detail}");
            assert_eq!(
                detail["detail"]["input"],
                json!({"path":"fixture-only.png"})
            );
            assert_eq!(detail["detail"]["durationMs"], 3);
            assert_eq!(
                detail["detail"]["output"][0]["content"][0]["image_url"],
                data_url
            );
            assert_eq!(detail["detail"]["output"][0]["content"][1]["data"], PNG);
            assert!(!detail.to_string().contains("unrelated-"));

            request.revision -= 1;
            let stale = from_snapshot(&home, &snapshot, SESSION, &request)?;
            assert_eq!(stale["status"], "stale");
            assert!(stale.get("detail").is_none());
            request.revision += 1;
            let duplicate = snapshot
                .execution_calls
                .iter()
                .find(|row| row.id == "image")
                .unwrap()
                .clone();
            snapshot.execution_calls.push(duplicate);
            assert_eq!(
                from_snapshot(&home, &snapshot, SESSION, &request)?["reason"],
                "identity-conflict"
            );
            assert_eq!(
                from_snapshot(&home, &snapshot, "other-session", &request)?["status"],
                "not_found"
            );
        }
        Ok(())
    }

    #[test]
    fn background_detail_matches_output_chunks_without_exposing_other_polls() -> Result<()> {
        let at = Local::now().timestamp_millis() - 1000;
        let (_root, home, _) = fixture(
            false,
            at,
            &[
                (
                    1,
                    json!({"type":"function_call","call_id":"cmd","name":"functions.exec_command",
                "arguments":{"cmd":"synthetic-command"}}),
                ),
                (
                    2,
                    json!({"type":"function_call_output","call_id":"cmd",
                "output":"Process running with session ID 12\nOutput:\nfirst"}),
                ),
                (
                    3,
                    json!({"type":"function_call","call_id":"continuation","name":"functions.write_stdin",
                "arguments":{"session_id":12}}),
                ),
                (
                    4,
                    json!({"type":"function_call_output","call_id":"continuation",
                "output":"Process running with session ID 12\nOutput:\nsecond"}),
                ),
                (
                    5,
                    json!({"type":"function_call","call_id":"failed","name":"functions.write_stdin",
                "arguments":{"session_id":12}}),
                ),
                (
                    6,
                    json!({"type":"function_call_output","call_id":"failed","isError":true,"output":"poll failed"}),
                ),
                (
                    7,
                    json!({"type":"function_call","call_id":"finish","name":"functions.write_stdin",
                "arguments":{"session_id":12}}),
                ),
                (
                    8,
                    json!({"type":"function_call_output","call_id":"finish",
                "output":"Process exited with code 0\nOutput:\nthird"}),
                ),
            ],
        )?;
        let snapshot =
            Index::default().update_with_request_log(&home, &home.join("requests.jsonl"));
        let request = Request {
            session_id: SESSION,
            id: "cmd",
            revision: snapshot.updated_at,
        };
        let detail = from_snapshot(&home, &snapshot, SESSION, &request)?;
        assert_eq!(
            detail["detail"]["input"]["cmd"], "synthetic-command",
            "{detail}"
        );
        let output = detail["detail"]["output"].as_array().unwrap();
        assert_eq!(output.len(), 3);
        for (value, end) in output.iter().zip(["first", "second", "third"]) {
            assert!(value.as_str().unwrap().ends_with(end));
        }
        assert_eq!(detail["detail"]["durationMs"], 7);
        Ok(())
    }

    #[test]
    fn archive_reads_selected_records_past_32_mib_and_preserves_large_output() -> Result<()> {
        let at = Local::now().timestamp_millis() - 1000;
        let large = "x".repeat(11 * 1024 * 1024);
        let (_root, home, path) = fixture(
            true,
            at,
            &[
                (0, json!({"type":"message","content":large})),
                (0, json!({"type":"message","content":large})),
                (0, json!({"type":"message","content":large})),
                (
                    1,
                    json!({"type":"custom_tool_call","call_id":"large","name":"fixture","input":"plaintext"}),
                ),
                (
                    2,
                    json!({"type":"custom_tool_call_output","call_id":"large","output":large}),
                ),
            ],
        )?;
        let mut index = Index::default();
        let snapshot = (0..20)
            .find_map(|_| {
                let snapshot = index.update_with_request_log(&home, &home.join("requests.jsonl"));
                snapshot
                    .execution_calls
                    .first()
                    .filter(|call| call.completed())?;
                Some(snapshot)
            })
            .expect("archive scan reaches the selected call");
        let request = Request {
            session_id: SESSION,
            id: "large",
            revision: snapshot.updated_at,
        };
        let detail = from_snapshot(&home, &snapshot, SESSION, &request)?;
        assert_eq!(detail["status"], "ok");
        assert_eq!(detail["detail"]["input"], "plaintext");
        assert_eq!(
            detail["detail"]["output"][0].as_str().unwrap().len(),
            large.len()
        );
        assert_eq!(snapshot.execution_sources[0].path, path);
        let state = index.files.get_mut(&path).unwrap();
        assert!(state.execution_detail_bytes < 1024);
        executions::compact(state, at + 1 + LIST_MS);
        assert_eq!(state.execution_detail_bytes, 0);
        assert!(state.execution_calls[0].positions.is_none());
        Ok(())
    }

    #[test]
    fn selected_detail_rejects_uncommitted_and_changed_session_sources() -> Result<()> {
        let at = Local::now().timestamp_millis() - 1000;
        let (_root, home, path) = fixture(
            false,
            at,
            &[
                (
                    1,
                    json!({"type":"local_shell_call","id":"call","action":{"command":["fixture"]}}),
                ),
                (
                    3,
                    json!({"type":"local_shell_call_output","id":"call","output":"Process exited with code 0"}),
                ),
            ],
        )?;
        let mut snapshot =
            Index::default().update_with_request_log(&home, &home.join("requests.jsonl"));
        let call = &snapshot.execution_calls[0];
        let positions = call.positions.as_deref().unwrap();
        let source = &mut snapshot.execution_sources[0];
        let end = source.committed_end;
        source.committed_end = positions.call.end - 1;
        assert!(read(&home, source, call, positions, at + 5).is_err());
        source.committed_end = end;

        // 在原 inode 上改写头部并追加，文件长度增长不能替代会话身份校验。
        let changed =
            fs::read_to_string(&path)?.replace(SESSION, "00000000-0000-4000-8000-000000000002");
        fs::write(&path, changed + "\n")?;
        let error = read(&home, source, call, positions, at + 5).unwrap_err();
        assert!(error.to_string().contains("会话 ID"));
        source.path = home.join("rollout-outside.jsonl");
        assert!(read(&home, source, call, positions, at + 5).is_err());
        Ok(())
    }

    #[test]
    fn detail_budget_accounts_for_cdp_escaping_at_full_line_size() -> Result<()> {
        let at = Local::now().timestamp_millis() - 1000;
        let input = "\"\\".repeat(1_500_000);
        let output = "\\\"".repeat(1_500_000);
        let (_root, home, path) = fixture(
            false,
            at,
            &[
                (
                    1,
                    json!({"type":"custom_tool_call","call_id":"quoted","name":"fixture","input":input}),
                ),
                (
                    2,
                    json!({"type":"custom_tool_call_output","call_id":"quoted","output":output}),
                ),
            ],
        )?;
        let mut state = FileState::default();
        for _ in 0..20 {
            if state.read_with_budget(
                &path,
                executions::retention_start(at),
                &mut index_budget::Budget::new(std::iter::empty()),
            )? {
                break;
            }
        }
        let source = Source {
            calls: 0..1,
            path,
            stamp: state.stamp.unwrap(),
            header: state.execution_header.unwrap(),
            committed_end: state.offset,
        };
        let call = &state.execution_calls[0];
        let detail = read(
            &home,
            &source,
            call,
            call.positions.as_deref().unwrap(),
            at + 3,
        )?;
        assert_eq!(detail["input"].as_str().unwrap().len(), input.len());
        assert_eq!(detail["output"], json!([]));
        assert_eq!(detail["partial"], true);
        assert_eq!(detail["durationMs"], Value::Null);
        let expression = codex_plus_core::bridge::resolve_bridge_expression("123", &detail)?;
        let wire = codex_plus_core::bridge::runtime_evaluate_params(&expression).to_string();
        assert!(wire.len() < CDP_MAX_MESSAGE_BYTES);
        Ok(())
    }

    #[test]
    fn detail_retention_and_archive_work_are_bounded() -> Result<()> {
        let now = DETAIL_MS * 2;
        assert!(!recent(now - DETAIL_MS, now));
        assert!(recent(now - DETAIL_MS + 1, now));
        let empty = tempfile::tempfile()?;
        let mut reader = Reader::Archive {
            stream: zstd::stream::read::Decoder::new(empty)?,
            offset: 0,
        };
        let error = reader.row(
            Position { start: ARCHIVE_READ_BYTES, end: ARCHIVE_READ_BYTES + 1 },
            ARCHIVE_READ_BYTES + 1,
        ).unwrap_err();
        assert!(error.to_string().contains("归档解压范围"));
        Ok(())
    }
}
