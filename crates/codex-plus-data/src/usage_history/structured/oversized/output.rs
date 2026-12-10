use super::{
    FieldPrefix, PrefixReader,
    argument_reader::{JsonStringContents, receipt_text, skip_delimiters},
};
use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

const MAX_RECEIPT_DEPTH: usize = 12;
const MAX_RECEIPT_NODES: usize = 8192;
const MAX_RECEIPT_ARRAY_ITEMS: usize = 512;
const MAX_RECEIPT_SKILLS: usize = 64;
const MAX_BOOKMARKS: usize = 2048;

struct ProjectionBudget {
    nodes_left: usize,
    skill_names_left: usize,
}

// Values may precede their type or contain an entire document. Locate first, then read
// just the fields that the receipt format allows to contribute evidence.
type Span = (u64, u64);
pub(in crate::usage_history::structured) enum Fields {
    Object(BTreeMap<String, Span>),
    Array(Vec<Span>),
}

impl<'de> Visitor<'de> for &FieldPrefix {
    type Value = Fields;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a structured tool result")
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Fields, M::Error> {
        let mut fields = std::collections::BTreeMap::new();
        while let Some(key) = self.bounded(super::MAX_METADATA_FIELD_BYTES as u64, || {
            map.next_key::<String>()
        })? {
            let start = self.offset.get();
            map.next_value::<IgnoredAny>()?;
            if matches!(
                key.as_str(),
                "success"
                    | "isError"
                    | "error"
                    | "exit_code"
                    | "exitCode"
                    | "status"
                    | "type"
                    | "text"
                    | "content"
            ) {
                fields.insert(key, (start, self.offset.get() - start));
            }
        }
        Ok(Fields::Object(fields))
    }
    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Fields, S::Error> {
        let mut fields = Vec::new();
        loop {
            let start = self.offset.get();
            self.first.set(None);
            self.probe.set(true);
            let next = seq.next_element::<IgnoredAny>()?;
            self.probe.set(false);
            if next.is_none() {
                break;
            }
            if fields.len() < MAX_RECEIPT_ARRAY_ITEMS
                && matches!(self.first.get(), Some(b'[' | b'{' | b'"'))
            {
                fields.push((start, self.offset.get() - start));
            }
        }
        Ok(Fields::Array(fields))
    }
}

pub(super) trait ReceiptSource: Read + Seek {}
impl<R: Read + Seek> ReceiptSource for R {}

// JSON strings may themselves contain structured results. Revisit their encoded
// bytes via the original source, remembering offsets at field boundaries.
struct DecodedString<'a> {
    input: JsonStringContents<BufReader<&'a mut dyn ReceiptSource>>,
    position: u64,
    bookmarks: BTreeMap<u64, u64>,
}

impl<'a> DecodedString<'a> {
    fn new(source: &'a mut dyn ReceiptSource, start: u64) -> io::Result<Self> {
        source.seek(SeekFrom::Start(start))?;
        Ok(Self {
            input: JsonStringContents::new(BufReader::new(source)),
            position: 0,
            bookmarks: BTreeMap::from([(0, start)]),
        })
    }

    fn remember(&mut self) -> io::Result<()> {
        if self.bookmarks.len() < MAX_BOOKMARKS
            && !self.bookmarks.contains_key(&self.position)
            && let Some(raw) = self.input.bookmark()?
        {
            self.bookmarks.insert(self.position, raw);
        }
        Ok(())
    }
}

impl Read for DecodedString<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.input.read(buf)?;
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for DecodedString<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let target = match position {
            SeekFrom::Start(target) => target,
            SeekFrom::Current(0) => return Ok(self.position),
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        if target == self.position {
            return Ok(target);
        }
        self.remember()?;
        let (&offset, &raw) = self.bookmarks.range(..=target).next_back().unwrap();
        if target < self.position || offset > self.position {
            self.input.restart(raw)?;
            self.position = offset;
        }
        let remaining = target - self.position;
        io::copy(&mut (&mut *self).take(remaining), &mut io::sink())?;
        if self.position != target {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.remember()?;
        Ok(target)
    }
}

fn field(
    source: &mut dyn ReceiptSource,
    (start, len): Span,
) -> io::Result<BufReader<io::Take<&mut dyn ReceiptSource>>> {
    source.seek(SeekFrom::Start(start))?;
    let mut input = BufReader::new(source.take(len));
    skip_delimiters(&mut input, true)?;
    Ok(input)
}

pub(super) fn project<R: Read + Seek>(
    source: &mut R,
    start: u64,
    len: u64,
    skill: bool,
) -> io::Result<Value> {
    project_value(
        source,
        start,
        len,
        skill,
        0,
        &mut ProjectionBudget {
            nodes_left: MAX_RECEIPT_NODES,
            skill_names_left: MAX_RECEIPT_SKILLS,
        },
    )
}

