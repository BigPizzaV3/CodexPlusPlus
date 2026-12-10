use serde_json::{Value, json};
use std::io::{self, BufRead, Read, Seek, SeekFrom};

const MAX_METADATA_LINE_BYTES: u64 = 2048;
const MAX_SKILL_NAME_BYTES: usize = 256;

pub(super) fn receipt_text(
    input: &mut dyn BufRead,
    skill: bool,
    skill_names_left: &mut usize,
) -> io::Result<Value> {
    let mut evidence = String::new();
    let mut header = true;
    let mut first = true;
    let mut heading = false;
    let mut wall = None;
    let mut line = Vec::new();
    loop {
        if first || !header {
            skip_delimiters(input, false)?;
        }
        // The longest receipt marker fits in this probe. Read the remaining line only for its value.
        line.clear();
        if input.take(48).read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let mut complete = line.ends_with(b"\n") || line.len() < 48;
        let sample = String::from_utf8_lossy(&line);
        let sample = sample.trim_end();
        let metadata = header
            .then(|| {
                [
                    "Wall time: ",
                    "Process running with session ID ",
                    "Process exited with code ",
                ]
                .into_iter()
                .find(|prefix| sample.starts_with(prefix))
            })
            .flatten();
        let skill_name = skill && sample.trim_start().starts_with("name:");
        if metadata.is_some() || skill_name {
            if !complete {
                input
                    .take(MAX_METADATA_LINE_BYTES - line.len() as u64)
                    .read_until(b'\n', &mut line)?;
                complete = line.ends_with(b"\n") || (line.len() as u64) < MAX_METADATA_LINE_BYTES;
            }
            let sample = std::str::from_utf8(&line).ok().filter(|_| complete);
            if let Some(marker) = metadata {
                let value = sample
                    .and_then(|line| line.trim_end_matches(['\r', '\n']).strip_prefix(marker));
                match marker {
                    "Wall time: " => {
                        if let Some(seconds) = value
                            .and_then(|value| value.strip_suffix(" seconds"))
                            .and_then(|number| number.parse::<f64>().ok())
                            && seconds.is_finite()
                            && seconds >= 0.0
                        {
                            wall = Some(seconds);
                        }
                    }
                    "Process running with session ID " => {
                        if let Some(id) = value
                            .and_then(|value| value.split_whitespace().next())
                            .filter(|number| number.bytes().all(|b| b.is_ascii_digit()))
                            .and_then(|number| number.parse::<u64>().ok())
                        {
                            if let Some(seconds) = wall {
                                evidence.push_str(&format!("Wall time: {seconds} seconds\n"));
                            }
                            evidence.push_str(&format!("{marker}{id}\n"));
                        }
                        header = false;
                    }
                    _ => {
                        if let Some(code) = value
                            .and_then(|value| value.split_whitespace().next())
                            .and_then(|number| number.parse::<i32>().ok())
                        {
                            if let Some(seconds) = wall {
                                evidence.push_str(&format!("Wall time: {seconds} seconds\n"));
                            }
                            evidence.push_str(&format!("{marker}{code}\n"));
                        }
                        header = false;
                    }
                }
            } else {
                if let Some(name) = sample
                    .and_then(|line| line.trim().strip_prefix("name:"))
                    .map(|name| name.trim().trim_matches(['\'', '"']))
                    .filter(|name| {
                        !name.is_empty()
                            && name.len() <= MAX_SKILL_NAME_BYTES
                            && *skill_names_left > 0
                            && name
                                .chars()
                                .all(|c| c.is_alphanumeric() || "._-:".contains(c))
                    })
                {
                    *skill_names_left -= 1;
                    evidence.push_str("name: ");
                    evidence.push_str(name);
                    evidence.push('\n');
                }
                header = false;
            }
        } else if header
            && (sample.starts_with("Chunk ID:") || sample.starts_with("Original token count:"))
        {
            // Header framing carries no activity data.
        } else {
            if first && super::super::tool_receipts::failed_text(sample) {
                evidence.push_str("Error: tool execution failed\n");
            } else if first
                && [
                    "status is unknown",
                    "outcome is unknown",
                    "did not complete",
                ]
                .iter()
                .any(|s| sample.to_ascii_lowercase().starts_with(s))
            {
                return Ok(json!({"status":"unknown"}));
            }
            heading |= skill
                && (sample.starts_with("# ")
                    || sample.starts_with("## ")
                    || complete && sample == "---");
            header = false;
        }
        if !header && !skill {
            break;
        }
        if !complete {
            input.skip_until(b'\n')?;
        }
        first = false;
    }
    if heading {
        evidence.push_str("# Skill content observed");
    }
    if evidence.ends_with('\n') {
        evidence.pop();
    }
    Ok(Value::String(evidence))
}

pub(super) fn skip_delimiters(input: &mut dyn BufRead, colon: bool) -> io::Result<()> {
    loop {
        let buffer = input.fill_buf()?;
        let len = buffer
            .iter()
            .take_while(|&&b| b.is_ascii_whitespace() || colon && matches!(b, b':' | b','))
            .count();
        let finished = len < buffer.len() || buffer.is_empty();
        input.consume(len);
        if finished {
            return Ok(());
        }
    }
}

