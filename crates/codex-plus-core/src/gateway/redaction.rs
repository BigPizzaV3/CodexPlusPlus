//! 网关敏感数据脱敏与还原（#3181）。
//!
//! 开启后，请求发往上游之前把用户消息 / 工具输出中命中规则的密钥、口令或自定义敏感片段替换成
//! 占位符 `{{redact-0001}}`；模型回复（含流式 SSE 跨分片）返回客户端之前再按映射表还原回原文。
//! 默认关闭（opt-in），关闭时零开销；采用零外部依赖扫描，无 ReDoS 风险。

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
    /// 支持 `*` 通配符前缀/后缀模式（或兼容旧 `regex:` 标记的通配匹配）；false 为精确字面量匹配。
    #[serde(default)]
    pub is_regex: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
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
}

/// 协议元数据键：不能脱敏，以免破坏模型名、角色、工具调用 ID 等协议结构。
const SKIP_KEYS: &[&str] = &[
    "model",
    "role",
    "type",
    "id",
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
}

impl RedactionSession {
    pub fn from_settings(settings: &RedactionSettings) -> Option<Self> {
        if !settings.enabled {
            return None;
        }
        let mut literals = Vec::new();
        let mut wildcards = Vec::new();
        for rule in &settings.rules {
            if !rule.enabled || rule.pattern.trim().is_empty() {
                continue;
            }
            let pat = rule.pattern.as_str();
            if rule.is_regex || pat.contains('*') {
                // 支持 `prefix*suffix` 或 `prefix*` 形式的高速边界扫描（例如 `SECRET_*`）
                if let Some((prefix, suffix)) = pat.split_once('*') {
                    if !prefix.is_empty() {
                        wildcards.push((prefix.to_string(), suffix.to_string()));
                    }
                } else {
                    literals.push(pat.to_string());
                }
            } else {
                literals.push(pat.to_string());
            }
        }
        if !settings.builtin_patterns && literals.is_empty() && wildcards.is_empty() {
            return None;
        }
        Some(Self {
            forward: HashMap::new(),
            reverse: HashMap::new(),
            next_id: 1,
            builtin_patterns: settings.builtin_patterns,
            literals,
            wildcards,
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
        let mut current = input.to_string();

        // 1. 自定义精确字面量规则
        let literals = self.literals.clone();
        for lit in literals {
            if !lit.is_empty() && current.contains(lit.as_str()) {
                let placeholder = self.placeholder_for(&lit);
                current = current.replace(&lit, &placeholder);
            }
        }

        // 2. 自定义通配规则（prefix*suffix，匹配连续非空白 token）
        let wildcards = self.wildcards.clone();
        for (prefix, suffix) in wildcards {
            let found = find_wildcard_tokens(&current, &prefix, &suffix);
            for secret in found {
                let placeholder = self.placeholder_for(&secret);
                current = current.replace(&secret, &placeholder);
            }
        }

        // 3. 内置高置信度密钥识别（PEM 私钥 + 常见 API Key / Token）
        if self.builtin_patterns {
            let found = find_builtin_secrets(&current);
            for secret in found {
                let placeholder = self.placeholder_for(&secret);
                current = current.replace(&secret, &placeholder);
            }
        }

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
        if self.reverse.is_empty() || !input.contains(PLACEHOLDER_PREFIX) {
            return input.to_string();
        }
        let mut out = input.to_string();
        for (placeholder, secret) in &self.reverse {
            if out.contains(placeholder.as_str()) {
                out = out.replace(placeholder, secret);
            }
        }
        out
    }

    /// 针对 JSON 字符串值还原占位符（在 SSE/JSON 转义文本中安全还原，使用 JSON 字符串转义）。
    pub fn restore_json_encoded_bytes(&self, input: &str) -> String {
        if self.reverse.is_empty() || !input.contains(PLACEHOLDER_PREFIX) {
            return input.to_string();
        }
        let mut out = input.to_string();
        for (placeholder, secret) in &self.reverse {
            if out.contains(placeholder.as_str()) {
                let escaped = serde_json::to_string(secret)
                    .map(|s| s[1..s.len() - 1].to_string())
                    .unwrap_or_else(|_| secret.clone());
                out = out.replace(placeholder, &escaped);
            }
        }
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

fn find_wildcard_tokens(text: &str, prefix: &str, suffix: &str) -> Vec<String> {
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
            out.push(candidate.to_string());
        }
        offset = start + token_len.max(prefix.len());
    }
    out
}

fn find_builtin_secrets(text: &str) -> Vec<String> {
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
                    found.push(text[start..end].to_string());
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
                    let candidate = &text[start..end];
                    if !found.iter().any(|existing| existing == candidate) {
                        found.push(candidate.to_string());
                    }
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
        let restored = if self.json_escaped {
            self.session.restore_json_encoded_bytes(&self.pending)
        } else {
            self.session.restore_text(&self.pending)
        };
        let hold = trailing_partial_placeholder_len(&restored);
        if hold == 0 {
            self.pending.clear();
            restored
        } else {
            let split = restored.len() - hold;
            self.pending = restored[split..].to_string();
            restored[..split].to_string()
        }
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
