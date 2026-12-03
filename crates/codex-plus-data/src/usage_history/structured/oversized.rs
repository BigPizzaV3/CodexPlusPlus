//! 长行仅投影计量、会话上下文和活动元数据。
use super::tool_receipts;
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub(super) struct Spool {
    decompressed: Option<File>,
    pub(super) bytes: u64,
    pub(super) complete: bool,
}

impl Spool {
    pub(super) fn new(prefix: &[u8], compressed: bool) -> io::Result<Self> {
        let mut spool = Self {
            decompressed: compressed.then(tempfile::tempfile).transpose()?,
            bytes: 0,
            complete: false,
        };
        spool.extend(prefix)?;
        Ok(spool)
    }

    pub(super) fn extend(&mut self, bytes: &[u8]) -> io::Result<()> {
        if let Some(file) = &mut self.decompressed {
            file.write_all(bytes)?;
        }
        self.bytes += bytes.len() as u64;
        self.complete = bytes.last() == Some(&b'\n');
        Ok(())
    }

    pub(super) fn project(
        &mut self,
        path: &Path,
        end: u64,
        identity: Option<(u64, u64)>,
    ) -> io::Result<Option<Vec<u8>>> {
        // 普通文件可按已核对的原始位置重读；压缩流仅暂存本行。
        let mut original;
        let file = if let Some(file) = &mut self.decompressed {
            file.rewind()?;
            file
        } else {
            original = File::open(path)?;
            if Some(codex_plus_core::codex_sqlite::opened_file_identity(
                &original,
            )?) != identity
                || std::fs::canonicalize(path)? != path
                || original.metadata()?.len() < end
            {
                return Err(io::Error::other(
                    "rollout changed while reading a large record",
                ));
            }
            original.seek(SeekFrom::Start(end - self.bytes))?;
            &mut original
        };
        let mut json = serde_json::Deserializer::from_reader(BufReader::new(file.take(self.bytes)));
        match Fields::Envelope.deserialize(&mut json).and_then(|value| {
            json.end()?;
            serde_json::to_vec(&value)
        }) {
            Ok(line) => Ok(Some(line)),
            Err(error) if error.is_io() => Err(error.into()),
            Err(_) => Ok(None),
        }
    }
}

#[derive(Clone, Copy)]
enum Fields {
    Envelope,
    Payload,
    Info,
    Counts,
    HistoryBase,
    Source,
    Subagent,
    ThreadSpawn,
    Settings,
    ToolArguments,
    Arguments,
    Subcalls,
    Subcall,
    ToolOutput(bool),
    ErrorShape,
    Scalar,
}

impl<'de> DeserializeSeed<'de> for Fields {
    type Value = Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<Value, D::Error> {
        de.deserialize_any(self)
    }
}

pub(super) fn arguments(text: &str) -> serde_json::Result<Value> {
    let mut json = serde_json::Deserializer::from_str(text);
    let fields = Fields::Arguments.deserialize(&mut json)?;
    json.end()?;
    Ok(fields)
}

pub(super) fn structured_output(text: &str, skill_read: bool) -> Option<Value> {
    if !text.trim_start().starts_with(['{', '[']) {
        return None;
    }
    let mut json = serde_json::Deserializer::from_str(text);
    let output = Fields::ToolOutput(skill_read).deserialize(&mut json).ok()?;
    json.end().ok()?;
    Some(output)
}

pub(super) fn compact_output(value: &Value, skill_read: bool) -> Value {
    Fields::ToolOutput(skill_read)
        .deserialize(value)
        .expect("tool output already parsed as JSON")
}

