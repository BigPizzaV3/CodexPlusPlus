//! 从超长原生日志提取计量字段，正文中的同名字符串不参与分类。
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::cell::Cell;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
mod argument_reader;
mod output;
use argument_reader::{JsonStringContents, skip_delimiters};

pub(super) fn structured_output(text: &str, skill: bool) -> io::Result<Value> {
    let mut input = std::io::Cursor::new(text.as_bytes());
    output::project(&mut input, 0, text.len() as u64, skill)
}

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

    pub(super) fn finish(
        &mut self,
        path: &Path,
        end: u64,
        identity: Option<(u64, u64)>,
        session: &str,
        skill_output: impl Fn(&str) -> bool,
    ) -> io::Result<Vec<u8>> {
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
        let start = file.stream_position()?;
        let prefix = FieldPrefix::default();
        let mut input = BufReader::new((&mut *file).take(self.bytes));
        let mut json = serde_json::Deserializer::from_reader(PrefixReader(&mut input, &prefix));
        let mut record = match Columns::Envelope(session, &prefix)
            .deserialize(&mut json)
            .and_then(|value| {
                json.end()?;
                Ok(value)
            }) {
            Ok(record) => record,
            Err(error) if error.is_io() => return Err(error.into()),
            // 交给普通行的语法错误处理，保留同样的诊断和序号行为。
            Err(_) => return Ok(b"!\n".to_vec()),
        };
        let terminal = record["type"] == "token_usage_record";
        let event = record["type"] == "event_msg";
        let context = matches!(
            record["type"].as_str(),
            Some("session_meta" | "turn_context")
        );
        let bad_payload = terminal && record["payload"]["duplicate_terminal"] == true
            || context && record["payload"]["duplicate_context"] == true
            || event && record["payload"]["duplicate_event_type"] == true;
        let tool = record["type"] == "response_item"
            && record["payload"]["duplicate_tool_field"] != true
            && record["payload"]["type"].as_str().is_some_and(tool_kind);
        if tool && let Some((offset, length)) = prefix.output.get() {
            let skill = record["payload"]["call_id"]
                .as_str()
                .or_else(|| record["payload"]["id"].as_str())
                .is_some_and(skill_output);
            record["payload"]["output"] = output::project(file, start + offset, length, skill)?;
        }
        if tool
            && !record["payload"]["type"]
                .as_str()
                .unwrap()
                .ends_with("_output")
        {
            let payload = &mut record["payload"];
            let name = payload["name"].as_str().unwrap_or("");
            let poll = name.rsplit('.').next() == Some("write_stdin");
            if (poll || super::tool_receipts::may_read_skill(name))
                && let Some((offset, length)) = prefix.arguments.get().or(prefix.input.get())
            {
                file.seek(SeekFrom::Start(start + offset))?;
                let mut field = BufReader::new(file.take(length));
                skip_delimiters(&mut field, true)?;
                let mut decoded;
                let field: &mut dyn BufRead = if field.fill_buf()?.first() == Some(&b'"') {
                    field.consume(1);
                    decoded = BufReader::new(JsonStringContents::new(field));
                    &mut decoded
                } else {
                    &mut field
                };
                skip_delimiters(field, false)?;
                if field.fill_buf()?.first() == Some(&b'{') {
                    match serde_json::from_reader::<_, super::tool_receipts::ArgumentFields>(field)
                    {
                        Ok(fields) => payload["arguments"] = fields.0,
                        Err(error) if error.is_io() => return Err(error.into()),
                        Err(_) => {}
                    }
                } else if !poll && field.fill_buf()?.first() != Some(&b'[') {
                    let mut command = String::new();
                    field.read_to_string(&mut command)?;
                    payload["arguments"] = Value::String(command);
                }
            }
            // Leave malformed identifiers/labels for the ordinary item's rejection path.
            if !poll
                && ["call_id", "id", "name", "namespace"]
                    .iter()
                    .all(|key| payload[*key].is_null() || payload[*key].is_string())
                && (payload["isError"].is_null() || payload["isError"].is_boolean())
            {
                *payload = super::tool_receipts::call(payload);
            }
        }
        if bad_payload {
            record["payload"] = Value::Bool(false);
        } else if record["payload"]["duplicate_tool_field"] == true {
            // Preserve rejection by the normal borrowed tool parser.
            record["payload"]["name"] = Value::Bool(false);
        }
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        Ok(line)
    }
}

