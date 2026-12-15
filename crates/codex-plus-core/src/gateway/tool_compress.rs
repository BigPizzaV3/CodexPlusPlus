//! 网关工具输出压缩（Token 节流，灵感来自 RTK）。
//!
//! 可选开启（默认关闭），在请求发往上游前对历史工具返回的大段冗长输出做结构保留式压缩：
//! 1. 清理 ANSI 转义序列与 `\r` 进度条覆盖；
//! 2. 折叠连续 3 行及以上的空行；
//! 3. 压缩 unified git diff 中过长的未改动上下文行，完整保留所有变更行与 hunk 头；
//! 4. 压缩 Cargo / Jest / Vitest / Pytest / Go 测试日志中重复的通过行，完整保留失败、报错与汇总；
//! 5. 折叠文件列表中连续的 `node_modules/`、`target/`、`.git/`、`dist/`、`__pycache__/` 路径；
//! 6. 若仍超过阈值且行数过多，则保留首尾行并标注中间省略的行数与字符数。
//!
//! 默认仅作用于保守白名单里的命令/搜索类工具，避免误截断 `read_file` / `Read` 等文件读取内容。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 默认允许压缩的工具名白名单（保守策略：仅覆盖命令执行与搜索列举类工具，不含文件读取）。
pub const DEFAULT_ALLOW_TOOLS: &[&str] = &[
    "bash",
    "shell",
    "exec_command",
    "run_command",
    "terminal",
    "execute_command",
    "grep",
    "ripgrep",
    "rg",
    "find",
    "glob",
    "search",
    "grep_search",
    "find_by_name",
    "command_status",
];

const DEFAULT_MIN_CHARS: usize = 4000;
const MIN_CHARS_LOWER: usize = 500;
const MIN_CHARS_UPPER: usize = 200_000;

const DEFAULT_HEAD_LINES: usize = 40;
const DEFAULT_TAIL_LINES: usize = 30;
const KEEP_LINES_LOWER: usize = 5;
const KEEP_LINES_UPPER: usize = 300;

const GEMINI_RESPONSE_TEXT_KEYS: &[&str] =
    &["output", "result", "content", "stdout", "stderr", "text"];

fn default_min_chars() -> usize {
    DEFAULT_MIN_CHARS
}

fn default_head_lines() -> usize {
    DEFAULT_HEAD_LINES
}

fn default_tail_lines() -> usize {
    DEFAULT_TAIL_LINES
}

fn default_true() -> bool {
    true
}

/// 工具输出压缩配置（默认关闭，严格 opt-in）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolOutputCompressionSettings {
    /// 是否启用工具输出压缩（默认 `false`）。
    #[serde(default)]
    pub enabled: bool,
    /// 触发完整压缩管道的最小文本长度（默认 4000，生效时夹逼到 500..=200_000）。
    #[serde(default = "default_min_chars")]
    pub min_chars: usize,
    /// 首尾截断时保留的头部行数（默认 40，生效时夹逼到 5..=300）。
    #[serde(default = "default_head_lines")]
    pub head_lines: usize,
    /// 首尾截断时保留的尾部行数（默认 30，生效时夹逼到 5..=300）。
    #[serde(default = "default_tail_lines")]
    pub tail_lines: usize,
    /// 是否清理 ANSI 颜色/控制序列及 `\r` 进度条覆盖。
    #[serde(default = "default_true")]
    pub strip_ansi: bool,
    /// 是否将连续 3 行及以上空行折叠为 1 行。
    #[serde(default = "default_true")]
    pub dedupe_blank_lines: bool,
    /// 是否压缩 unified git diff 中的长段未改动上下文。
    #[serde(default = "default_true")]
    pub compact_git_diff: bool,
    /// 是否压缩测试/构建日志中重复的通过行。
    #[serde(default = "default_true")]
    pub compact_test_logs: bool,
    /// 是否折叠文件列表中的大段生成/依赖目录路径。
    #[serde(default = "default_true")]
    pub compact_file_listings: bool,
    /// 是否对所有工具生效（默认 `false`：保守白名单，避免误裁 `read_file`/`Read` 等）。
    #[serde(default)]
    pub apply_to_all_tools: bool,
    /// 自定义工具白名单；为空且 `!apply_to_all_tools` 时回退到 [`DEFAULT_ALLOW_TOOLS`]。
    #[serde(default)]
    pub allow_tools: Vec<String>,
}

