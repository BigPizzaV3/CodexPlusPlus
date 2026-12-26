//! SSE 事件分帧与流式 UTF-8 增量解码的共享工具。
//!
//! `protocol_proxy`、`anthropic_bridge` 等协议转换路径共用本模块，
//! 避免各处重复实现边界扫描、多行 `data:` 替换或 UTF-8 残片处理。

/// 兼容站可能使用 done，或只在事件名、响应状态之一标记截断。
pub(crate) fn responses_event_type<'a>(
    kind: &'a str,
    event_name: Option<&str>,
    status: Option<&str>,
) -> &'a str {
    match kind {
        "response.completed" | "response.done"
            if status == Some("incomplete") || event_name == Some("response.incomplete") =>
        {
            "response.incomplete"
        }
        "response.done" => "response.completed",
        _ => kind,
    }
}

/// 把任意网络字节片段安全追加到 UTF-8 字符串缓冲：
/// 跨块截断的多字节字符暂存进 `remainder`，待下一块补齐；
/// 真正非法的字节序列替换为 U+FFFD 后继续解码后续有效字节。
pub(crate) fn append_utf8_safe(buffer: &mut String, remainder: &mut Vec<u8>, chunk: &[u8]) {
    if chunk.is_empty() {
        return;
    }
    let mut combined = Vec::new();
    if !remainder.is_empty() {
        combined.extend_from_slice(remainder);
        remainder.clear();
    }
    combined.extend_from_slice(chunk);

    let mut rest: &[u8] = &combined;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                buffer.push_str(text);
                break;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                if valid > 0 {
                    buffer.push_str(std::str::from_utf8(&rest[..valid]).unwrap_or_default());
                }
                match error.error_len() {
                    Some(invalid_len) => {
                        buffer.push('\u{FFFD}');
                        rest = &rest[valid + invalid_len..];
                    }
                    None => {
                        remainder.extend_from_slice(&rest[valid..]);
                        break;
                    }
                }
            }
        }
    }
}

/// 在字节切片中从 `from` 起查找第一个完整 SSE 事件边界，返回分隔符之后的字节下标。
/// 支持 `\n\n`、`\r\n\r\n` 以及混合换行 `\n\r\n`。
pub(crate) fn next_sse_boundary_bytes(bytes: &[u8], from: usize) -> Option<usize> {
    let mut index = from;
    while index < bytes.len() {
        if bytes[index] == b'\n' {
            if bytes.get(index + 1) == Some(&b'\n') {
                return Some(index + 2);
            }
            if bytes.get(index + 1) == Some(&b'\r') && bytes.get(index + 2) == Some(&b'\n') {
                return Some(index + 3);
            }
        }
        index += 1;
    }
    None
}

/// 在字符串缓冲中查找第一个完整 SSE 事件边界，返回 `(block_len, delimiter_len)`。
/// `buffer[..block_len]` 为去掉末尾空行分隔符的事件正文，`block_len + delimiter_len` 为下一事件起点。
pub(crate) fn next_sse_boundary(buffer: &str) -> Option<(usize, usize)> {
    let bytes = buffer.as_bytes();
    let end = next_sse_boundary_bytes(bytes, 0)?;
    if end >= 4 && &bytes[end - 4..end] == b"\r\n\r\n" {
        Some((end - 4, 4))
    } else if end >= 3
        && (&bytes[end - 3..end] == b"\n\r\n" || &bytes[end - 3..end] == b"\r\n\n")
    {
        Some((end - 3, 3))
    } else {
        Some((end - 2, 2))
    }
}

/// 从字符串缓冲头部取出一个完整 SSE 事件块（不含末尾空行分隔符）并推进缓冲。
pub(crate) fn take_sse_block(buffer: &mut String) -> Option<String> {
    let (index, delimiter_len) = next_sse_boundary(buffer)?;
    let block = buffer[..index].to_string();
    buffer.drain(..index + delimiter_len);
    Some(block)
}

/// 剥离 SSE 行前缀 `<field>:` 及规范允许的单个前导空格。
pub(crate) fn strip_sse_field<'a>(line: &'a str, field: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(field)?.strip_prefix(':')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

/// 用新的单行 JSON 替换 SSE 事件块里的 `data:` 字段，保留 `event:`/`id:` 等其它行与换行风格。
/// 多行 `data:` 块在替换第一行后会跳过其余 `data:` 行，避免拼出非法 JSON。
pub(crate) fn replace_sse_data_line(event_str: &str, new_data_json: &str) -> String {
    replace_sse_fields(event_str, None, new_data_json)
}

