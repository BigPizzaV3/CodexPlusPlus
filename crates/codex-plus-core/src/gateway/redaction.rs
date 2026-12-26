//! 网关敏感数据脱敏与还原（#3181）。
//!
//! 开启后，请求发往上游之前把用户消息 / 工具输出中命中规则的密钥、口令或自定义敏感片段替换成
//! 占位符 `{{redact-0001}}`；模型回复（含流式 SSE 跨分片）返回客户端之前再按映射表还原回原文。
//! 默认关闭（opt-in），开启时在每个请求内编译并复用正则。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedactionRule {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub pattern: String,
    /// `regex:` 使用 Rust 正则；保留旧版单个星号的词前缀 / 后缀通配写法。
    #[serde(default)]
    pub is_regex: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl RedactionRule {
    fn wildcard(&self) -> Option<(&str, &str)> {
        let (prefix, suffix) = self.pattern.split_once('*')?;
        if prefix.is_empty()
            || self.is_regex && prefix.chars().chain(suffix.chars())
                .any(|ch| !ch.is_alphanumeric() && !matches!(ch, '_' | '-'))
        {
            return None;
        }
        Some((prefix, suffix))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedactionSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub builtin_patterns: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<RedactionRule>,
}

impl Default for RedactionSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            builtin_patterns: true,
            rules: Vec::new(),
        }
    }
}

impl RedactionSettings {
    pub fn is_default(&self) -> bool {
        !self.enabled && self.builtin_patterns && self.rules.is_empty()
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        for (index, rule) in self.rules.iter().enumerate() {
            if rule.is_regex && rule.wildcard().is_none()
                && (rule.pattern.trim().is_empty() || regex::Regex::new(&rule.pattern).is_err())
            {
                // 正则自身可能包含敏感词，错误消息只给位置。
                anyhow::bail!("第 {} 条脱敏规则的正则表达式为空、无效或不受支持", index + 1);
            }
        }
        Ok(())
    }
}

/// 协议元数据键：不能脱敏，以免破坏模型名、角色、工具调用 ID 等协议结构。
const SKIP_KEYS: &[&str] = &[
    "model",
    "role",
    "type",
    "id",
    "file_id",
    "file_ids",
    "file_data",
    "previous_response_id",
    "encrypted_content",
    "signature",
    "call_id",
    "tool_call_id",
    "tool_use_id",
    "name",
    "status",
    "object",
    "finish_reason",
    "stop_reason",
    "service_tier",
];

const PLACEHOLDER_PREFIX: &str = "{{redact-";
const PLACEHOLDER_SUFFIX: &str = "}}";
const MAX_PLACEHOLDER_LEN: usize = 24;

/// 单次请求（覆盖其完整多轮历史）的脱敏会话：同一原文总是映射到同一个占位符。
#[derive(Debug, Default)]
pub struct RedactionSession {
    forward: HashMap<String, String>,
    reverse: HashMap<String, String>,
    next_id: usize,
    builtin_patterns: bool,
    literals: Vec<String>,
    wildcards: Vec<(String, String)>,
    regexes: Vec<regex::Regex>,
}

impl RedactionSession {
    pub fn from_settings(settings: &RedactionSettings) -> Option<Self> {
        if !settings.enabled {
            return None;
        }
        let mut literals = Vec::new();
        let mut wildcards = Vec::new();
        let mut regexes = Vec::new();
        for rule in &settings.rules {
            if !rule.enabled || rule.pattern.trim().is_empty() {
                continue;
            }
            let pat = rule.pattern.as_str();
            if let Some((prefix, suffix)) = rule.wildcard() {
                wildcards.push((prefix.to_owned(), suffix.to_owned()));
            } else if rule.is_regex && let Ok(regex) = regex::Regex::new(pat) {
                regexes.push(regex);
            } else {
                // 老配置中未通过校验的表达式继续按原字面量处理。
                literals.push(pat.to_string());
            }
        }
        if !settings.builtin_patterns && literals.is_empty() && wildcards.is_empty() && regexes.is_empty() {
            return None;
        }
        Some(Self {
            forward: HashMap::new(),
            reverse: HashMap::new(),
            next_id: 1,
            builtin_patterns: settings.builtin_patterns,
            literals,
            wildcards,
            regexes,
        })
    }

    pub fn has_replacements(&self) -> bool {
        !self.reverse.is_empty()
    }

    fn placeholder_for(&mut self, secret: &str) -> String {
        if let Some(existing) = self.forward.get(secret) {
            return existing.clone();
        }
        let token = format!("{PLACEHOLDER_PREFIX}{:04}{PLACEHOLDER_SUFFIX}", self.next_id);
        self.next_id += 1;
        self.forward.insert(secret.to_string(), token.clone());
        self.reverse.insert(token.clone(), secret.to_string());
        token
    }

