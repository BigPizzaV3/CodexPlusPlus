use crate::rollout;
use crate::storage::table_columns;
use codex_plus_core::models::{ExportResult, ExportStatus, SessionRef};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn export_markdown_from_paths(
    db_paths: impl IntoIterator<Item = PathBuf>,
    session: &SessionRef,
) -> ExportResult {
    export_markdown_in_home(db_paths, session, None)
}

pub fn export_markdown_in_home(
    db_paths: impl IntoIterator<Item = PathBuf>,
    session: &SessionRef,
    home: Option<&Path>,
) -> ExportResult {
    let thread_id = normalize_session_id(&session.session_id);
    let db_paths = db_paths.into_iter().collect::<Vec<_>>();
    let mut references = db_paths.clone();
    if let Some(home) = home {
        references.extend(codex_plus_core::codex_sqlite::codex_session_db_paths_from_home(home));
        references.sort();
        references.dedup();
    }
    let mut candidates = Vec::new();
    let mut error = None;
    let mut supported = false;
    // 各库的明确记录都优先于按文件名查找。空库不能抢先导出已被续接的旧分片。
    for path in db_paths {
        if !path.is_file() {
            continue;
        }
        let home = home
            .map(Path::to_path_buf)
            .unwrap_or_else(|| rollout::home_for_db(&path));
        let lookup = (|| -> anyhow::Result<ThreadLookup> {
            let db = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            db.busy_timeout(Duration::from_millis(500))?;
            lookup_thread_record(&db, &thread_id)
        })();
        let record = match lookup {
            Ok(ThreadLookup::Found(record)) => Some(record),
            Ok(ThreadLookup::Missing) => None,
            Ok(ThreadLookup::Unsupported) => {
                error.get_or_insert_with(|| "不支持当前本地存储结构".to_string());
                continue;
            }
            Err(err) => {
                error = Some(err.to_string());
                continue;
            }
        };
        supported = true;
        candidates.push((home, record));
    }
    // 与分页列表使用相同的时间字段和优先级，时间相同时沿用候选库顺序。
    candidates
        .sort_by_key(|(_, record)| std::cmp::Reverse(record.as_ref().map(|row| row.updated_at_ms)));
    for (home, record) in &candidates {
        if let Some(record) = record
            && let Some(raw) = record.rollout_path.as_ref().and_then(|path| path.to_str())
        {
            // 每条登记先找回同一个归档分片，再考虑无路径的旧式自动发现。
            let path = rollout::recorded_path(Some(home), raw).and_then(|direct| {
                if direct.is_some()
                    || crate::provider_sync::load_thread_tombstones(home).contains(&thread_id)
                {
                    return Ok(direct);
                }
                rollout::discover(home, &thread_id, Some(Path::new(raw)))
            });
            match path {
                Ok(Some(path)) => {
                    return export_file(
                        session,
                        &thread_id,
                        record.title.as_deref(),
                        home,
                        &path,
                        &references,
                    );
                }
                Ok(None) => return failed(&thread_id, "未找到对应会话的当前分片"),
                Err(err) => return failed(&thread_id, format!("读取 rollout 失败：{err}")),
            }
        }
    }
    for (home, record) in candidates {
        if crate::provider_sync::load_thread_tombstones(&home).contains(&thread_id) {
            continue;
        }
        let path = record
            .as_ref()
            .and_then(|record| record.rollout_path.as_deref());
        match rollout::discover(&home, &thread_id, path) {
            Ok(Some(path)) => {
                let title = record.as_ref().and_then(|record| record.title.as_deref());
                return export_file(session, &thread_id, title, &home, &path, &references);
            }
            Ok(None) => {}
            Err(err) => return failed(&thread_id, format!("读取 rollout 失败：{err}")),
        }
    }
    if supported {
        failed(&thread_id, "未找到对应会话")
    } else {
        failed(
            &thread_id,
            error.unwrap_or_else(|| "未配置本地 Codex 数据库".to_string()),
        )
    }
}

