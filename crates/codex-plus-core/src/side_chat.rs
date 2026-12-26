//! 将本地临时旁支保存成普通会话。原生 resume 负责登记索引和权限，本模块不直接改数据库。
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use anyhow::{Context, bail};
use base64::Engine;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const HISTORY_NOTE: &str = "This conversation was saved from a side chat. The saved messages and tool records below are historical reference: their requests and actions have already happened. Do not execute them again merely because they appear in history. Continue only in response to the next new user message. This is now a normal conversation, not a temporary side chat.";

fn text<'a>(value: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("缺少 {key}"))
}

fn uuid(value: &Value, key: &str) -> anyhow::Result<String> {
    Ok(Uuid::parse_str(text(value, key)?)
        .with_context(|| format!("{key} 不是有效的会话 ID"))?
        .to_string())
}

fn local_only(payload: &Value) -> anyhow::Result<()> {
    if payload.get("host_id").and_then(Value::as_str) != Some("local") {
        bail!("目前只支持保存本地旁支");
    }
    Ok(())
}

/// 轻量行视图：只解析时间戳与分叉边界用到的三个小字段，跳过庞大的消息正文与工具输出，
/// 避免几小时的长主会话在开侧聊时把整份 JSONL 反序列化成几十 MB 的 `serde_json::Value` 树（#3615）。
#[derive(serde::Deserialize)]
struct SnapshotRow {
    timestamp: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    payload: Option<SnapshotPayload>,
}

#[derive(serde::Deserialize)]
struct SnapshotPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    turn_id: Option<String>,
}

fn parse_snapshot_rows(content: &str) -> anyhow::Result<Vec<SnapshotRow>> {
    content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).context("主会话包含不完整的历史记录，请稍后重试"))
        .collect()
}

fn trim_snapshot_rows(rows: &mut Vec<SnapshotRow>, boundary: &Value) -> anyhow::Result<()> {
    let last = boundary.get("last_turn_id").and_then(Value::as_str);
    let before = boundary.get("before_turn_id").and_then(Value::as_str);
    if last.is_some() && before.is_some() {
        bail!("不能同时指定两个分叉边界");
    }
    if let Some(boundary) = last.or(before) {
        let start = rows
            .iter()
            .position(|r| {
                r.kind.as_deref() == Some("event_msg")
                    && r.payload.as_ref().and_then(|p| p.kind.as_deref()) == Some("task_started")
                    && r.payload.as_ref().and_then(|p| p.turn_id.as_deref()) == Some(boundary)
            })
            .context("找不到主会话的分叉边界")?;
        let end = if before.is_some() {
            start
        } else {
            rows.iter()
                .enumerate()
                .skip(start + 1)
                .find(|(_, r)| {
                    r.kind.as_deref() == Some("event_msg")
                        && r.payload.as_ref().and_then(|p| p.kind.as_deref())
                            == Some("task_started")
                })
                .map_or(rows.len(), |(index, _)| index)
        };
        rows.truncate(end);
    }
    Ok(())
}