    /// 对一段文本执行脱敏替换。
    pub fn redact_str(&mut self, input: &str) -> String {
        if input.is_empty() {
            return String::new();
        }
        // 所有规则只匹配原文，防止数字等宽泛正则再次替换上条规则生成的占位符。
        let mut ranges = Vec::new();
        for literal in &self.literals {
            ranges.extend(input.match_indices(literal).map(|(start, text)| start..start + text.len()));
        }
        for (prefix, suffix) in &self.wildcards {
            ranges.extend(find_wildcard_tokens(input, prefix, suffix));
        }
        for regex in &self.regexes {
            ranges.extend(regex.find_iter(input).filter(|m| !m.is_empty()).map(|m| m.range()));
        }
        if self.builtin_patterns {
            ranges.extend(find_builtin_secrets(input));
        }
        if ranges.is_empty() {
            return input.to_string();
        }
        // 合并重叠规则，按原规则顺序编号，避免为从未发出的部分匹配额外建立可还原的映射。
        let mut ranges: Vec<_> = ranges.into_iter().enumerate().collect();
        ranges.sort_unstable_by_key(|(_, range)| range.start);
        let mut ranges = ranges.into_iter().peekable();
        let mut merged = Vec::new();
        while let Some((mut priority, mut range)) = ranges.next() {
            while let Some((index, overlap)) = ranges.next_if(|(_, next)| next.start < range.end) {
                priority = priority.min(index);
                range.end = range.end.max(overlap.end);
            }
            merged.push((priority, range));
        }
        merged.sort_unstable_by_key(|(priority, _)| *priority);
        for (_, range) in &merged {
            self.placeholder_for(&input[range.clone()]);
        }
        merged.sort_unstable_by_key(|(_, range)| range.start);
        let mut current = String::with_capacity(input.len());
        let mut offset = 0;
        for (_, range) in merged {
            current.push_str(&input[offset..range.start]);
            offset = range.end;
            current.push_str(&self.forward[&input[range]]);
        }
        current.push_str(&input[offset..]);
        current
    }

    /// 递归脱敏请求 JSON 中的正文字符串字段，跳过协议元数据键与图片载荷。
    pub fn redact_json_value(&mut self, value: &mut Value) {
        match value {
            Value::String(text) => {
                if text
                    .get(.."data:image/".len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:image/"))
                {
                    return;
                }
                let replaced = self.redact_str(text);
                if replaced != *text {
                    *text = replaced;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.redact_json_value(item);
                }
            }
            Value::Object(map) => {
                let is_image_object = map
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| matches!(kind, "image" | "image_url" | "input_image"));
                for (key, val) in map.iter_mut() {
                    if SKIP_KEYS.contains(&key.as_str()) {
                        continue;
                    }
                    if is_image_object && matches!(key.as_str(), "image_url" | "source" | "url" | "data") {
                        continue;
                    }
                    self.redact_json_value(val);
                }
            }
            _ => {}
        }
    }

    /// 将整段回复文本中的占位符还原回原文。
    pub fn restore_text(&self, input: &str) -> String {
        self.restore(input, false)
    }

    /// 针对 JSON 字符串值还原占位符（在 SSE/JSON 转义文本中安全还原，使用 JSON 字符串转义）。
    pub fn restore_json_encoded_bytes(&self, input: &str) -> String {
        self.restore(input, true)
    }

    fn restore(&self, input: &str, json_escaped: bool) -> String {
        if self.reverse.is_empty() || !input.contains(PLACEHOLDER_PREFIX) {
            return input.to_string();
        }
        // 只扫描上游原始文本，不再替换刚刚还原的内容（原词自身也可能含占位符）。
        let mut out = String::with_capacity(input.len());
        let mut offset = 0;
        for (start, _) in input.match_indices(PLACEHOLDER_PREFIX) {
            let digits = input[start + PLACEHOLDER_PREFIX.len()..].bytes()
                .take_while(u8::is_ascii_digit).count();
            let end = start + PLACEHOLDER_PREFIX.len() + digits + PLACEHOLDER_SUFFIX.len();
            let Some(secret) = input.get(start..end).and_then(|token| self.reverse.get(token)) else {
                continue;
            };
            out.push_str(&input[offset..start]);
            if json_escaped && let Ok(quoted) = serde_json::to_string(secret) {
                out.push_str(&quoted[1..quoted.len() - 1]);
            } else {
                out.push_str(secret);
            }
            offset = end;
        }
        out.push_str(&input[offset..]);
        out
    }