// 原生 function_call 的 arguments 通常是一层 JSON 字符串。分块解码后，
// 内层 serde 可以直接跳过 chars、补丁正文等字段，不需要复制整个外层字符串。
pub(super) struct JsonStringContents<R> {
    input: R,
    escape: [u8; 4],
    escape_start: usize,
    escape_end: usize,
    done: bool,
}

impl<R: BufRead> JsonStringContents<R> {
    pub(super) fn new(input: R) -> Self {
        Self {
            input,
            escape: [0; 4],
            escape_start: 0,
            escape_end: 0,
            done: false,
        }
    }
}

impl<R: BufRead + Seek> JsonStringContents<R> {
    // Only record positions between complete characters.
    pub(super) fn bookmark(&mut self) -> io::Result<Option<u64>> {
        if self.escape_start != self.escape_end || self.done {
            return Ok(None);
        }
        self.input.stream_position().map(Some)
    }

    pub(super) fn restart(&mut self, position: u64) -> io::Result<()> {
        self.input.seek(SeekFrom::Start(position))?;
        self.escape_start = 0;
        self.escape_end = 0;
        self.done = false;
        Ok(())
    }
}

fn hex_quad(input: &mut impl BufRead) -> io::Result<u32> {
    let mut code = 0;
    for _ in 0..4 {
        let digit = input
            .fill_buf()?
            .first()
            .and_then(|byte| char::from(*byte).to_digit(16))
            .ok_or(io::ErrorKind::InvalidData)?;
        input.consume(1);
        code = code * 16 + digit;
    }
    Ok(code)
}

impl<R: BufRead> Read for JsonStringContents<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() || self.done {
            return Ok(0);
        }
        let mut n = 0;
        while n < output.len() {
            if self.escape_start < self.escape_end {
                let count = (self.escape_end - self.escape_start).min(output.len() - n);
                output[n..n + count]
                    .copy_from_slice(&self.escape[self.escape_start..self.escape_start + count]);
                self.escape_start += count;
                n += count;
                continue;
            }
            let buffer = self.input.fill_buf()?;
            let Some(&first) = buffer.first() else {
                return Err(io::ErrorKind::UnexpectedEof.into());
            };
            match first {
                b'"' => {
                    self.input.consume(1);
                    self.done = true;
                    break;
                }
                b'\\' => {
                    let mut escaped = [0; 2];
                    self.input.read_exact(&mut escaped)?;
                    let code = match escaped[1] {
                        b'"' | b'\\' | b'/' => escaped[1] as u32,
                        b'b' => 8,
                        b'f' => 12,
                        b'n' => 10,
                        b'r' => 13,
                        b't' => 9,
                        b'u' => {
                            let high = hex_quad(&mut self.input)?;
                            if (0xd800..=0xdbff).contains(&high) {
                                for expected in b"\\u" {
                                    if self.input.fill_buf()?.first() != Some(expected) {
                                        return Err(io::ErrorKind::InvalidData.into());
                                    }
                                    self.input.consume(1);
                                }
                                let low = hex_quad(&mut self.input)?;
                                if !(0xdc00..=0xdfff).contains(&low) {
                                    return Err(io::ErrorKind::InvalidData.into());
                                }
                                0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00)
                            } else {
                                high
                            }
                        }
                        _ => return Err(io::ErrorKind::InvalidData.into()),
                    };
                    let ch = char::from_u32(code).ok_or(io::ErrorKind::InvalidData)?;
                    self.escape_start = 0;
                    self.escape_end = ch.encode_utf8(&mut self.escape).len();
                }
                _ => {
                    let take = buffer.len().min(output.len() - n);
                    let take = buffer[..take]
                        .iter()
                        .position(|&b| b == b'\\' || b == b'"' || b < 0x20)
                        .unwrap_or(take);
                    if take == 0 {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    output[n..n + take].copy_from_slice(&buffer[..take]);
                    self.input.consume(take);
                    n += take;
                }
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn string_contents_decodes_escapes_across_small_reads() -> io::Result<()> {
        let raw = r#"line\nquote\"slash\\tab\t\u00e9\uD83D\uDE00""#;
        let mut reader = JsonStringContents::new(Cursor::new(raw.as_bytes()));
        let mut bytes = Vec::new();
        let mut part = [0; 1];
        while reader.read(&mut part)? != 0 {
            bytes.extend_from_slice(&part);
        }
        assert_eq!(
            bytes,
            serde_json::from_str::<String>(&format!("\"{raw}"))?.as_bytes()
        );
        Ok(())
    }

    #[test]
    fn incomplete_unicode_character_stops_at_quote() {
        let raw = r#"\uD800""#;
        let mut reader = JsonStringContents::new(Cursor::new(raw.as_bytes()));
        assert_eq!(
            reader.read(&mut [0; 4]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(reader.input.fill_buf().unwrap(), b"\"");
    }

    #[test]
    fn receipt_time_requires_the_complete_line() -> io::Result<()> {
        for (time, expected) in [
            (
                "0.5 seconds",
                "Wall time: 0.5 seconds\nProcess exited with code 0",
            ),
            ("0.5 seconds total", "Process exited with code 0"),
        ] {
            let content = format!(
                "Chunk ID: fixture\r\nWall time: {time}\r\nProcess exited with code 0\r\nOutput:\r\n"
            );
            assert_eq!(
                receipt_text(&mut Cursor::new(content), false, &mut 64)?,
                expected
            );
        }
        Ok(())
    }
}