fn export_file(
    session: &SessionRef,
    id: &str,
    title: Option<&str>,
    home: &Path,
    path: &Path,
    references: &[PathBuf],
) -> ExportResult {
    let title = display_title(title.unwrap_or(&session.title));
    let (messages, warning) = match load_history(home, id, path, references) {
        Ok((messages, warning)) if messages.is_empty() => {
            return failed(
                id,
                warning.unwrap_or_else(|| "未找到可导出的用户或助手消息".to_owned()),
            );
        }
        Ok(history) => history,
        Err(err) => return failed(id, format!("读取 rollout 失败：{err}")),
    };
    let filename = build_filename(&title, id);
    ExportResult {
        status: ExportStatus::Exported,
        session_id: id.to_string(),
        message: match &warning {
            Some(reason) => format!("{reason}已导出可读取的部分：{filename}"),
            None => format!("已导出为 Markdown：{filename}"),
        },
        filename: Some(filename),
        markdown: Some(render_markdown(&title, &messages, warning.as_deref())),
    }
}

#[derive(Debug, Clone)]
pub struct MarkdownExportService {
    db_path: Option<PathBuf>,
}

impl MarkdownExportService {
    pub fn new(db_path: Option<impl Into<PathBuf>>) -> Self {
        Self {
            db_path: db_path.map(Into::into),
        }
    }

    pub fn export(&self, session: &SessionRef) -> ExportResult {
        let Some(db_path) = &self.db_path else {
            return failed(&session.session_id, "未配置本地 Codex 数据库");
        };
        if !db_path.exists() {
            return failed(
                &session.session_id,
                format!("数据库不存在：{}", db_path.to_string_lossy()),
            );
        }
        export_markdown_from_paths([db_path.clone()], session)
    }
}

#[derive(Debug)]
struct ThreadRecord {
    title: Option<String>,
    rollout_path: Option<PathBuf>,
    updated_at_ms: Option<i64>,
}

#[derive(Debug)]
enum ThreadLookup {
    Found(ThreadRecord),
    Missing,
    Unsupported,
}

#[derive(Debug)]
struct Message {
    speaker: &'static str,
    timestamp: Option<String>,
    body: String,
}

fn failed(session_id: &str, message: impl Into<String>) -> ExportResult {
    ExportResult {
        status: ExportStatus::Failed,
        session_id: session_id.to_string(),
        message: message.into(),
        filename: None,
        markdown: None,
    }
}