/// 改写终态时同时更新事件名和正文，保留重连所需的 id、retry 以及其它行。
pub(crate) fn replace_sse_fields(
    event_str: &str,
    new_event: Option<&str>,
    new_data_json: &str,
) -> String {
    let ends_crlf = event_str.ends_with("\r\n\r\n");
    let line_ending = if ends_crlf { "\r\n" } else { "\n" };
    let body = event_str.trim_end_matches(['\r', '\n']);
    let mut result = String::with_capacity(event_str.len() + new_data_json.len());
    if let Some(name) = new_event {
        result.push_str("event: ");
        result.push_str(name);
        result.push_str(line_ending);
    }
    let mut data_replaced = false;
    for line in body.lines() {
        if new_event.is_some() && strip_sse_field(line, "event").is_some() {
            continue;
        }
        if strip_sse_field(line, "data").is_some() {
            if !data_replaced {
                let prefix = if line.starts_with("data: ") {
                    "data: "
                } else {
                    "data:"
                };
                result.push_str(prefix);
                result.push_str(new_data_json);
                result.push_str(line_ending);
                data_replaced = true;
            }
            // 多行 data: 已合并进新的 JSON，其余 data: 行必须丢弃。
        } else {
            result.push_str(line);
            result.push_str(line_ending);
        }
    }
    result.push_str(line_ending);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_utf8_safe_handles_split_and_invalid_bytes() {
        let mut buf = String::new();
        let mut rem = Vec::new();
        // 合法多字节字符“🦀”(F0 9F A6 80) 按字节拆开
        append_utf8_safe(&mut buf, &mut rem, &[0xF0, 0x9F]);
        assert!(buf.is_empty());
        assert_eq!(rem, vec![0xF0, 0x9F]);
        append_utf8_safe(&mut buf, &mut rem, &[0xA6, 0x80]);
        assert_eq!(buf, "🦀");
        assert!(rem.is_empty());

        // 非法字节后紧跟截断的中文字符“中”(E4 B8 AD)
        buf.clear();
        append_utf8_safe(&mut buf, &mut rem, &[0xFF, 0xE4, 0xB8]);
        assert_eq!(buf, "\u{FFFD}");
        assert_eq!(rem, vec![0xE4, 0xB8]);
        append_utf8_safe(&mut buf, &mut rem, &[0xAD]);
        assert_eq!(buf, "\u{FFFD}中");
        assert!(rem.is_empty());
    }

    #[test]
    fn next_sse_boundary_handles_lf_crlf_and_mixed() {
        assert_eq!(next_sse_boundary("data: {}\n\ntail"), Some((8, 2)));
        assert_eq!(next_sse_boundary("data: {}\r\n\r\ntail"), Some((8, 4)));
        assert_eq!(next_sse_boundary("data: {}\n\r\ntail"), Some((8, 3)));
        assert_eq!(next_sse_boundary("data: {}\r\n\ntail"), Some((8, 3)));
        assert_eq!(next_sse_boundary("data: partial"), None);
    }

    #[test]
    fn take_sse_block_drains_events_in_order() {
        let mut buf = "event: a\ndata: 1\n\ndata: 2\r\n\r\npartial".to_string();
        assert_eq!(take_sse_block(&mut buf).as_deref(), Some("event: a\ndata: 1"));
        assert_eq!(take_sse_block(&mut buf).as_deref(), Some("data: 2"));
        assert_eq!(take_sse_block(&mut buf), None);
        assert_eq!(buf, "partial");
    }

    #[test]
    fn strip_sse_field_strips_optional_single_space() {
        assert_eq!(strip_sse_field("data: {\"a\":1}", "data"), Some("{\"a\":1}"));
        assert_eq!(strip_sse_field("data:{\"a\":1}", "data"), Some("{\"a\":1}"));
        assert_eq!(strip_sse_field("data:  indented", "data"), Some(" indented"));
        assert_eq!(strip_sse_field("event: ping", "data"), None);
    }

    #[test]
    fn replace_sse_data_line_collapses_multiline_data_and_preserves_style() {
        let multiline = "event: response.output_item.done\nid: 7\ndata: {\"a\":\ndata: 1}\n\n";
        let replaced = replace_sse_data_line(multiline, "{\"a\":2}");
        assert_eq!(
            replaced,
            "event: response.output_item.done\nid: 7\ndata: {\"a\":2}\n\n"
        );

        let crlf = "event: test\r\ndata:{\"old\":1}\r\ndata:{\"extra\":2}\r\n\r\n";
        let replaced_crlf = replace_sse_data_line(crlf, "{\"new\":3}");
        assert_eq!(replaced_crlf, "event: test\r\ndata:{\"new\":3}\r\n\r\n");
    }
}