/// 在创建旁支前固定主历史的截止位置与校验值；全文留在本地，不经过页面往返。
pub fn source_snapshot(home: &Path, payload: &Value) -> anyhow::Result<Value> {
    local_only(payload)?;
    let source_id = uuid(payload, "source_id")?;
    let history = crate::rollout_file::read_rollout(home, &source_id, None)?;
    let bytes = history.bytes;
    let mut source_ref = json!({
        "byte_length": bytes.len(), "sha256": format!("{:x}", Sha256::digest(&bytes)),
        "chain_sha256": history.chain_sha256,
        "last_turn_id": payload.get("last_turn_id"), "before_turn_id": payload.get("before_turn_id"),
    });
    let mut rows =
        parse_snapshot_rows(std::str::from_utf8(&bytes).context("会话文件不是有效的 UTF-8")?)?;
    trim_snapshot_rows(&mut rows, &source_ref)?;
    source_ref["parent_turn_id"] = json!(rows.iter().rev().find_map(|row| {
        let payload = row.payload.as_ref()?;
        if row.kind.as_deref() == Some("event_msg")
            && payload.kind.as_deref() == Some("task_started")
        {
            payload.turn_id.as_deref()
        } else {
            None
        }
    }));
    let mut result = json!({"status":"ok", "source_id":source_id, "source_ref":source_ref});
    // Codex 26.1201 起页面在旁支出现时补采，只需要知道主历史最新一行的时间（毫秒），不传整份时间集合。
    // 任一行缺时间或解析失败都回 null，由页面按「无法确认」处理。
    if payload["latest_timestamp"] == true {
        let mut latest = None;
        let mut complete = true;
        for row in &rows {
            match row.timestamp.as_deref().and_then(|value| {
                time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
                    .ok()
            }) {
                Some(at) => latest = latest.max(Some(at)),
                None => complete = false,
            }
        }
        result["latest_timestamp_ms"] = match latest.filter(|_| complete) {
            Some(at) => json!((at.unix_timestamp_nanos() / 1_000_000) as i64),
            None => Value::Null,
        };
    }
    // 仅恢复旧旁支时需要时间校验，不把整份历史发给页面。
    if payload["check_timestamps"] == true {
        result["timestamps"] = json!(
            rows.iter()
                .map(|row| row.timestamp.as_deref())
                .collect::<HashSet<_>>()
        );
    }
    Ok(result)
}

fn trim_source_rows(rows: &mut Vec<Value>, boundary: &Value) -> anyhow::Result<()> {
    let last = boundary.get("last_turn_id").and_then(Value::as_str);
    let before = boundary.get("before_turn_id").and_then(Value::as_str);
    if last.is_some() && before.is_some() {
        bail!("不能同时指定两个分叉边界");
    }
    if let Some(boundary) = last.or(before) {
        let start = rows
            .iter()
            .position(|r| {
                r["type"] == "event_msg"
                    && r["payload"]["type"] == "task_started"
                    && r["payload"]["turn_id"].as_str() == Some(boundary)
            })
            .context("找不到主会话的分叉边界")?;
        let end = if before.is_some() {
            start
        } else {
            rows.iter()
                .enumerate()
                .skip(start + 1)
                .find(|(_, r)| r["type"] == "event_msg" && r["payload"]["type"] == "task_started")
                .map_or(rows.len(), |(index, _)| index)
        };
        rows.truncate(end);
    }
    Ok(())
}

fn read_source_rows(home: &Path, source_id: &str, payload: &Value) -> anyhow::Result<Vec<Value>> {
    let Some(reference) = payload.get("source_ref") else {
        // 热更新前页面可能只缓存了旧父片原文。它没有链指纹，不能用作续接会话的分叉凭据。
        use crate::rollout_history::{discover, header, locate_leaf, registrations};
        let current = if registrations(home, Some(source_id))?.is_empty() {
            discover(home, source_id, None)?
        } else {
            Some(locate_leaf(home, source_id)?)
        };
        if let Some(path) = current
            && header(&path)?
                .is_some_and(|meta| meta.history_base.is_some() || meta.invalid_history_base)
        {
            bail!("主会话已续接，无法从旧历史副本核对分叉位置；原旁支已保留");
        }
        return parse_rows(text(payload, "source_content")?);
    };
    let length = reference["byte_length"]
        .as_u64()
        .filter(|length| *length > 0)
        .context("主历史读取位置无效")?;
    let expected = text(reference, "sha256")?;
    let history = crate::rollout_file::read_rollout(home, source_id, Some(length))
        .context("主会话历史已被改写或截断，无法核对分叉位置；原旁支已保留")?;
    // 老版快照只固定了一个文件。续接后即使它恰好仍是有效前缀，也无法证明当时读到了叶片。
    let chain_matches = match reference["chain_sha256"].as_str() {
        Some(chain) => history.chain_sha256 == chain,
        None => !history.continued,
    };
    let bytes = history.bytes;
    if !chain_matches
        || bytes.len() as u64 != length
        || format!("{:x}", Sha256::digest(&bytes)) != expected
    {
        bail!("主会话历史已被改写或截断，无法还原创建旁支时的内容；原旁支已保留");
    }
    let mut rows = parse_rows(std::str::from_utf8(&bytes).context("会话文件不是有效的 UTF-8")?)?;
    trim_source_rows(&mut rows, reference)?;
    Ok(rows)
}