impl Default for ToolOutputCompressionSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            min_chars: default_min_chars(),
            head_lines: default_head_lines(),
            tail_lines: default_tail_lines(),
            strip_ansi: true,
            dedupe_blank_lines: true,
            compact_git_diff: true,
            compact_test_logs: true,
            compact_file_listings: true,
            apply_to_all_tools: false,
            allow_tools: Vec::new(),
        }
    }
}

impl ToolOutputCompressionSettings {
    /// 与默认配置完全一致时返回 `true`（便于序列化时 `skip_serializing_if`）。
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// 夹逼后的最小触发长度（500..=200_000）。
    pub fn effective_min_chars(&self) -> usize {
        self.min_chars.clamp(MIN_CHARS_LOWER, MIN_CHARS_UPPER)
    }

    /// 夹逼后的头部保留行数（5..=300）。
    pub fn effective_head_lines(&self) -> usize {
        self.head_lines.clamp(KEEP_LINES_LOWER, KEEP_LINES_UPPER)
    }

    /// 夹逼后的尾部保留行数（5..=300）。
    pub fn effective_tail_lines(&self) -> usize {
        self.tail_lines.clamp(KEEP_LINES_LOWER, KEEP_LINES_UPPER)
    }

    /// 判断给定工具名是否允许参与输出压缩。
    ///
    /// - `apply_to_all_tools == true` 时一律允许；
    /// - `tool_name` 为空时保守拒绝（返回 `false`）；
    /// - 否则按大小写不敏感的精确匹配，或匹配 `.` / `__` / `/` / `:` 之后的后缀
    ///   （例如 `default_api:run_command`、`mcp__shell__bash`、`tools.grep`）。
    pub fn tool_allowed(&self, tool_name: Option<&str>) -> bool {
        if self.apply_to_all_tools {
            return true;
        }
        let Some(raw) = tool_name else {
            return false;
        };
        let normalized = raw.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return false;
        }

        if self.allow_tools.is_empty() {
            DEFAULT_ALLOW_TOOLS
                .iter()
                .any(|pattern| matches_tool_pattern(&normalized, pattern))
        } else {
            self.allow_tools
                .iter()
                .any(|pattern| matches_tool_pattern(&normalized, pattern))
        }
    }
}

fn matches_tool_pattern(normalized_name: &str, raw_pattern: &str) -> bool {
    let pattern = raw_pattern.trim().to_ascii_lowercase();
    if pattern.is_empty() {
        return false;
    }
    if normalized_name == pattern {
        return true;
    }
    if let Some(prefix) = normalized_name.strip_suffix(&pattern) {
        return prefix.ends_with('.')
            || prefix.ends_with('/')
            || prefix.ends_with(':')
            || prefix.ends_with("__");
    }
    false
}

/// 单次请求工具输出压缩的统计结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCompressionStats {
    pub compressed_items: usize,
    pub chars_before: usize,
    pub chars_after: usize,
    pub chars_saved: usize,
    pub estimated_tokens_saved: u64,
    pub strategies: Vec<String>,
}

impl ToolCompressionStats {
    /// 生成可写入请求诊断日志的简短备注；无节省时返回 `None`。
    pub fn note(&self) -> Option<String> {
        if self.chars_saved > 0 {
            Some(format!(
                "tool_compress:saved_{}tok",
                self.estimated_tokens_saved.max(1)
            ))
        } else {
            None
        }
    }
}