    pub fn stream_restorer(&self, json_escaped: bool) -> StreamRestorer<'_> {
        StreamRestorer {
            session: self,
            pending: String::new(),
            json_escaped,
        }
    }
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn is_word_boundary_before(bytes: &[u8], pos: usize) -> bool {
    pos == 0 || !is_token_char(bytes[pos - 1])
}

fn find_wildcard_tokens(text: &str, prefix: &str, suffix: &str) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut offset = 0;
    while let Some(idx) = text[offset..].find(prefix) {
        let start = offset + idx;
        let rest = &text[start..];
        let token_len = rest
            .bytes()
            .take_while(|b| !b.is_ascii_whitespace() && !matches!(b, b'"' | b'\'' | b'`' | b',' | b')' | b']' | b'}'))
            .count();
        let candidate = &text[start..start + token_len];
        if candidate.len() > prefix.len()
            && !candidate.starts_with(PLACEHOLDER_PREFIX)
            && (suffix.is_empty() || candidate.ends_with(suffix))
        {
            out.push(start..start + token_len);
        }
        offset = start + token_len.max(prefix.len());
    }
    out
}

fn find_builtin_secrets(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut found = Vec::new();

    // 1. PEM 私钥块
    let mut offset = 0;
    while let Some(rel) = text[offset..].find("-----BEGIN ") {
        let start = offset + rel;
        if let Some(header_end) = text[start..].find("PRIVATE KEY-----") {
            let after_header = start + header_end + "PRIVATE KEY-----".len();
            if let Some(end_rel) = text[after_header..].find("-----END ") {
                let end_marker = after_header + end_rel;
                if let Some(tail_rel) = text[end_marker..].find("PRIVATE KEY-----") {
                    let end = end_marker + tail_rel + "PRIVATE KEY-----".len();
                    found.push(start..end);
                    offset = end;
                    continue;
                }
            }
        }
        offset = start + 11;
    }

    // 2. 常见凭据前缀：前缀 + 最小总长度
    const PREFIXES: &[(&str, usize)] = &[
        ("sk-ant-", 28),
        ("sk-proj-", 28),
        ("sk-", 23),
        ("github_pat_", 32),
        ("ghp_", 24),
        ("gho_", 24),
        ("ghu_", 24),
        ("ghs_", 24),
        ("ghr_", 24),
        ("AKIA", 20),
        ("AIza", 35),
        ("xoxb-", 20),
        ("xoxa-", 20),
        ("xoxp-", 20),
        ("xoxr-", 20),
        ("xoxs-", 20),
    ];

    let bytes = text.as_bytes();
    for &(prefix, min_len) in PREFIXES {
        let mut pos = 0;
        while let Some(rel) = text[pos..].find(prefix) {
            let start = pos + rel;
            if is_word_boundary_before(bytes, start) {
                let mut end = start + prefix.len();
                while end < bytes.len() && is_token_char(bytes[end]) {
                    end += 1;
                }
                if end - start >= min_len {
                    found.push(start..end);
                    pos = end;
                    continue;
                }
            }
            pos = start + prefix.len();
        }
    }

    found
}

/// 流式响应还原器：缓存尾部可能被跨 chunk 截断的 `{{redact-` 前缀，等后续字节到达后完整还原。
pub struct StreamRestorer<'a> {
    session: &'a RedactionSession,
    pending: String,
    json_escaped: bool,
}

impl<'a> StreamRestorer<'a> {
    pub fn push(&mut self, chunk: &str) -> String {
        if !self.session.has_replacements() {
            return chunk.to_string();
        }
        self.pending.push_str(chunk);
        // 只保留上游原文的半个占位符。已经还原的内容即使恰巧以同样的前缀结尾也不能再次还原。
        let split = self.pending.len() - trailing_partial_placeholder_len(&self.pending);
        let ready = self.session.restore(&self.pending[..split], self.json_escaped);
        self.pending.drain(..split);
        ready
    }

    pub fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let tail = std::mem::take(&mut self.pending);
        if self.json_escaped {
            self.session.restore_json_encoded_bytes(&tail)
        } else {
            self.session.restore_text(&tail)
        }
    }
}