// 第一遍记录工具字段的原始范围，知道工具类型后再读取对应的分类元数据。
#[derive(Default)]
struct FieldPrefix {
    offset: Cell<u64>,
    first: Cell<Option<u8>>,
    probe: Cell<bool>,
    arguments: Cell<Option<(u64, u64)>>,
    input: Cell<Option<(u64, u64)>>,
    output: Cell<Option<(u64, u64)>>,
}

struct PrefixReader<'a, R>(&'a mut R, &'a FieldPrefix);

impl<R: Read> Read for PrefixReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.0.read(buf)?;
        self.1.offset.set(self.1.offset.get() + count as u64);
        if self.1.probe.get() && self.1.first.get().is_none() {
            self.1.first.set(
                buf[..count]
                    .iter()
                    .copied()
                    .find(|b| !b.is_ascii_whitespace() && !matches!(b, b':' | b',')),
            );
        }
        Ok(count)
    }
}

pub(super) fn tool_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function_call"
            | "function_call_output"
            | "custom_tool_call"
            | "custom_tool_call_output"
            | "local_shell_call"
            | "local_shell_call_output"
    )
}

#[derive(Clone, Copy)]
enum Columns<'a> {
    Envelope(&'a str, &'a FieldPrefix),
    Payload(&'a str, &'a FieldPrefix),
    Info,
    Counts,
    HistoryBase,
    Source,
    Subagent,
    ThreadSpawn,
    ThreadSettings,
    Bool,
    Error,
    Text,
    Kind,
    Timestamp,
    Id(&'a str),
    RateLimits,
    Number,
}