/// 对单段工具输出文本执行结构保留式压缩，返回压缩后文本及实际生效的策略列表。
///
/// 保证 UTF-8 安全且绝不会返回比输入更长的字符串。
pub fn compress_tool_text(
    text: &str,
    settings: &ToolOutputCompressionSettings,
) -> (String, Vec<&'static str>) {
    if text.is_empty() {
        return (String::new(), Vec::new());
    }

    let min_chars = settings.effective_min_chars();

    // 快速路径：短文本仅在启用 strip_ansi 且包含 ANSI/行内 \r 覆盖时做轻量清理
    if text.len() < min_chars {
        if settings.strip_ansi && (text.contains('\x1b') || has_inline_cr(text)) {
            let (cleaned, changed) = strip_ansi_and_cr(text);
            if changed && cleaned.len() < text.len() {
                return (cleaned, vec!["strip_ansi"]);
            }
        }
        return (text.to_string(), Vec::new());
    }

    let mut current = text.to_string();
    let mut strategies: Vec<&'static str> = Vec::new();

    // 1. ANSI 转义与 \r 进度覆盖清理
    if settings.strip_ansi && (current.contains('\x1b') || has_inline_cr(&current)) {
        let (next, changed) = strip_ansi_and_cr(&current);
        if changed && next.len() < current.len() {
            current = next;
            strategies.push("strip_ansi");
        }
    }

    // 2. 连续空行去重（3 行及以上折叠为 1 行）
    if settings.dedupe_blank_lines {
        let (next, changed) = dedupe_blank_lines(&current);
        if changed && next.len() < current.len() {
            current = next;
            strategies.push("dedupe_blank_lines");
        }
    }

    // 3. unified git diff 上下文压缩
    if settings.compact_git_diff && looks_like_unified_diff(&current) {
        let (next, changed) = compact_git_diff(&current);
        if changed && next.len() < current.len() {
            current = next;
            strategies.push("compact_git_diff");
        }
    }

    // 4. 测试/构建日志通过行压缩
    if settings.compact_test_logs {
        let (next, changed) = compact_test_logs(&current);
        if changed && next.len() < current.len() {
            current = next;
            strategies.push("compact_test_logs");
        }
    }

    // 5. 生成/依赖目录文件列表压缩
    if settings.compact_file_listings {
        let (next, changed) = compact_file_listings(&current);
        if changed && next.len() < current.len() {
            current = next;
            strategies.push("compact_file_listings");
        }
    }

    // 6. 仍超过阈值且行数较多时，做有界首尾截断
    if current.len() >= min_chars {
        let (next, changed) = truncate_head_tail(
            &current,
            settings.effective_head_lines(),
            settings.effective_tail_lines(),
        );
        if changed && next.len() < current.len() {
            current = next;
            strategies.push("head_tail_truncate");
        }
    }

    // 兜底不变量：绝不返回比原输入更长的结果
    if current.len() >= text.len() {
        return (text.to_string(), Vec::new());
    }

    (current, strategies)
}

/// 原地压缩请求 JSON 中允许的工具输出，兼容 4 种入站协议格式：
/// 1. OpenAI Responses (`input` 数组中的 `function_call_output` / `custom_tool_call_output`)
/// 2. Anthropic Messages (`messages` 数组中的 `tool_result` 内容块)
/// 3. OpenAI Chat Completions (`messages` 数组中的 `role == "tool"` 消息)
/// 4. Gemini GenerateContent (`contents` 数组中的 `parts[].functionResponse.response`)
pub fn compress_request_json(
    request: &mut Value,
    settings: &ToolOutputCompressionSettings,
) -> ToolCompressionStats {
    let mut stats = ToolCompressionStats::default();
    if !settings.enabled {
        return stats;
    }

    // 1. Responses API: input[]
    if let Some(items) = request.get_mut("input").and_then(Value::as_array_mut) {
        compress_responses_input(items, settings, &mut stats);
    }

    // 2 & 3. Anthropic Messages + OpenAI Chat Completions: messages[]
    if let Some(messages) = request.get_mut("messages").and_then(Value::as_array_mut) {
        compress_messages(messages, settings, &mut stats);
    }

    // 4. Gemini: contents[]
    if let Some(contents) = request.get_mut("contents").and_then(Value::as_array_mut) {
        compress_gemini_contents(contents, settings, &mut stats);
    }

    if stats.chars_saved > 0 {
        stats.estimated_tokens_saved = (stats.chars_saved as u64).div_ceil(4);
    }

    stats
}

fn apply_text_compression(
    target: &mut String,
    settings: &ToolOutputCompressionSettings,
    stats: &mut ToolCompressionStats,
) {
    let (compressed, used_strategies) = compress_tool_text(target, settings);
    if used_strategies.is_empty() || compressed.len() >= target.len() {
        return;
    }

    let before = target.chars().count();
    let after = compressed.chars().count();
    if after >= before {
        return;
    }

    stats.compressed_items += 1;
    stats.chars_before += before;
    stats.chars_after += after;
    stats.chars_saved += before - after;
    for strategy in used_strategies {
        if !stats.strategies.iter().any(|existing| existing == strategy) {
            stats.strategies.push(strategy.to_string());
        }
    }
    *target = compressed;
}