fn project_value(
    source: &mut dyn ReceiptSource,
    start: u64,
    len: u64,
    skill: bool,
    depth: usize,
    budget: &mut ProjectionBudget,
) -> io::Result<Value> {
    if depth > MAX_RECEIPT_DEPTH || budget.nodes_left == 0 {
        return Ok(Value::Null);
    }
    budget.nodes_left -= 1;
    let mut input = field(source, (start, len))?;
    let shape = input.fill_buf()?.first().copied();
    let base = start + len - input.get_ref().limit() - input.buffer().len() as u64;
    if shape == Some(b'"') {
        input.consume(1);
        let mut text = BufReader::new(JsonStringContents::new(input));
        skip_delimiters(&mut text, false)?;
        if matches!(text.fill_buf()?.first(), Some(b'{' | b'[')) {
            drop(text);
            let mut decoded = DecodedString::new(source, base + 1)?;
            // Decoding cannot expand the enclosing JSON byte range.
            match project_value(&mut decoded, 0, len, skill, depth + 1, budget) {
                Ok(value) => return Ok(value),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    decoded.rewind()?;
                    return receipt_text(
                        &mut BufReader::new(decoded),
                        skill,
                        &mut budget.skill_names_left,
                    );
                }
                Err(error) => return Err(error),
            }
        }
        return receipt_text(&mut text, skill, &mut budget.skill_names_left);
    }
    if !matches!(shape, Some(b'{' | b'[')) {
        return Ok(Value::Null);
    }
    let positions = FieldPrefix::default();
    let mut de = serde_json::Deserializer::from_reader(PrefixReader(&mut input, &positions));
    let fields = serde::Deserializer::deserialize_any(&mut de, &positions)?;
    de.end()?;
    match fields {
        Fields::Array(spans) => {
            let mut results = Vec::new();
            for (at, length) in spans {
                if budget.nodes_left == 0 {
                    break;
                }
                let part = project_value(source, base + at, length, skill, depth + 1, budget)?;
                if !part.is_null() && part.as_str() != Some("") {
                    results.push(part);
                }
            }
            Ok(Value::Array(results))
        }
        Fields::Object(mut fields) => {
            let mut result = Map::new();
            for key in [
                "isError",
                "success",
                "error",
                "exit_code",
                "exitCode",
                "status",
                "type",
            ] {
                let Some((offset, length)) = fields.remove(key) else {
                    continue;
                };
                let mut input = field(source, (base + offset, length))?;
                let first = input.fill_buf()?.first().copied();
                let value = match (key, first) {
                    ("isError" | "success", Some(b't' | b'f')) => json!(first == Some(b't')),
                    ("error", Some(b'"' | b'{' | b'[' | b't' | b'0'..=b'9' | b'-')) => {
                        Value::Bool(true)
                    }
                    ("exit_code" | "exitCode", Some(b'0'..=b'9' | b'-')) => {
                        let value: serde_json::Result<i64> = serde::Deserialize::deserialize(
                            &mut serde_json::Deserializer::from_reader(input),
                        );
                        match value {
                            Ok(code) => Value::from(code),
                            Err(error) if error.is_io() => return Err(error.into()),
                            Err(_) => continue,
                        }
                    }
                    ("status" | "type", Some(b'"')) => {
                        input.consume(1);
                        let allowed: &[&str] = if key == "type" {
                            &["text", "input_text", "output_text"]
                        } else {
                            &[
                                "success",
                                "completed",
                                "failed",
                                "error",
                                "cancelled",
                                "canceled",
                                "interrupted",
                                "unknown",
                                "pending",
                                "running",
                                "in_progress",
                            ]
                        };
                        let mut keyword = Vec::new();
                        JsonStringContents::new(input)
                            .take(allowed.iter().map(|s| s.len()).max().unwrap() as u64 + 1)
                            .read_to_end(&mut keyword)?;
                        let Some(word) = allowed.iter().find(|word| word.as_bytes() == keyword)
                        else {
                            continue;
                        };
                        json!(word)
                    }
                    _ => continue,
                };
                result.insert(key.into(), value);
            }
            if result.contains_key("type")
                && let Some((at, n)) = fields.get("text")
            {
                result.insert(
                    "text".into(),
                    project_value(source, base + at, *n, skill, depth + 1, budget)?,
                );
            }
            if let Some((at, n)) = fields.get("content")
                && field(source, (base + at, *n))?.fill_buf()?.first() == Some(&b'[')
            {
                result.insert(
                    "content".into(),
                    project_value(source, base + at, *n, skill, depth + 1, budget)?,
                );
            }
            Ok(Value::Object(result))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_encoded_receipt_keeps_late_status_and_skill_evidence() -> anyhow::Result<()> {
        let body = "quoted \"output\" \u{1f600}\n".repeat(9_000);
        let nested = json!({"body":body,"exit_code":0,"content":[
            {"text":"name: fixture\n# Skill","type":"text"}
        ]});
        let receipt = json!({"content":[{"text":nested.to_string(),"type":"text"}],
            "body":body,"success":true});
        let encoded = serde_json::to_string(&receipt.to_string())?;
        let result = project(
            &mut io::Cursor::new(encoded.as_bytes()),
            0,
            encoded.len() as u64,
            true,
        )?;
        assert_eq!(result["success"], true);
        let nested = &result["content"][0]["text"];
        assert_eq!(nested["exit_code"], 0);
        assert_eq!(
            nested["content"][0]["text"],
            "name: fixture\n# Skill content observed"
        );
        assert!(!result.to_string().contains("quoted"));
        Ok(())
    }

    #[test]
    fn projection_bounds_retained_skill_names_across_result_parts() -> anyhow::Result<()> {
        let receipt = serde_json::to_string(
            &(0..MAX_RECEIPT_SKILLS + 2)
                .map(|id| json!({"type":"text", "text":format!("name: skill-{id}\n# Skill")}))
                .collect::<Vec<_>>(),
        )?;
        let result = project(
            &mut io::Cursor::new(receipt.as_bytes()),
            0,
            receipt.len() as u64,
            true,
        )?;
        let text = result.to_string();
        assert_eq!(text.matches("name: skill-").count(), MAX_RECEIPT_SKILLS);
        assert!(text.contains("skill-63"));
        Ok(())
    }
}