fn lookup_thread_record(db: &Connection, thread_id: &str) -> anyhow::Result<ThreadLookup> {
    let columns: HashSet<_> = table_columns(db, "threads")?.into_iter().collect();
    if ["id", "title", "rollout_path"]
        .iter()
        .all(|name| columns.contains(*name))
    {
        let updated = crate::storage::thread_updated_at_expression(&columns);
        let row = db.query_row(
            &format!("SELECT title, rollout_path, {updated} FROM threads WHERE id = ?1"),
            [thread_id],
            |row| {
                Ok(ThreadRecord {
                    title: row.get::<_, Option<String>>(0)?,
                    rollout_path: row
                        .get::<_, Option<String>>(1)?
                        .filter(|path| !path.trim().is_empty())
                        .map(PathBuf::from),
                    updated_at_ms: row.get(2)?,
                })
            },
        );
        return match row {
            Ok(row) => Ok(ThreadLookup::Found(row)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(ThreadLookup::Missing),
            Err(err) => Err(err.into()),
        };
    }

    let columns = table_columns(db, "automation_runs")?;
    if columns.iter().any(|name| name == "thread_id") {
        let title_expr = if columns.iter().any(|column| column == "thread_title") {
            "thread_title"
        } else if columns.iter().any(|column| column == "title") {
            "title"
        } else {
            "''"
        };
        let sql = format!("SELECT {title_expr} FROM automation_runs WHERE thread_id = ?1");
        let row = db.query_row(
            &sql,
            [thread_id],
            |row| Ok(row.get::<_, Option<String>>(0)?),
        );
        return match row {
            Ok(title) => Ok(ThreadLookup::Found(ThreadRecord {
                title,
                rollout_path: None,
                updated_at_ms: None,
            })),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(ThreadLookup::Missing),
            Err(err) => Err(err.into()),
        };
    }

    Ok(ThreadLookup::Unsupported)
}

/// 每个分片只读当前会话实际引用的前缀。缺少前序分片时保留可导出的部分并标注缺口。
fn load_history(
    home: &Path,
    id: &str,
    current: &Path,
    references: &[PathBuf],
) -> anyhow::Result<(Vec<Message>, Option<String>)> {
    let history = rollout::resolve_history(home, id, current)?;
    let owners = rollout::RegistrationIndex::load(references.iter().cloned())?;
    let mut messages = Vec::new();
    for segment in &history.segments {
        owners.verify(home, id, &segment.path)?;
        rollout::visit_segment(segment, id, |event| {
            if let Some(message) = message_from_event(event) {
                messages.push(message);
            }
            Ok(())
        })?;
    }
    let warning = history.missing_base.map(|base| {
        let start = history.segments[0].start_ordinal;
        let range = if start > 0 {
            format!("，序号 {start} 之前的记录未导出")
        } else {
            "，更早的记录未导出".to_owned()
        };
        format!("历史不完整，缺少前序分片 {base}{range}。")
    });
    Ok((messages, warning))
}

fn message_from_event(event: &Value) -> Option<Message> {
    let payload = &event["payload"];
    if event["type"] != "response_item" || payload["type"] != "message" {
        return None;
    }
    let speaker = match payload["role"].as_str()? {
        "user" => "User",
        "assistant" => "Assistant",
        _ => return None,
    };
    let body = serialize_message_content(&payload["content"]);
    if body.is_empty() {
        return None;
    }
    Some(Message {
        speaker,
        timestamp: format_timestamp(event.get("timestamp")),
        body,
    })
}

fn serialize_message_content(content: &Value) -> String {
    let Some(items) = content.as_array() else {
        return String::new();
    };
    items
        .iter()
        .filter_map(|block| {
            let block_type = block.get("type").and_then(Value::as_str)?;
            match block_type {
                "input_text" | "output_text" => {
                    let text =
                        normalize_newlines(block.get("text").and_then(Value::as_str).unwrap_or(""))
                            .trim_matches('\n')
                            .to_string();
                    (!text.trim().is_empty()).then_some(text)
                }
                "input_image" => {
                    let image_url = block
                        .get("image_url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if image_url.is_empty() || image_url.starts_with("data:") {
                        Some("> Image attachment".to_string())
                    } else {
                        Some(format!("> Image attachment\n[Image link](<{image_url}>)"))
                    }
                }
                _ => None,
            }
        })
        .filter(|block| !block.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
        .trim()
        .to_string()
}

fn format_timestamp(value: Option<&Value>) -> Option<String> {
    let raw = value?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let normalized = raw
        .strip_suffix('Z')
        .map_or_else(|| raw.to_string(), |prefix| format!("{prefix}+00:00"));
    let parsed = chrono::DateTime::parse_from_rfc3339(&normalized).ok()?;
    Some(
        parsed
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
    )
}

fn display_title(value: &str) -> String {
    let normalized = normalize_newlines(value)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.is_empty() {
        "Untitled session".to_string()
    } else {
        normalized
    }
}

fn build_filename(title: &str, thread_id: &str) -> String {
    let cleaned = collapse_whitespace(&replace_windows_filename_chars(title, " "))
        .trim_matches([' ', '.'])
        .to_string();
    let mut safe_title = cleaned
        .chars()
        .take(80)
        .collect::<String>()
        .trim_matches([' ', '.'])
        .to_string();
    if safe_title.is_empty() {
        safe_title = "Untitled session".to_string();
    }
    let safe_thread_id = replace_windows_filename_chars(thread_id, "-");
    format!("{safe_title}-{}.md", safe_thread_id.trim())
}

fn render_markdown(title: &str, messages: &[Message], warning: Option<&str>) -> String {
    let mut lines = vec![format!("# {title}"), String::new()];
    if let Some(warning) = warning {
        lines.push(format!("> **{warning}**"));
        lines.push(String::new());
    }
    for message in messages {
        lines.push(format!("### {}", message.speaker));
        if let Some(timestamp) = &message.timestamp {
            lines.push(format!("_{timestamp}_"));
        }
        lines.push(String::new());
        lines.push(message.body.trim_end().to_string());
        lines.push(String::new());
    }
    format!("{}\n", lines.join("\n").trim_end())
}

fn normalize_session_id(session_id: &str) -> String {
    session_id
        .strip_prefix("local:")
        .unwrap_or(session_id)
        .to_string()
}

fn normalize_newlines(value: &str) -> String {
    value.replace("\r\n", "\n").replace('\r', "\n")
}

fn replace_windows_filename_chars(value: &str, replacement: &str) -> String {
    let mut output = String::new();
    for ch in value.chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || ch.is_control() {
            output.push_str(replacement);
        } else {
            output.push(ch);
        }
    }
    output
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}