fn compress_responses_input(
    items: &mut [Value],
    settings: &ToolOutputCompressionSettings,
    stats: &mut ToolCompressionStats,
) {
    let mut call_names: HashMap<String, String> = HashMap::new();
    for item in items.iter() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let item_type = obj.get("type").and_then(Value::as_str);
        if matches!(item_type, Some("function_call" | "custom_tool_call")) {
            let call_id = obj.get("call_id").and_then(Value::as_str);
            let name = obj.get("name").and_then(Value::as_str);
            if let (Some(id), Some(name)) = (call_id, name) {
                if !id.is_empty() && !name.is_empty() {
                    call_names.insert(id.to_string(), name.to_string());
                }
            }
        }
    }

    for item in items.iter_mut() {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let item_type = obj.get("type").and_then(Value::as_str);
        if !matches!(
            item_type,
            Some("function_call_output" | "custom_tool_call_output")
        ) {
            continue;
        }
        let tool_name = obj
            .get("call_id")
            .and_then(Value::as_str)
            .and_then(|id| call_names.get(id).map(String::as_str))
            .or_else(|| obj.get("name").and_then(Value::as_str));
        if !settings.tool_allowed(tool_name) {
            continue;
        }

        match obj.get_mut("output") {
            Some(Value::String(text)) => apply_text_compression(text, settings, stats),
            Some(Value::Array(parts)) => {
                for part in parts.iter_mut() {
                    let Some(part_obj) = part.as_object_mut() else {
                        continue;
                    };
                    let part_type = part_obj.get("type").and_then(Value::as_str);
                    if matches!(part_type, Some("input_text" | "output_text" | "text")) {
                        if let Some(Value::String(text)) = part_obj.get_mut("text") {
                            apply_text_compression(text, settings, stats);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn compress_messages(
    messages: &mut [Value],
    settings: &ToolOutputCompressionSettings,
    stats: &mut ToolCompressionStats,
) {
    // 收集 Anthropic tool_use.id -> name 与 Chat Completions tool_calls[].id -> function.name
    let mut tool_names: HashMap<String, String> = HashMap::new();
    for msg in messages.iter() {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if let Some(blocks) = obj.get("content").and_then(Value::as_array) {
            for block in blocks {
                let Some(block_obj) = block.as_object() else {
                    continue;
                };
                if block_obj.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let id = block_obj.get("id").and_then(Value::as_str);
                    let name = block_obj.get("name").and_then(Value::as_str);
                    if let (Some(id), Some(name)) = (id, name) {
                        if !id.is_empty() && !name.is_empty() {
                            tool_names.insert(id.to_string(), name.to_string());
                        }
                    }
                }
            }
        }
        if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let Some(call_obj) = call.as_object() else {
                    continue;
                };
                let id = call_obj.get("id").and_then(Value::as_str);
                let name = call_obj
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .or_else(|| call_obj.get("name").and_then(Value::as_str));
                if let (Some(id), Some(name)) = (id, name) {
                    if !id.is_empty() && !name.is_empty() {
                        tool_names.insert(id.to_string(), name.to_string());
                    }
                }
            }
        }
    }

    for msg in messages.iter_mut() {
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        let role = obj.get("role").and_then(Value::as_str);

        if role == Some("tool") {
            // OpenAI Chat Completions 工具返回消息
            let tool_name = obj
                .get("tool_call_id")
                .and_then(Value::as_str)
                .and_then(|id| tool_names.get(id).map(String::as_str))
                .or_else(|| obj.get("name").and_then(Value::as_str));
            if !settings.tool_allowed(tool_name) {
                continue;
            }
            match obj.get_mut("content") {
                Some(Value::String(text)) => apply_text_compression(text, settings, stats),
                Some(Value::Array(parts)) => {
                    for part in parts.iter_mut() {
                        let Some(part_obj) = part.as_object_mut() else {
                            continue;
                        };
                        let part_type = part_obj.get("type").and_then(Value::as_str);
                        if matches!(part_type, Some("text" | "input_text" | "output_text")) {
                            if let Some(Value::String(text)) = part_obj.get_mut("text") {
                                apply_text_compression(text, settings, stats);
                            }
                        }
                    }
                }
                _ => {}
            }
        } else if let Some(Value::Array(blocks)) = obj.get_mut("content") {
            // Anthropic tool_result 内容块
            for block in blocks.iter_mut() {
                let Some(block_obj) = block.as_object_mut() else {
                    continue;
                };
                if block_obj.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let tool_name = block_obj
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .and_then(|id| tool_names.get(id).map(String::as_str))
                    .or_else(|| block_obj.get("name").and_then(Value::as_str));
                if !settings.tool_allowed(tool_name) {
                    continue;
                }
                match block_obj.get_mut("content") {
                    Some(Value::String(text)) => apply_text_compression(text, settings, stats),
                    Some(Value::Array(parts)) => {
                        for part in parts.iter_mut() {
                            let Some(part_obj) = part.as_object_mut() else {
                                continue;
                            };
                            if part_obj.get("type").and_then(Value::as_str) == Some("text") {
                                if let Some(Value::String(text)) = part_obj.get_mut("text") {
                                    apply_text_compression(text, settings, stats);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn compress_gemini_contents(
    contents: &mut [Value],
    settings: &ToolOutputCompressionSettings,
    stats: &mut ToolCompressionStats,
) {
    for content in contents.iter_mut() {
        let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts.iter_mut() {
            let Some(part_obj) = part.as_object_mut() else {
                continue;
            };
            let fr = if part_obj.contains_key("functionResponse") {
                part_obj
                    .get_mut("functionResponse")
                    .and_then(Value::as_object_mut)
            } else {
                part_obj
                    .get_mut("function_response")
                    .and_then(Value::as_object_mut)
            };
            let Some(fr_obj) = fr else {
                continue;
            };
            let tool_name = fr_obj.get("name").and_then(Value::as_str);
            if !settings.tool_allowed(tool_name) {
                continue;
            }
            match fr_obj.get_mut("response") {
                Some(Value::Object(resp_map)) => {
                    for key in GEMINI_RESPONSE_TEXT_KEYS {
                        if let Some(Value::String(text)) = resp_map.get_mut(*key) {
                            apply_text_compression(text, settings, stats);
                        }
                    }
                }
                Some(Value::String(text)) => apply_text_compression(text, settings, stats),
                _ => {}
            }
        }
    }
}

// ============================================================================
// 文本压缩管道各阶段实现
// ============================================================================

fn split_lines_preserving_trailing(text: &str) -> (Vec<&str>, bool) {
    match text.strip_suffix('\n') {
        Some(body) => (body.split('\n').collect(), true),
        None => (text.split('\n').collect(), false),
    }
}

fn join_lines_preserving_trailing<S: AsRef<str>>(lines: &[S], trailing_nl: bool) -> String {
    let mut cap = lines.iter().map(|s| s.as_ref().len() + 1).sum::<usize>();
    if !trailing_nl {
        cap = cap.saturating_sub(1);
    }
    let mut out = String::with_capacity(cap);
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(line.as_ref());
    }
    if trailing_nl {
        out.push('\n');
    }
    out
}

fn has_inline_cr(input: &str) -> bool {
    let bytes = input.as_bytes();
    bytes
        .iter()
        .enumerate()
        .any(|(i, &b)| b == b'\r' && bytes.get(i + 1) != Some(&b'\n'))
}

fn strip_ansi_and_cr(input: &str) -> (String, bool) {
    let mut changed = false;
    let after_ansi = if input.contains('\x1b') {
        let stripped = strip_ansi_sequences(input);
        if stripped != input {
            changed = true;
        }
        stripped
    } else {
        input.to_string()
    };

    if !has_inline_cr(&after_ansi) {
        return (after_ansi, changed);
    }

    let (lines, trailing_nl) = split_lines_preserving_trailing(&after_ansi);
    let mut out_lines: Vec<&str> = Vec::with_capacity(lines.len());
    let mut cr_changed = false;

    for (idx, line) in lines.iter().enumerate() {
        let is_last = idx + 1 == lines.len();
        let (core, had_trailing_cr) = match line.strip_suffix('\r') {
            Some(s) => (s, true),
            None => (*line, false),
        };
        if core.contains('\r') {
            // 进度条行内 \r 覆盖：取最后一段非空白内容，全部空白则置空
            let kept = core
                .rsplit('\r')
                .find(|seg| !seg.trim().is_empty())
                .unwrap_or("");
            out_lines.push(kept);
            cr_changed = true;
        } else if had_trailing_cr && is_last && !trailing_nl {
            // 文件末尾孤立的 \r（非 CRLF）
            out_lines.push(core);
            cr_changed = true;
        } else {
            out_lines.push(*line);
        }
    }

    if !cr_changed {
        return (after_ansi, changed);
    }

    (
        join_lines_preserving_trailing(&out_lines, trailing_nl),
        true,
    )
}

/// 剥离 CSI (`\x1b[...`)、OSC (`\x1b]...(\x07|\x1b\\)`) 及常见短 ESC 控制序列。
/// 仅在 ASCII 字节边界推进，保证对任意合法 UTF-8 输入零 panic。
fn strip_ansi_sequences(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    let mut chunk_start = 0;

    while i < len {
        if bytes[i] == 0x1b {
            if chunk_start < i {
                out.push_str(&input[chunk_start..i]);
            }
            if i + 1 < len {
                match bytes[i + 1] {
                    // CSI: ESC [ <param 0x30..=0x3F>* <inter 0x20..=0x2F>* <final 0x40..=0x7E>
                    b'[' => {
                        let mut j = i + 2;
                        while j < len && (0x30..=0x3f).contains(&bytes[j]) {
                            j += 1;
                        }
                        while j < len && (0x20..=0x2f).contains(&bytes[j]) {
                            j += 1;
                        }
                        if j < len && (0x40..=0x7e).contains(&bytes[j]) {
                            j += 1;
                        }
                        i = j;
                        chunk_start = i;
                        continue;
                    }
                    // OSC: ESC ] ... (BEL | ESC \)
                    b']' => {
                        let mut j = i + 2;
                        while j < len {
                            if bytes[j] == 0x07 {
                                j += 1;
                                break;
                            }
                            if bytes[j] == 0x1b && j + 1 < len && bytes[j + 1] == b'\\' {
                                j += 2;
                                break;
                            }
                            if bytes[j] == b'\n' {
                                // 未闭合的 OSC 止于换行，防止误吞后续内容
                                break;
                            }
                            j += 1;
                        }
                        i = j;
                        chunk_start = i;
                        continue;
                    }
                    // G0/G1 字符集指定（如 ESC ( B）
                    b'(' | b')' if i + 2 < len && (0x20..=0x7e).contains(&bytes[i + 2]) => {
                        i += 3;
                        chunk_start = i;
                        continue;
                    }
                    // 常见双字节 ESC 控制
                    b'=' | b'>' | b'7' | b'8' | b'M' | b'c' => {
                        i += 2;
                        chunk_start = i;
                        continue;
                    }
                    _ => {}
                }
            }
            i += 1;
            chunk_start = i;
        } else {
            i += 1;
        }
    }

    if chunk_start < len {
        out.push_str(&input[chunk_start..len]);
    }
    out
}

fn dedupe_blank_lines(input: &str) -> (String, bool) {
    let (lines, trailing_nl) = split_lines_preserving_trailing(input);
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    let mut blank_run: Vec<&str> = Vec::new();
    let mut changed = false;

    for line in lines {
        if line.trim().is_empty() {
            blank_run.push(line);
        } else {
            if blank_run.len() >= 3 {
                out.push("");
                changed = true;
            } else {
                out.extend(blank_run.iter().copied());
            }
            blank_run.clear();
            out.push(line);
        }
    }

    if blank_run.len() >= 3 {
        out.push("");
        changed = true;
    } else {
        out.extend(blank_run.iter().copied());
    }

    if !changed {
        return (input.to_string(), false);
    }
    (join_lines_preserving_trailing(&out, trailing_nl), true)
}

fn looks_like_unified_diff(text: &str) -> bool {
    if text.contains("diff --git ") {
        return true;
    }
    let has_hunk = text.starts_with("@@ ") || text.contains("\n@@ ");
    let has_plus = text.starts_with("+++ ") || text.contains("\n+++ ");
    let has_minus = text.starts_with("--- ") || text.contains("\n--- ");
    has_hunk && has_plus && has_minus
}

fn is_diff_header_line(line: &str) -> bool {
    line.starts_with("diff --git ")
        || line.starts_with("index ")
        || line.starts_with("--- ")
        || line.starts_with("+++ ")
        || line.starts_with("new file mode ")
        || line.starts_with("deleted file mode ")
        || line.starts_with("old mode ")
        || line.starts_with("new mode ")
        || line.starts_with("rename from ")
        || line.starts_with("rename to ")
        || line.starts_with("Binary files ")
}

fn flush_diff_context(ctx: &mut Vec<&str>, out: &mut Vec<String>, changed: &mut bool) {
    if ctx.len() > 6 {
        let omitted = ctx.len() - 6;
        let marker = format!(" ... ({omitted} unchanged lines omitted) ...");
        let omitted_bytes: usize = ctx[3..ctx.len() - 3].iter().map(|l| l.len() + 1).sum();
        if omitted_bytes > marker.len() + 1 {
            for line in &ctx[..3] {
                out.push((*line).to_string());
            }
            out.push(marker);
            for line in &ctx[ctx.len() - 3..] {
                out.push((*line).to_string());
            }
            *changed = true;
            ctx.clear();
            return;
        }
    }
    for line in ctx.drain(..) {
        out.push(line.to_string());
    }
}

fn compact_git_diff(input: &str) -> (String, bool) {
    let (lines, trailing_nl) = split_lines_preserving_trailing(input);
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut ctx_buf: Vec<&str> = Vec::new();
    let mut in_hunk = false;
    let mut changed = false;

    for line in lines {
        if line.starts_with("@@ ") {
            flush_diff_context(&mut ctx_buf, &mut out, &mut changed);
            in_hunk = true;
            out.push(line.to_string());
        } else if is_diff_header_line(line) {
            flush_diff_context(&mut ctx_buf, &mut out, &mut changed);
            in_hunk = false;
            out.push(line.to_string());
        } else if in_hunk && line.starts_with(' ') {
            ctx_buf.push(line);
        } else {
            flush_diff_context(&mut ctx_buf, &mut out, &mut changed);
            out.push(line.to_string());
        }
    }
    flush_diff_context(&mut ctx_buf, &mut out, &mut changed);

    if !changed {
        return (input.to_string(), false);
    }
    (join_lines_preserving_trailing(&out, trailing_nl), true)
}

fn is_failure_or_summary_line(trimmed: &str) -> bool {
    trimmed.contains("FAILED")
        || trimmed.contains("FAIL ")
        || trimmed == "FAIL"
        || trimmed.starts_with("--- FAIL:")
        || trimmed.starts_with("✖ ")
        || trimmed.starts_with("✗ ")
        || trimmed.starts_with("× ")
        || trimmed.contains("ERROR")
        || trimmed.contains("error[")
        || trimmed.contains("error:")
        || trimmed.contains("panicked")
        || trimmed.contains("AssertionError")
        || trimmed.contains("failures:")
        || trimmed.contains("test result:")
        || trimmed.starts_with("Test Suites:")
        || trimmed.starts_with("Tests:")
        || trimmed.contains("short test summary")
}

fn is_passing_test_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || is_failure_or_summary_line(trimmed) {
        return false;
    }
    // Cargo test: `test foo::bar ... ok`
    if trimmed.starts_with("test ") && trimmed.ends_with("... ok") {
        return true;
    }
    // Node / Mocha / Vitest / Jest: `✔ ...`, `✓ ...`, `PASS ...`
    if trimmed.starts_with("✔ ") || trimmed.starts_with("✓ ") || trimmed.starts_with("PASS ") {
        return true;
    }
    // Go test -v: `--- PASS: TestFoo (0.00s)`
    if trimmed.starts_with("--- PASS:") {
        return true;
    }
    // Pytest: `tests/test_a.py::test_x PASSED [ 10%]`
    if trimmed.contains(" PASSED") || trimmed.ends_with("PASSED") {
        return true;
    }
    false
}

fn flush_passing_run(run: &mut Vec<&str>, out: &mut Vec<String>, changed: &mut bool) {
    if run.len() >= 4 {
        let keep_head = 2;
        let keep_tail = if run.len() >= 6
            && run[run.len() - 2].trim().starts_with("=== RUN ")
            && run[run.len() - 1].trim().starts_with("--- PASS:")
        {
            2
        } else {
            1
        };
        let omitted = run.len() - keep_head - keep_tail;
        if omitted > 0 {
            let marker = format!("... ({omitted} passing test lines omitted) ...");
            let omitted_bytes: usize = run[keep_head..run.len() - keep_tail]
                .iter()
                .map(|l| l.len() + 1)
                .sum();
            if omitted_bytes > marker.len() + 1 {
                for line in &run[..keep_head] {
                    out.push((*line).to_string());
                }
                out.push(marker);
                for line in &run[run.len() - keep_tail..] {
                    out.push((*line).to_string());
                }
                *changed = true;
                run.clear();
                return;
            }
        }
    }
    for line in run.drain(..) {
        out.push(line.to_string());
    }
}

fn compact_test_logs(input: &str) -> (String, bool) {
    let (lines, trailing_nl) = split_lines_preserving_trailing(input);
    let passing_count = lines.iter().filter(|l| is_passing_test_line(l)).count();
    if passing_count < 8 {
        return (input.to_string(), false);
    }

    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut pass_run: Vec<&str> = Vec::new();
    let mut changed = false;

    for (idx, line) in lines.iter().enumerate() {
        let is_go_run_before_pass = line.trim().starts_with("=== RUN ")
            && lines
                .get(idx + 1)
                .is_some_and(|next| next.trim().starts_with("--- PASS:"));

        if is_passing_test_line(line) || is_go_run_before_pass {
            pass_run.push(*line);
        } else {
            flush_passing_run(&mut pass_run, &mut out, &mut changed);
            out.push((*line).to_string());
        }
    }
    flush_passing_run(&mut pass_run, &mut out, &mut changed);

    if !changed {
        return (input.to_string(), false);
    }
    (join_lines_preserving_trailing(&out, trailing_nl), true)
}

fn has_path_segment(line: &str, segment: &str) -> bool {
    let bytes = line.as_bytes();
    let seg_len = segment.len();
    let mut offset = 0;

    while let Some(pos) = line[offset..].find(segment) {
        let start = offset + pos;
        let end = start + seg_len;
        let valid_before = start == 0
            || matches!(
                bytes[start - 1],
                b'/' | b'\\' | b' ' | b'\t' | b'"' | b'\'' | b':'
            );
        let valid_after = matches!(bytes.get(end), Some(b'/' | b'\\'));
        if valid_before && valid_after {
            return true;
        }
        offset = end;
    }
    false
}

fn is_generated_vendor_path(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with("diff --git ") {
        return false;
    }
    const SEGMENTS: &[&str] = &["node_modules", "target", ".git", "dist", "__pycache__"];
    SEGMENTS.iter().any(|seg| has_path_segment(trimmed, seg))
}

fn flush_vendor_run(run: &mut Vec<&str>, out: &mut Vec<String>, changed: &mut bool) {
    if run.len() >= 10 {
        let marker = format!("... ({} generated/vendor paths omitted) ...", run.len());
        let run_bytes: usize = run.iter().map(|l| l.len() + 1).sum();
        if run_bytes > marker.len() + 1 {
            out.push(marker);
            *changed = true;
            run.clear();
            return;
        }
    }
    for line in run.drain(..) {
        out.push(line.to_string());
    }
}

fn compact_file_listings(input: &str) -> (String, bool) {
    let (lines, trailing_nl) = split_lines_preserving_trailing(input);
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut vendor_run: Vec<&str> = Vec::new();
    let mut changed = false;

    for line in lines {
        if is_generated_vendor_path(line) {
            vendor_run.push(line);
        } else {
            flush_vendor_run(&mut vendor_run, &mut out, &mut changed);
            out.push(line.to_string());
        }
    }
    flush_vendor_run(&mut vendor_run, &mut out, &mut changed);

    if !changed {
        return (input.to_string(), false);
    }
    (join_lines_preserving_trailing(&out, trailing_nl), true)
}

fn truncate_head_tail(input: &str, head_lines: usize, tail_lines: usize) -> (String, bool) {
    let (lines, trailing_nl) = split_lines_preserving_trailing(input);
    if lines.len() <= head_lines + tail_lines + 5 {
        return (input.to_string(), false);
    }

    let middle_end = lines.len() - tail_lines;
    let omitted_lines = middle_end - head_lines;
    let middle_chars: usize = lines[head_lines..middle_end]
        .iter()
        .map(|l| l.chars().count() + 1)
        .sum();
    let marker = format!(
        "... [Codex++ 已压缩中间 {omitted_lines} 行，约省 {middle_chars} 字符] ..."
    );

    let mut out: Vec<&str> = Vec::with_capacity(head_lines + tail_lines + 1);
    out.extend_from_slice(&lines[..head_lines]);
    out.push(&marker);
    out.extend_from_slice(&lines[middle_end..]);

    let result = join_lines_preserving_trailing(&out, trailing_nl);
    if result.len() >= input.len() {
        return (input.to_string(), false);
    }
    (result, true)
}