impl<'de> DeserializeSeed<'de> for Columns<'_> {
    type Value = Value;
    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<Value, D::Error> {
        de.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Columns<'_> {
    type Value = Value;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON object")
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E>(self, b: bool) -> Result<Value, E> {
        Ok(Value::Bool(b))
    }
    fn visit_i64<E>(self, n: i64) -> Result<Value, E> {
        Ok(if matches!(self, Self::Error) {
            Value::Bool(true)
        } else {
            Value::from(n)
        })
    }
    fn visit_u64<E>(self, n: u64) -> Result<Value, E> {
        Ok(if matches!(self, Self::Error) {
            Value::Bool(true)
        } else {
            Value::from(n)
        })
    }
    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(if matches!(self, Self::Error) {
            Value::Bool(true)
        } else {
            Value::from(value)
        })
    }
    fn visit_str<E>(self, s: &str) -> Result<Value, E> {
        Ok(match self {
            Self::Kind => Value::from(s),
            Self::Timestamp => match chrono::DateTime::parse_from_rfc3339(s) {
                Ok(time) => Value::from(time.to_rfc3339()),
                Err(_) => Value::from(""),
            },
            Self::Id(expected) if s == expected => Value::from(s),
            Self::Text => Value::from(s),
            Self::Bool | Self::Number => Value::from(""),
            Self::Error => Value::Bool(true),
            Self::Source => Value::from(if s.to_ascii_lowercase().contains("subagent") {
                "subagent"
            } else {
                ""
            }),
            _ => Value::Bool(false),
        })
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(if matches!(self, Self::Error) {
            Value::Bool(true)
        } else {
            Value::Array(Vec::new())
        })
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Value, M::Error> {
        if !matches!(
            self,
            Self::Envelope(..)
                | Self::Payload(..)
                | Self::Info
                | Self::Counts
                | Self::HistoryBase
                | Self::Source
                | Self::Subagent
                | Self::ThreadSpawn
                | Self::ThreadSettings
        ) {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            return Ok(if matches!(self, Self::Error) {
                Value::Bool(true)
            } else {
                Value::Object(Default::default())
            });
        }
        let mut fields = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let field = (self, key.as_str());
            let value = match field {
                (Self::Envelope(session, prefix), "payload") => {
                    map.next_value_seed(Self::Payload(session, prefix))?
                }
                (Self::Payload(_, prefix), "arguments" | "input" | "output") => {
                    let start = prefix.offset.get();
                    prefix.first.set(None);
                    prefix.probe.set(true);
                    map.next_value::<IgnoredAny>()?;
                    prefix.probe.set(false);
                    let span = (key == "output" || prefix.first.get() != Some(b'n'))
                        .then_some((start, prefix.offset.get() - start));
                    match key.as_str() {
                        "arguments" => prefix.arguments.set(span),
                        "input" => prefix.input.set(span),
                        _ => prefix.output.set(span),
                    }
                    Value::Null
                }
                (Self::Payload(..), "isError") => map.next_value_seed(Self::Bool)?,
                (Self::Payload(..), "error") => map.next_value_seed(Self::Error)?,
                (Self::Payload(..), "info") => map.next_value_seed(Self::Info)?,
                (Self::Payload(..), "rate_limits") => map.next_value_seed(Self::RateLimits)?,
                (Self::Payload(..), "usage" | "thread_token_usage")
                | (Self::Info, "total_token_usage" | "last_token_usage") => {
                    map.next_value_seed(Self::Counts)?
                }
                (Self::Envelope(..) | Self::Payload(..), "type") => {
                    map.next_value_seed(Self::Kind)?
                }
                (Self::Envelope(..), "timestamp") => map.next_value_seed(Self::Timestamp)?,
                (Self::Payload(session, _), "thread_id") => {
                    map.next_value_seed(Self::Id(session))?
                }
                (Self::Payload(..), "history_base") => map.next_value_seed(Self::HistoryBase)?,
                (Self::Payload(..), "source") => map.next_value_seed(Self::Source)?,
                (Self::Source, "subagent") => map.next_value_seed(Self::Subagent)?,
                (Self::Subagent, "thread_spawn") => map.next_value_seed(Self::ThreadSpawn)?,
                (Self::Payload(..), "thread_settings") => {
                    map.next_value_seed(Self::ThreadSettings)?
                }
                (
                    Self::Payload(..),
                    "id" | "session_id" | "forked_from_id" | "turn_id" | "call_id" | "name"
                    | "namespace",
                )
                | (Self::Payload(..) | Self::ThreadSpawn, "parent_thread_id")
                | (
                    Self::Payload(..) | Self::ThreadSettings,
                    "model_provider" | "modelProvider" | "model",
                )
                | (Self::HistoryBase, "thread_id") => map.next_value_seed(Self::Text)?,
                (Self::Payload(..), "response_id") => map.next_value_seed(Self::Text)?,
                (Self::Envelope(..), "ordinal")
                | (Self::Payload(..), "subagent_history_start_ordinal")
                | (Self::HistoryBase, "end_ordinal_exclusive" | "end_byte_offset")
                | (
                    Self::Counts,
                    "input_tokens"
                    | "output_tokens"
                    | "cached_input_tokens"
                    | "cache_write_input_tokens"
                    | "reasoning_output_tokens"
                    | "total_tokens",
                ) => map.next_value_seed(Self::Number)?,
                _ => {
                    map.next_value::<IgnoredAny>()?;
                    continue;
                }
            };
            if fields.contains_key(&key) {
                if matches!(self, Self::Envelope(..)) {
                    return Err(serde::de::Error::custom("duplicate envelope field"));
                }
                if matches!(self, Self::Payload(..)) {
                    if matches!(
                        key.as_str(),
                        "type" | "id" | "call_id" | "name" | "namespace" | "arguments" | "output"
                    ) {
                        fields.insert("duplicate_tool_field".into(), Value::Bool(true));
                    }
                    if matches!(
                        key.as_str(),
                        "thread_id" | "turn_id" | "response_id" | "usage" | "thread_token_usage"
                    ) {
                        fields.insert("duplicate_terminal".into(), Value::Bool(true));
                    }
                    if key == "type" {
                        fields.insert("duplicate_event_type".into(), Value::Bool(true));
                    }
                    if !matches!(
                        key.as_str(),
                        "thread_id"
                            | "response_id"
                            | "usage"
                            | "thread_token_usage"
                            | "call_id"
                            | "name"
                            | "namespace"
                            | "arguments"
                            | "input"
                            | "output"
                    ) {
                        fields.insert("duplicate_context".into(), Value::Bool(true));
                    }
                }
            }
            fields.insert(key, value);
        }
        Ok(Value::Object(fields))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{FileState, Index, index_budget::Budget};
    use chrono::NaiveDate;
    use serde_json::json;

    #[test]
    fn projection_keeps_context_and_tool_classification_fields() -> anyhow::Result<()> {
        let session = "00000000-0000-4000-8000-000000000001";
        let parent = "00000000-0000-4000-8000-000000000002";
        let large = "x".repeat(1 << 20);
        let rows = [
            json!({"type":"session_meta", "payload":{
                "id":session,"parent_thread_id":parent,"model_provider":"supplier",
                "subagent_history_start_ordinal":2,
                "source":{"subagent":{"thread_spawn":{"parent_thread_id":parent,"prompt":large}}},
                "history_base":{"thread_id":parent,"end_ordinal_exclusive":2,"end_byte_offset":42}
            }}),
            json!({"type":"turn_context","payload":{
                "private":large,"model":"route/model","modelProvider":"supplier-a","turn_id":"turn"
            }}),
            json!({"type":"response_item","payload":{
                "type":"function_call","name":"functions.exec_command","id":"skill",
                "arguments":json!({"body":large,
                    "command":["bash","-lc","cat /skills/fixture/SKILL.md"]}).to_string()
            }}),
            json!({"type":"response_item","payload":{
                "type":"function_call","name":"functions.write_stdin","call_id":"poll",
                "arguments":json!({"chars":large,"session_id":42}).to_string()
            }}),
            json!({"type":"response_item","payload":{
                "type":"function_call_output","call_id":"poll",
                "output":json!({"exit_code":0,"body":large,"content":[
                    {"type":"text","text":"name: fixture\n# Skill"}
                ]}).to_string()
            }}),
        ];
        let projected = rows
            .iter()
            .map(|row| -> anyhow::Result<_> {
                let text = format!("{row}\n");
                let line = super::Spool::new(text.as_bytes(), true)?.finish(
                    std::path::Path::new("ignored"),
                    text.len() as u64,
                    None,
                    session,
                    |_| true,
                )?;
                assert!(
                    !line
                        .windows(100)
                        .any(|window| window == &large.as_bytes()[..100])
                );
                Ok(serde_json::from_slice::<serde_json::Value>(&line)?)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        assert_eq!(
            projected[0]["payload"]["source"]["subagent"]["thread_spawn"]["parent_thread_id"],
            parent
        );
        assert_eq!(
            projected[0]["payload"]["history_base"]["end_byte_offset"],
            42
        );
        assert_eq!(projected[1]["payload"]["modelProvider"], "supplier-a");
        assert_eq!(projected[1]["payload"]["turn_id"], "turn");
        assert_eq!(
            projected[2]["payload"]["arguments"]["skillNames"],
            json!(["fixture"])
        );
        assert_eq!(projected[3]["payload"]["arguments"]["session_id"], 42);
        assert_eq!(projected[4]["payload"]["output"]["exit_code"], 0);
        assert_eq!(
            projected[4]["payload"]["output"]["content"][0]["text"],
            "name: fixture\n# Skill content observed"
        );
        Ok(())
    }

    #[test]
    fn malformed_and_duplicate_fields_match_short_record_diagnostics() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let path = root.join("rollout.jsonl");
        let session = "00000000-0000-4000-8000-000000000001";
        let at = "2026-01-02T12:00:00Z";
        let counts = r#"{"input_tokens":10,"cached_input_tokens":0,"output_tokens":2}"#;
        let counter = format!(
            r#"{{"type":"event_msg","timestamp":"{at}","ordinal":2,"extra":"PAD","payload":{{"type":"token_count","info":{{"total_token_usage":{counts},"last_token_usage":null}}}}}}"#
        );
        let receipt = format!(
            r#"{{"type":"token_usage_record","timestamp":"{at}","ordinal":2,"extra":"PAD","payload":{{"thread_id":"{session}","turn_id":"a","response_id":"ID","usage":{counts},"thread_token_usage":{counts}}}}}"#
        );
        let prefix = format!(
            "{}\n{}\n",
            json!({"type":"session_meta","ordinal":0,"timestamp":at,"payload":{"id":session}}),
            json!({"type":"turn_context","ordinal":1,"timestamp":at,"payload":{"turn_id":"a"}})
        );
        let cutoff = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let big = "x".repeat(1100 << 10);
        for row in [
            counter.replace(
                r#""input_tokens":10"#,
                r#""input_tokens":1,"input_tokens":10"#,
            ),
            counter.replace(r#""input_tokens":10"#, r#""input_tokens":[1,2]"#),
            counter.replace(
                r#""type":"token_count""#,
                r#""type":"token_count","type":"token_count""#,
            ),
            counter.replace(r#""ordinal":2"#, r#""ordinal":0,"ordinal":2"#),
            receipt.replace(r#""turn_id":"a""#, r#""turn_id":"a","turn_id":"a""#),
            receipt,
        ] {
            let parse = |padding: &str, id: &str| -> anyhow::Result<_> {
                std::fs::write(&path, &prefix)?;
                let mut state = FileState::default();
                assert!(state.read_with_budget(
                    &path,
                    cutoff,
                    &mut Budget::new(std::iter::empty())
                )?);
                let text = row.replace("PAD", padding).replace("ID", id) + "\n";
                state.offset += text.len() as u64;
                if padding.is_empty() {
                    state.accept(text.as_bytes(), cutoff);
                } else {
                    let projected = super::Spool::new(text.as_bytes(), true)?.finish(
                        &path,
                        state.offset,
                        None,
                        session,
                        |_| false,
                    )?;
                    state.accept_record(&projected, cutoff, text.len() as u64, true);
                }
                Ok((
                    state.issues,
                    state.invalid_counts,
                    state.rollout_out_of_order,
                    state.rollout_extent.map(|(_, ordinal, _)| ordinal),
                    state
                        .events
                        .into_iter()
                        .map(|e| (e.id, e.total, e.delta))
                        .collect::<Vec<_>>(),
                ))
            };
            let id = "x".repeat(257);
            assert_eq!(parse("", &id)?, parse(&big, &id)?, "{row}");
        }
        Ok(())
    }

    #[test]
    fn metered_fields_after_large_values_survive_plain_and_compressed_rounds() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let session = "00000000-0000-4000-8000-000000000001";
        let at = chrono::Local::now() - chrono::Duration::minutes(5);
        let timestamp = at.to_rfc3339();
        let big = "x".repeat(super::super::MAX_LINE + 64);
        let usage = json!({"input_tokens":10,"cached_input_tokens":0,"output_tokens":2});
        let rows = [
            json!({"type":"session_meta","ordinal":0,"timestamp":timestamp,"payload":{"id":session}}),
            json!({"type":"turn_context","ordinal":1,"timestamp":timestamp,"payload":{"turn_id":"a"}}),
            json!({"large":big,"payload":{"response_id":"receipt-fixture","thread_id":session,
                "turn_id":"a","usage":usage,"thread_token_usage":usage},"type":"token_usage_record","timestamp":timestamp,"ordinal":2}),
            json!({"type":"event_msg","payload":{"large":big,"type":"token_count","info":{
                "last_token_usage":usage,"total_token_usage":usage}},"timestamp":(at+chrono::Duration::seconds(1)).to_rfc3339(),"ordinal":3}),
        ];
        let lines: Vec<_> = rows.iter().map(|value| format!("{value}\n")).collect();
        let first = (lines[0].len() + lines[1].len()) as u64;
        let second = first + lines[2].len() as u64;
        let end = second + lines[3].len() as u64;
        let text = lines.concat();
        let cutoff = at.date_naive();
        for compressed in [false, true] {
            let home = root.join(if compressed { "compressed" } else { "plain" });
            let sessions = home.join("sessions");
            std::fs::create_dir_all(&sessions)?;
            let path = sessions.join(if compressed {
                "rollout-fixture.jsonl.zst"
            } else {
                "rollout-fixture.jsonl"
            });
            if compressed {
                std::fs::write(
                    &path,
                    zstd::stream::encode_all(text.trim_end().as_bytes(), 1)?,
                )?;
            } else {
                std::fs::write(&path, text.as_bytes())?;
            }
            let mut state = FileState::default();
            let mut complete = false;
            for round in 0..16 {
                let mut budget = Budget::new(std::iter::empty());
                budget.read_left = 4 << 20;
                if state.read_with_budget(&path, cutoff, &mut budget)? {
                    assert!(round >= 3);
                    complete = true;
                    break;
                }
            }
            assert!(complete);
            assert_eq!(state.issues, 0);
            // Both immediate pairing and the persisted terminal observer produce one resolved usage.
            let mut index = Index::default();
            index.files.insert(path, state);
            let snapshot = index.update_with_request_log(&home, &home.join("requests.jsonl"));
            assert_eq!(snapshot.events.len(), 1);
            assert_eq!(
                snapshot.events[0]
                    .native_response_id
                    .as_ref()
                    .unwrap()
                    .id
                    .as_ref(),
                "receipt-fixture"
            );
            assert_eq!(snapshot.events[0].total.total_tokens, 12);
            assert_eq!(
                snapshot.events[0].rollout_position,
                Some((3, second, end - u64::from(compressed)))
            );
        }
        let path = root.join("rollout-malformed.jsonl");
        std::fs::write(
            &path,
            format!(
                "{}{}{}?\n{}",
                lines[0],
                lines[1],
                lines[2].trim_end(),
                lines[3]
            ),
        )?;
        let mut state = FileState::default();
        for _ in 0..16 {
            if state.read_with_budget(&path, cutoff, &mut Budget::new(std::iter::empty()))? {
                break;
            }
        }
        assert_eq!(state.issues, 1);
        assert_eq!(state.events.len(), 1);
        assert!(state.events[0].native_response_id.is_none());
        Ok(())
    }
}