impl<'de> Visitor<'de> for Fields {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a rollout field")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(match self {
            Self::Scalar | Self::ErrorShape => Value::Bool(value),
            _ => Value::Null,
        })
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(match self {
            Self::Scalar => Value::from(value),
            Self::ErrorShape => Value::Bool(true),
            _ => Value::Null,
        })
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(match self {
            Self::Scalar => Value::from(value),
            Self::ErrorShape => Value::Bool(true),
            _ => Value::Null,
        })
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(match self {
            Self::Scalar => Value::from(value),
            Self::ErrorShape => Value::Bool(true),
            _ => Value::Null,
        })
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(match self {
            Self::ToolArguments if value.trim_start().starts_with('{') => {
                arguments(value).unwrap_or(Value::Null)
            }
            Self::ToolOutput(skill_read) => match structured_output(value, skill_read) {
                Some(Value::Array(items)) if items.is_empty() => Value::from(""),
                Some(output) => output,
                None => tool_receipts::compact_text(value, skill_read),
            },
            Self::ErrorShape => Value::from(""),
            _ => Value::from(value),
        })
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        let element = match self {
            Self::ToolOutput(_) => Some(self),
            Self::Subcalls => Some(Self::Subcall),
            _ => None,
        };
        if let Some(field) = element {
            while let Some(item) = seq.next_element_seed(field)? {
                if match &item {
                    Value::Object(fields) => !fields.is_empty(),
                    Value::Array(parts) => !parts.is_empty(),
                    Value::String(text) => !text.is_empty(),
                    _ => false,
                } {
                    items.push(item);
                }
            }
        } else {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
        }
        Ok(Value::Array(items))
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Value, M::Error> {
        let mut fields = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let field = match (self, key.as_str()) {
                (Self::Envelope, "payload") => Self::Payload,
                (Self::Payload, "info") => Self::Info,
                (Self::Payload, "rate_limits") => Self::Scalar,
                (Self::Payload, "usage" | "thread_token_usage")
                | (Self::Info, "total_token_usage" | "last_token_usage") => Self::Counts,
                (Self::Payload, "history_base") => Self::HistoryBase,
                (Self::Payload, "source") => Self::Source,
                (Self::Source, "subagent") => Self::Subagent,
                (Self::Subagent, "thread_spawn") => Self::ThreadSpawn,
                (Self::Payload, "thread_settings") => Self::Settings,
                (Self::Payload, "arguments" | "input") => Self::ToolArguments,
                (Self::Arguments | Self::ToolArguments, "tool_uses") => Self::Subcalls,
                (Self::Subcall, "parameters") => Self::Arguments,
                (Self::Payload, "output") => Self::ToolOutput(true),
                (Self::ToolOutput(_), "content" | "text") => self,
                (Self::Payload | Self::ToolOutput(_), "error") => Self::ErrorShape,
                (Self::Envelope, "type" | "timestamp" | "ordinal")
                | (
                    Self::Payload,
                    "type" | "id" | "session_id" | "thread_id" | "turn_id" | "response_id"
                    | "call_id",
                )
                | (Self::Payload, "name" | "namespace" | "isError")
                | (
                    Self::Arguments | Self::ToolArguments,
                    "cmd" | "command" | "path" | "file_path" | "resource" | "code" | "js_code"
                    | "session_id" | "offset" | "limit" | "start_line" | "end_line",
                )
                | (Self::Subcall, "recipient_name")
                | (
                    Self::ToolOutput(_),
                    "type" | "isError" | "success" | "exit_code" | "exitCode" | "status",
                )
                | (Self::Payload | Self::Settings, "model_provider" | "modelProvider" | "model")
                | (Self::Payload, "forked_from_id" | "subagent_history_start_ordinal")
                | (Self::Payload | Self::ThreadSpawn, "parent_thread_id")
                | (Self::HistoryBase, "thread_id" | "end_ordinal_exclusive" | "end_byte_offset")
                | (
                    Self::Counts,
                    "input_tokens"
                    | "cached_input_tokens"
                    | "cache_write_input_tokens"
                    | "output_tokens"
                    | "reasoning_output_tokens"
                    | "total_tokens",
                ) => Self::Scalar,
                _ => {
                    map.next_value::<IgnoredAny>()?;
                    if matches!(self, Self::Arguments | Self::ToolArguments) {
                        // 单文件读取的判断仍能看到原参数含其他字段。
                        fields.insert("_extra".into(), Value::Null);
                    }
                    continue;
                }
            };
            if fields.insert(key, map.next_value_seed(field)?).is_some() {
                return Err(serde::de::Error::custom("duplicate rollout field"));
            }
        }
        if matches!(self, Self::ToolOutput(_)) {
            if !fields
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| matches!(kind, "text" | "input_text" | "output_text"))
            {
                fields.remove("type");
                fields.remove("text");
            }
            fields.retain(|key, value| match key.as_str() {
                "isError" | "success" => value.is_boolean(),
                "error" if !value.is_null() && *value != false => {
                    *value = Value::Bool(true);
                    true
                }
                "error" => false,
                "exit_code" | "exitCode" => value.as_i64().is_some(),
                "status" => value.as_str().is_some_and(|status| {
                    matches!(
                        status,
                        "success"
                            | "completed"
                            | "failed"
                            | "error"
                            | "cancelled"
                            | "canceled"
                            | "interrupted"
                            | "unknown"
                            | "pending"
                            | "running"
                            | "in_progress"
                    )
                }),
                "content" => value.as_array().is_some_and(|parts| !parts.is_empty()),
                "text" => !value.is_null(),
                _ => true,
            });
        }
        Ok(Value::Object(fields))
    }
}