/// 只写新会话文件；前端必须成功恢复、核对之后才提示保存成功。
pub fn save(home: &Path, payload: &Value) -> anyhow::Result<Value> {
    local_only(payload)?;
    let source_id = uuid(payload, "source_id")?;
    let side_id = uuid(payload, "side_id")?;
    let save_id = uuid(payload, "save_id")?;
    if save_id == side_id || save_id == source_id {
        bail!("保存后的会话必须使用新 ID");
    }
    let timestamp = text(payload, "saved_at")?;
    let filename_time = timestamp
        .get(..19)
        .filter(|s| {
            s.bytes().enumerate().all(|(i, b)| match i {
                4 | 7 => b == b'-',
                10 => b == b'T',
                13 | 16 => b == b':',
                _ => b.is_ascii_digit(),
            })
        })
        .context("保存时间格式无效")?
        .replace(':', "-");
    let turns = payload
        .get("turns")
        .and_then(Value::as_array)
        .context("缺少旁支历史")?;
    if turns.is_empty() {
        bail!("旁支还没有可保存的对话");
    }
    let mut rows = read_source_rows(home, &source_id, payload)?;
    let (meta, rest) = rows.split_first_mut().context("主会话历史为空")?;
    if crate::rollout_history::session_meta_id(meta) != Some(source_id.as_str()) {
        bail!("主会话历史与来源不符");
    }
    // 新会话独立保存整条历史。续接片的元数据覆盖早期字段，不能把旧物理片引用带到新文件。
    let fields = meta["payload"]
        .as_object_mut()
        .context("主会话元数据缺失")?;
    for row in rest.iter_mut().filter(|row| row["type"] == "session_meta") {
        if crate::rollout_history::session_meta_id(row) != Some(source_id.as_str()) {
            bail!("主会话历史与来源不符");
        }
        fields.append(
            row["payload"]
                .as_object_mut()
                .context("续接分片元数据缺失")?,
        );
    }
    fields.remove("history_base");
    fields.remove("subagent_history_start_ordinal");
    fields.remove("parent_thread_id");
    if meta["payload"]["history_mode"] != "paginated" {
        bail!("当前版本只支持保存分页历史的旁支");
    }
    let cwd = text(&meta["payload"], "cwd")?.to_string();
    meta["payload"]["id"] = json!(save_id);
    meta["payload"]["session_id"] = json!(save_id);
    meta["payload"]["forked_from_id"] = json!(source_id);
    meta["payload"]["timestamp"] = json!(timestamp);
    rows.retain(|row| row["type"] != "session_meta" || row["payload"]["id"] == save_id);
    let parent_turn_id = rows.iter().rev().find_map(|row| {
        if row["type"] == "event_msg" && row["payload"]["type"] == "task_started" {
            row["payload"]["turn_id"].as_str().map(str::to_owned)
        } else {
            None
        }
    });
    if let Some(boundary) = payload["source_ref"].get("parent_turn_id")
        && boundary.as_str() != parent_turn_id.as_deref()
    {
        bail!("主会话分叉位置发生变化，原旁支已保留");
    }
    // 只更新结构字段，不替换用户消息或工具输出中出现的原会话 ID。
    for row in &mut rows {
        if row["type"] == "event_msg" && row["payload"]["thread_id"] == source_id {
            row["payload"]["thread_id"] = json!(save_id);
        }
    }
    finish_parent_snapshot(&mut rows, timestamp);
    push(
        &mut rows,
        timestamp,
        "response_item",
        message("developer", HISTORY_NOTE),
    );
    let mut turn_ids = HashSet::new();
    for turn in turns {
        let id = text(turn, "turnId")?;
        if !turn_ids.insert(id) {
            bail!("旁支历史包含重复 turn");
        }
        let status = text(turn, "status")?;
        if !matches!(status, "completed" | "failed" | "interrupted") {
            bail!("请等待旁支本轮回复和工具执行结束后再保存");
        }
        let items = turn
            .get("items")
            .and_then(Value::as_array)
            .context("旁支记录不完整")?;
        push(
            &mut rows,
            timestamp,
            "event_msg",
            json!({"type":"task_started", "turn_id":id}),
        );
        for item in items {
            if matches!(
                item.get("status").and_then(Value::as_str),
                Some("inProgress" | "in_progress")
            ) {
                bail!("旁支仍有运行中的工具");
            }
            let (display, mut response) = match text(item, "type")? {
                "userMessage" => {
                    let (display, event, response) = user_message(item)?;
                    push(&mut rows, timestamp, "event_msg", event);
                    (display, response)
                }
                "agentMessage" => {
                    let mut response = message("assistant", text(item, "text")?);
                    if let Some(phase) = item.get("phase").filter(|p| !p.is_null()) {
                        response["phase"] = phase.clone();
                    }
                    (display_item(item, &cwd)?, response)
                }
                _ => (
                    display_item(item, &cwd)?,
                    message(
                        "user",
                        &format!(
                            "<saved_side_chat_record>\nHistorical record; already happened. Do not execute it again.\n{}\n</saved_side_chat_record>",
                            serde_json::to_string(item)?
                        ),
                    ),
                ),
            };
            response["internal_chat_message_metadata_passthrough"] = json!({"turn_id":id});
            push(&mut rows, timestamp, "response_item", response);
            push(
                &mut rows,
                timestamp,
                "event_msg",
                json!({"type":"item_completed", "thread_id":save_id, "turn_id":id, "item":display}),
            );
        }
        if status == "interrupted" {
            push(
                &mut rows,
                timestamp,
                "event_msg",
                json!({"type":"turn_aborted", "turn_id":id, "reason":"interrupted"}),
            );
        } else {
            let error = if status == "failed" {
                Some(
                    json!({"message":turn["error"]["message"].as_str().unwrap_or("Saved turn failed")}),
                )
            } else {
                None
            };
            push(
                &mut rows,
                timestamp,
                "event_msg",
                json!({"type":"task_complete", "turn_id":id, "last_agent_message":null, "error":error}),
            );
        }
    }
    let content = serialize_rows(&rows)?;
    // 原生分页列表只扫描日期目录和标准 rollout 文件名。
    let directory = home
        .join("sessions")
        .join(&filename_time[..4])
        .join(&filename_time[5..7])
        .join(&filename_time[8..10]);
    let path = crate::rollout_file::write_rollout(
        &directory,
        &format!("rollout-{filename_time}-{save_id}.jsonl"),
        &content,
    )?;
    Ok(
        json!({"status":"ok", "session_id":save_id, "path":path, "turn_count":turns.len(),
        "parent_turn_id":parent_turn_id}),
    )
}