fn trailing_partial_placeholder_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    let max_check = bytes.len().min(MAX_PLACEHOLDER_LEN);
    for len in (1..=max_check).rev() {
        let start = bytes.len() - len;
        if !text.is_char_boundary(start) {
            continue;
        }
        let tail = &text[start..];
        if PLACEHOLDER_PREFIX.starts_with(tail) {
            return len;
        }
        if tail.starts_with(PLACEHOLDER_PREFIX) && !tail.contains(PLACEHOLDER_SUFFIX) {
            return len;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_builtin_keys_and_custom_rules_deterministically_and_restores_across_chunks() {
        let settings = RedactionSettings {
            enabled: true,
            builtin_patterns: true,
            rules: vec![RedactionRule {
                id: "r1".to_string(),
                name: "DB Password".to_string(),
                pattern: "SuperSecretDB!2026".to_string(),
                is_regex: false,
                enabled: true,
            }],
        };
        let mut session = RedactionSession::from_settings(&settings).unwrap();
        let mut body = json!({
            "model": "gpt-5",
            "input": [
                { "role": "user", "content": "Key is sk-proj-1234567890abcdefghijklmno and pw SuperSecretDB!2026" },
                { "role": "user", "content": "Repeat key sk-proj-1234567890abcdefghijklmno" }
            ]
        });
        session.redact_json_value(&mut body);
        assert_eq!(body["model"], "gpt-5");
        let first = body["input"][0]["content"].as_str().unwrap();
        let second = body["input"][1]["content"].as_str().unwrap();
        assert!(!first.contains("sk-proj-1234567890abcdefghijklmno"));
        assert!(!first.contains("SuperSecretDB!2026"));
        assert!(first.contains("{{redact-0001}}"));
        assert!(first.contains("{{redact-0002}}"));
        // 同一密钥在多轮里映射为同一个占位符
        assert!(second.contains("{{redact-0002}}"));

        // 流式跨 chunk 截断还原
        let mut restorer = session.stream_restorer(false);
        let p1 = restorer.push("Use password {{red");
        let p2 = restorer.push("act-0001}} and key {{redact-0002");
        let p3 = restorer.push("}} done.");
        let p4 = restorer.finish();
        let combined = format!("{p1}{p2}{p3}{p4}");
        assert_eq!(
            combined,
            "Use password SuperSecretDB!2026 and key sk-proj-1234567890abcdefghijklmno done."
        );
    }

    #[test]
    fn disabled_settings_returns_none() {
        let settings = RedactionSettings::default();
        assert!(RedactionSession::from_settings(&settings).is_none());
    }

    #[test]
    fn stream_only_restores_original_placeholders_once() {
        let mut session = RedactionSession::from_settings(&RedactionSettings {
            enabled: true,
            ..Default::default()
        }).unwrap();
        session.placeholder_for("value");
        let token = session.placeholder_for("{{red");
        let mut restorer = session.stream_restorer(true);
        let first = restorer.push(&token);
        let second = restorer.push("act-0001}}");
        assert_eq!(first + &second + &restorer.finish(), "{{redact-0001}}");
    }

    #[test]
    fn validates_real_regex_and_preserves_legacy_wildcards_without_rematching_tokens() {
        let mut settings: RedactionSettings = serde_json::from_value(json!({
            "enabled":true, "builtinPatterns":false,
            "rules":[
                {"id":"numbered","pattern":"blue[0-9]+","isRegex":true},
                {"id":"digits","pattern":"[0-9]+","isRegex":true},
                {"id":"legacy","pattern":"green*","isRegex":true},
                {"id":"boundary","pattern":r"\b单词\b","isRegex":true}
            ]
        })).unwrap();
        settings.validate().unwrap();
        let mut session = RedactionSession::from_settings(&settings).unwrap();
        let original = "单词 x单词 blue123 blue123 greenfield";
        let masked = session.redact_str(original);
        assert_eq!(masked, "{{redact-0003}} x单词 {{redact-0002}} {{redact-0002}} {{redact-0001}}");
        assert_eq!(session.restore_text(&masked), original);
        assert_eq!(session.reverse.len(), 3);
        for invalid in ["", "sensitive-example["] {
            settings.rules[0].pattern = invalid.to_string();
            let reason = settings.validate().unwrap_err().to_string();
            assert!(reason.contains("第 1 条"));
            assert!(!reason.contains("sensitive-example"));
        }
    }

    #[test]
    fn redact_json_value_skips_image_payloads_and_data_urls() {
        let settings = RedactionSettings {
            enabled: true,
            builtin_patterns: false,
            rules: vec![RedactionRule {
                id: "r1".into(),
                name: "test".into(),
                pattern: "QUJD".into(),
                is_regex: false,
                enabled: true,
            }],
        };
        let mut session = RedactionSession::from_settings(&settings).unwrap();
        let mut body = serde_json::json!({
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "请帮我看一下 QUJD" },
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,QUJD" } },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "QUJD" } }
                ]
            }]
        });
        session.redact_json_value(&mut body);
        assert_eq!(
            body["messages"][0]["content"][0]["text"],
            "请帮我看一下 {{redact-0001}}"
        );
        assert_eq!(
            body["messages"][0]["content"][1]["image_url"]["url"],
            "data:image/png;base64,QUJD"
        );
        assert_eq!(
            body["messages"][0]["content"][2]["source"]["data"],
            "QUJD"
        );
    }
}