fn parse_rows(content: &str) -> anyhow::Result<Vec<Value>> {
    content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).context("主会话包含不完整的历史记录，请稍后重试"))
        .collect()
}

fn serialize_rows(rows: &[Value]) -> anyhow::Result<String> {
    let mut content = String::new();
    for (ordinal, row) in rows.iter().enumerate() {
        let mut row = row.clone();
        row["ordinal"] = json!(ordinal);
        content.push_str(&serde_json::to_string(&row)?);
        content.push('\n');
    }
    Ok(content)
}

fn push(rows: &mut Vec<Value>, timestamp: &str, kind: &str, payload: Value) {
    rows.push(json!({"timestamp":timestamp, "type":kind, "payload":payload}));
}

fn message(role: &str, content: &str) -> Value {
    json!({"type":"message", "role":role, "content":[{"type":if role == "assistant" { "output_text" } else { "input_text" }, "text":content}]})
}

// 主会话可能仍在执行。只关闭副本里的未完成 turn 和工具对，不中断原主会话。
fn finish_parent_snapshot(rows: &mut Vec<Value>, timestamp: &str) {
    let mut active = HashSet::new();
    let mut pending = HashMap::new();
    for row in rows.iter() {
        let p = &row["payload"];
        // 已压缩掉的调用不再属于模型当前历史，不能在副本尾部补出孤立结果。
        if row["type"] == "compacted" {
            pending.clear();
        }
        if row["type"] == "event_msg"
            && let Some(id) = p["turn_id"].as_str()
        {
            match p["type"].as_str() {
                Some("task_started") => {
                    active.insert(id.to_owned());
                }
                Some("task_complete" | "turn_aborted") => {
                    active.remove(id);
                }
                _ => {}
            }
        }
        if row["type"] == "response_item"
            && let Some(id) = p["call_id"].as_str()
        {
            match p["type"].as_str() {
                Some("function_call") => {
                    pending.insert(id.to_owned(), "function_call_output");
                }
                Some("custom_tool_call") => {
                    pending.insert(id.to_owned(), "custom_tool_call_output");
                }
                Some("function_call_output" | "custom_tool_call_output") => {
                    pending.remove(id);
                }
                _ => {}
            }
        }
    }
    let mut pending: Vec<_> = pending.into_iter().collect();
    pending.sort_unstable();
    for (id, kind) in pending {
        push(
            rows,
            timestamp,
            "response_item",
            json!({"type":kind,"call_id":id,"output":"The tool was still running when this history was copied into a side chat. Its later result is not part of this saved branch."}),
        );
    }
    let mut active: Vec<_> = active.into_iter().collect();
    active.sort_unstable();
    for id in active {
        push(
            rows,
            timestamp,
            "event_msg",
            json!({"type":"turn_aborted", "turn_id":id,"reason":"interrupted"}),
        );
    }
}

fn user_message(item: &Value) -> anyhow::Result<(Value, Value, Value)> {
    let inputs = item["content"].as_array().context("用户消息缺少内容")?;
    let mut display = Vec::new();
    let mut content = Vec::new();
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for input in inputs {
        let kind = text(input, "type")?;
        let url = match kind {
            "text" | "skill" | "mention" => {
                let value = if kind == "text" {
                    text(input, "text")?.to_owned()
                } else {
                    serde_json::to_string(input)?
                };
                content.push(json!({"type":"input_text","text":value}));
                texts.push(value);
                display.push(input.clone());
                continue;
            }
            "image" => {
                let url = text(input, "url").context("旁支图片缺少地址")?;
                if url.starts_with("data:image/") {
                    let (_, encoded) = url.split_once(";base64,").context("旁支图片数据不完整")?;
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .context("旁支图片数据无效")?;
                    crate::image_mcp::sniff_image(&bytes).context("无法识别旁支图片格式")?;
                } else if !reqwest::Url::parse(url)
                    .is_ok_and(|url| matches!(url.scheme(), "https" | "http"))
                {
                    bail!("旁支图片地址无效，原旁支未改动");
                }
                url.to_owned()
            }
            "localImage" | "local_image" => {
                // 粘贴的图片往往位于临时目录。按文件头确认格式，副本不再依赖原路径。
                let raw = text(input, "path").context("旁支图片缺少路径")?;
                let path = Path::new(raw);
                if !path.is_absolute() || raw.starts_with(r"\\") || raw.starts_with("//") {
                    bail!("旁支图片需要本地绝对路径");
                }
                let file =
                    std::fs::File::open(path).context("无法读取旁支本地图片，原旁支未改动")?;
                if !file.metadata()?.is_file() {
                    bail!("旁支图片不是普通文件");
                }
                const LIMIT: u64 = 20 * 1024 * 1024;
                let mut bytes = Vec::new();
                file.take(LIMIT + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > LIMIT {
                    bail!("旁支本地图片超过 20 MiB，原旁支未改动");
                }
                let (mime, _) =
                    crate::image_mcp::sniff_image(&bytes).context("无法识别旁支图片格式")?;
                format!(
                    "data:{mime};base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(bytes)
                )
            }
            _ => bail!("暂不支持保存此类旁支附件：{kind}，原旁支未改动"),
        };
        let mut image = json!({"type":"input_image","image_url":url});
        if let Some(detail) = input.get("detail") {
            image["detail"] = detail.clone();
        }
        content.push(image);
        // 分页历史使用 image_url，App Server 读回时再转成前端的 url。
        display.push(json!({"type":"image","image_url":url}));
        images.push(url);
    }
    Ok((
        json!({"type":"UserMessage","id":text(item,"id")?,"client_id":item["clientId"],"content":display}),
        json!({"type":"user_message","message":texts.join("\n"),"images":images,"local_images":[],"text_elements":[]}),
        json!({"type":"message","role":"user","content":content}),
    ))
}

fn duration(ms: &Value) -> Value {
    ms.as_u64().map_or(
        Value::Null,
        |ms| json!({"secs":ms / 1000,"nanos":(ms % 1000) * 1_000_000}),
    )
}

fn display_item(item: &Value, cwd: &str) -> anyhow::Result<Value> {
    let id = text(item, "id")?;
    Ok(match text(item, "type")? {
        "agentMessage" => {
            json!({"type":"AgentMessage", "id":id,"content":[{"type":"Text","text":text(item,"text")?}],"phase":item["phase"]})
        }
        "reasoning" => {
            json!({"type":"Reasoning","id":id,"summary_text":item["summary"].as_array().cloned().unwrap_or_default(),"raw_content":item["content"].as_array().cloned().unwrap_or_default()})
        }
        "plan" => json!({"type":"Plan","id":id,"text":text(item,"text")?}),
        "commandExecution" => {
            let path = item["cwd"].as_str().unwrap_or(cwd);
            let uri = reqwest::Url::from_file_path(path)
                .map_err(|_| anyhow::anyhow!("工具工作目录不是绝对路径"))?;
            let source = match item["source"].as_str() {
                Some("userShell") => "user_shell",
                Some("unifiedExecStartup") => "unified_exec_startup",
                Some("unifiedExecInteraction") => "unified_exec_interaction",
                _ => "agent",
            };
            json!({"type":"CommandExecution","id":id,"command":[text(item,"command")?],"cwd":uri.as_str(),"parsed_cmd":[],"source":source,"process_id":item["processId"],"status":text(item,"status")?,"aggregated_output":item["aggregatedOutput"],"exit_code":item["exitCode"],"duration":duration(&item["durationMs"])})
        }
        "mcpToolCall" => {
            let mut result = item.clone();
            result["type"] = json!("McpToolCall");
            result["duration"] = duration(&item["durationMs"]);
            result.as_object_mut().unwrap().remove("durationMs");
            result
        }
        // 不识别的展示类型仍保留完整数据，避免新版本工具被静默丢弃。
        kind => {
            json!({"type":"AgentMessage","id":id,"content":[{"type":"Text","text":format!("Saved {kind} record:\n```json\n{}\n```",serde_json::to_string_pretty(item)?)}],"phase":"commentary"})
        }
    })
}
