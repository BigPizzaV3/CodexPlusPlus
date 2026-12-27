use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

static WRITE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SessionOptions {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub reasoning_effort: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_request: Option<String>,
}

/// 与轮询游标分开保存，工具执行时落盘不会覆盖正在处理的消息边界。
#[derive(Debug, Clone)]
pub struct SessionOptionsStore {
    path: PathBuf,
    peer: String,
}

impl SessionOptionsStore {
    #[cfg(test)]
    pub(super) fn test_store(path: PathBuf, peer: &str) -> Self {
        Self {
            path,
            peer: peer.to_string(),
        }
    }

    pub fn for_peer(account: &str, peer: &str) -> Self {
        Self::in_directory(&crate::paths::default_app_state_dir(), account, peer)
    }

    fn in_directory(directory: &std::path::Path, account: &str, peer: &str) -> Self {
        let path = directory.join("weixin-session-options").join(format!(
            "{}.json",
            super::session_store::account_key(account)
        ));
        Self {
            path,
            peer: peer.to_string(),
        }
    }

    fn load_all(&self) -> anyhow::Result<BTreeMap<String, SessionOptions>> {
        match std::fs::read(&self.path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).context("微信会话设置损坏")?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn load(&self) -> anyhow::Result<SessionOptions> {
        Ok(self.load_all()?.remove(&self.peer).unwrap_or_default())
    }

    pub fn save(&self, options: SessionOptions) -> anyhow::Result<()> {
        let _guard = WRITE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut all = self.load_all()?;
        let reset_request = all
            .get(&self.peer)
            .and_then(|saved| saved.reset_request.clone());
        all.insert(
            self.peer.clone(),
            SessionOptions {
                reset_request,
                ..options
            },
        );
        crate::settings::atomic_write(&self.path, &serde_json::to_vec_pretty(&all)?)
    }

    pub fn request_reset(&self) -> anyhow::Result<()> {
        let _guard = WRITE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut all = self.load_all()?;
        all.insert(
            self.peer.clone(),
            SessionOptions {
                reset_request: Some(uuid::Uuid::new_v4().to_string()),
                ..SessionOptions::default()
            },
        );
        crate::settings::atomic_write(&self.path, &serde_json::to_vec_pretty(&all)?)
    }

    pub fn complete_reset(&self, request: &str) -> anyhow::Result<()> {
        let _guard = WRITE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut all = self.load_all()?;
        if let Some(saved) = all.get_mut(&self.peer)
            && saved.reset_request.as_deref() == Some(request)
        {
            saved.reset_request = None;
            crate::settings::atomic_write(&self.path, &serde_json::to_vec_pretty(&all)?)?;
        }
        Ok(())
    }
}

pub fn effective_options(defaults: &SessionOptions, overrides: &SessionOptions) -> SessionOptions {
    SessionOptions {
        model: if overrides.model.is_empty() {
            defaults.model.clone()
        } else {
            overrides.model.clone()
        },
        reasoning_effort: if overrides.reasoning_effort.is_empty() {
            defaults.reasoning_effort.clone()
        } else {
            overrides.reasoning_effort.clone()
        },
        reset_request: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ModelCommand<'a> {
    pub key: &'static str,
    pub arg: &'a str,
    pub slash: bool,
}

#[derive(Debug)]
enum ModelParseError {
    Empty,
    CatalogUnavailable,
    NotFound,
    Ambiguous(String),
    InvalidEffort,
}

impl ModelParseError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Empty => anyhow::anyhow!("用法：/model 模型名 [档位] 或 /effort 档位"),
            Self::CatalogUnavailable => anyhow::anyhow!("当前模型目录不可用"),
            Self::NotFound => anyhow::anyhow!("未找到该模型，请使用模型目录中的完整名称"),
            Self::Ambiguous(message) => anyhow::anyhow!("{message}"),
            Self::InvalidEffort => anyhow::anyhow!("无法识别推理强度，请用 /effort 指定档位"),
        }
    }
}

#[derive(Debug)]
pub(super) struct CheckedModelChange {
    pub options: SessionOptions,
    pub change: Value,
    pub reset_effort_from: Option<String>,
}

fn parse_effort(raw: &str) -> Option<&'static str> {
    let effort = raw
        .trim()
        .trim_end_matches("（最高档）")
        .trim_end_matches("(最高档)")
        .trim_end()
        .trim_end_matches("档位")
        .trim()
        .to_ascii_lowercase();
    match effort.as_str() {
        "持续" | "persistent" => Some("persistent"),
        "低" | "low" => Some("low"),
        "中" | "medium" => Some("medium"),
        "高" | "high" => Some("high"),
        "极高" | "xhigh" => Some("xhigh"),
        "none" => Some("none"),
        "minimal" => Some("minimal"),
        "max" => Some("max"),
        "ultra" => Some("ultra"),
        "adaptive" => Some("adaptive"),
        _ => None,
    }
}

/// 只识别独立设置消息，不能把带指令的附件或任务正文当成配置。
/// 斜杠命令总是拦截（忽略 ASCII 大小写）；自然语言仅在单行且结构完整时候选，
/// 仍需结合目录进一步校验，拿不准时放行。
pub(super) fn model_command(text: &str) -> Option<ModelCommand<'_>> {
    let text = text.trim();
    if let Some(after_slash) = text.strip_prefix('/').or_else(|| text.strip_prefix('／')) {
        let after_slash = after_slash.trim_start();
        let (word, rest) = after_slash
            .split_once(char::is_whitespace)
            .unwrap_or((after_slash, ""));
        if word.eq_ignore_ascii_case("model") || word == "模型" {
            return Some(ModelCommand {
                key: "model",
                arg: rest.trim(),
                slash: true,
            });
        }
        if word.eq_ignore_ascii_case("effort") || word == "推理强度" {
            return Some(ModelCommand {
                key: "effort",
                arg: rest.trim(),
                slash: true,
            });
        }
        return None;
    }
    if text.contains(['\n', '\r']) {
        return None;
    }
    let text = text.strip_prefix('把').unwrap_or(text);
    let (verb, rest) = text
        .strip_prefix("切换")
        .map_or((false, text), |s| (true, s.trim_start()));
    for (subject, key) in [
        ("模型推理强度", "effort"),
        ("推理强度", "effort"),
        ("强度", "effort"),
        ("模型", "model"),
    ] {
        let Some(rest) = rest.strip_prefix(subject) else {
            continue;
        };
        let rest = rest.trim_start();
        let verbs: &[&str] = if verb {
            &["为", "到", "至"]
        } else {
            &["切换为", "切换到", "设为", "设置为", "调到", "调为", "改为"]
        };
        let arg = verbs
            .iter()
            .find_map(|v| rest.strip_prefix(v))
            .map(|arg| arg.trim().trim_end_matches('。').trim())?;
        if arg.is_empty() {
            return None;
        }
        if key == "effort" && parse_effort(arg).is_none() {
            return None;
        }
        return Some(ModelCommand {
            key,
            arg,
            slash: false,
        });
    }
    None
}

enum MatchResult<'a> {
    One(&'a str),
    Many(Vec<&'a str>),
    None,
}

fn collect_layer<'a>(models: &[&'a str], predicate: impl Fn(&str) -> bool) -> MatchResult<'a> {
    let mut found = Vec::new();
    for &model in models {
        if predicate(model) && !found.contains(&model) {
            found.push(model);
        }
    }
    match found.len() {
        0 => MatchResult::None,
        1 => MatchResult::One(found[0]),
        _ => MatchResult::Many(found),
    }
}

fn without_provider(model: &str) -> &str {
    model.rsplit_once('/').map_or(model, |(_, tail)| tail)
}

fn without_suffix(model: &str) -> &str {
    model.split_once('[').map_or(model, |(head, _)| head)
}

fn bare_name(model: &str) -> &str {
    without_suffix(without_provider(model))
}

fn match_model_layered<'a>(name: &str, models: &[&'a str]) -> MatchResult<'a> {
    // 1. 精确匹配完整名
    match collect_layer(models, |m| m == name) {
        MatchResult::None => {}
        hit => return hit,
    }
    // 2. 忽略大小写匹配完整名
    match collect_layer(models, |m| m.eq_ignore_ascii_case(name)) {
        MatchResult::None => {}
        hit => return hit,
    }
    // 3. 去掉供应商但保留 [..] 后缀
    match collect_layer(models, |m| without_provider(m).eq_ignore_ascii_case(name)) {
        MatchResult::None => {}
        hit => return hit,
    }
    // 4. 保留供应商但去掉 [..] 后缀
    match collect_layer(models, |m| without_suffix(m).eq_ignore_ascii_case(name)) {
        MatchResult::None => {}
        hit => return hit,
    }
    // 5. 裸名与 gpt- 简写
    collect_layer(models, |m| {
        let bare = bare_name(m);
        bare.eq_ignore_ascii_case(name)
            || (bare
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("gpt-"))
                && bare[4..].replace('-', "").eq_ignore_ascii_case(name))
    })
}

fn split_trailing_effort(arg: &str) -> Option<(&str, &'static str)> {
    for (idx, ch) in arg.char_indices().rev() {
        if ch.is_whitespace() {
            let left = arg[..idx].trim_end();
            let right = arg[idx + ch.len_utf8()..].trim();
            if !left.is_empty()
                && !right.is_empty()
                && let Some(effort) = parse_effort(right)
            {
                return Some((left, effort));
            }
        }
    }
    None
}

fn ambiguous_error(choices: Vec<&str>) -> ModelParseError {
    let lines = choices
        .into_iter()
        .map(|model| format!("/model {model}"))
        .collect::<Vec<_>>()
        .join("\n");
    ModelParseError::Ambiguous(format!("匹配到多个模型，请复制其中一行：\n{lines}"))
}

fn parse_model_change(
    key: &str,
    arg: &str,
    catalog: &Value,
    slash: bool,
) -> Result<Value, ModelParseError> {
    let arg = arg.trim();
    if arg.is_empty() {
        return Err(ModelParseError::Empty);
    }
    if key != "model" {
        let effort = parse_effort(arg).ok_or(ModelParseError::InvalidEffort)?;
        return Ok(json!({ "effort": effort }));
    }
    let models: Vec<&str> = catalog["models"]
        .as_array()
        .ok_or(ModelParseError::CatalogUnavailable)?
        .iter()
        .filter_map(Value::as_str)
        .collect();

    // 先对完整参数做精确匹配（不拆分档位，保护本身含空格或档位词的模型名）
    if let MatchResult::One(model) = collect_layer(&models, |m| m == arg) {
        return Ok(json!({ "model": model }));
    }

    let (model, effort) = if let Some((left, right)) = arg.split_once(['，', ',']) {
        let name = left.trim();
        let effort_raw = right.trim();
        if name.is_empty() {
            return Err(ModelParseError::NotFound);
        }
        let effort = if effort_raw.is_empty() {
            if !slash {
                return Err(ModelParseError::InvalidEffort);
            }
            None
        } else {
            Some(parse_effort(effort_raw).ok_or(ModelParseError::InvalidEffort)?)
        };
        let model = match match_model_layered(name, &models) {
            MatchResult::One(model) => model,
            MatchResult::Many(choices) => return Err(ambiguous_error(choices)),
            MatchResult::None => return Err(ModelParseError::NotFound),
        };
        (model, effort)
    } else if let Some((name, effort)) = split_trailing_effort(arg) {
        match match_model_layered(name, &models) {
            MatchResult::One(model) => (model, Some(effort)),
            MatchResult::Many(choices) => return Err(ambiguous_error(choices)),
            MatchResult::None => match match_model_layered(arg, &models) {
                MatchResult::One(model) => (model, None),
                MatchResult::Many(choices) => return Err(ambiguous_error(choices)),
                MatchResult::None => return Err(ModelParseError::NotFound),
            },
        }
    } else {
        match match_model_layered(arg, &models) {
            MatchResult::One(model) => (model, None),
            MatchResult::Many(choices) => return Err(ambiguous_error(choices)),
            MatchResult::None => {
                // 斜杠命令下若首词能匹配到模型而剩余部分不是合法档位，给出档位错误提示
                if slash
                    && let Some((head, tail)) = arg.split_once(char::is_whitespace)
                    && !tail.trim().is_empty()
                    && !matches!(match_model_layered(head.trim(), &models), MatchResult::None)
                {
                    return Err(ModelParseError::InvalidEffort);
                }
                return Err(ModelParseError::NotFound);
            }
        }
    };

    let mut change = json!({ "model": model });
    if let Some(effort) = effort {
        change["effort"] = json!(effort);
    }
    Ok(change)
}

/// 结合目录解析模型命令：斜杠命令始终返回 `Some(...)`（含报错）；
/// 自然语言仅在完整匹配到合法设置（或明确重名多选）时返回 `Some(...)`，否则返回 `None` 放行。
pub(super) fn resolve_model_command(
    command: ModelCommand<'_>,
    catalog: &Value,
) -> Option<anyhow::Result<Value>> {
    match parse_model_change(command.key, command.arg, catalog, command.slash) {
        Ok(change) => Some(Ok(change)),
        Err(error) => {
            if command.slash || matches!(error, ModelParseError::Ambiguous(_)) {
                Some(Err(error.into_anyhow()))
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
pub(super) fn model_change(key: &str, arg: &str, catalog: &Value) -> anyhow::Result<Value> {
    parse_model_change(key, arg, catalog, true).map_err(ModelParseError::into_anyhow)
}

pub(super) fn checked_model_change(
    catalog: &Value,
    current: &Value,
    change: &Value,
) -> anyhow::Result<CheckedModelChange> {
    let mut applied_change = change.clone();
    let has_model = change.get("model").is_some();
    let has_effort = change.get("effort").is_some();
    let mut options = SessionOptions {
        model: change["model"]
            .as_str()
            .or_else(|| current["model"].as_str())
            .unwrap_or_default()
            .into(),
        reasoning_effort: change["effort"]
            .as_str()
            .or_else(|| current["effort"].as_str())
            .unwrap_or_default()
            .into(),
        reset_request: None,
    };
    if has_model {
        validate_model(catalog, &options.model)?;
        if has_effort {
            validate_effort(catalog, &options)?;
            return Ok(CheckedModelChange {
                options,
                change: applied_change,
                reset_effort_from: None,
            });
        }
        // 只换模型且旧推理强度不被新模型支持时，回到新模型默认档位
        if !options.reasoning_effort.is_empty() && validate_effort(catalog, &options).is_err() {
            let old_effort = options.reasoning_effort.clone();
            let fallback = default_effort(catalog, &options.model);
            options.reasoning_effort = fallback.clone();
            applied_change["effort"] = if fallback.is_empty() {
                Value::Null
            } else {
                json!(fallback)
            };
            return Ok(CheckedModelChange {
                options,
                change: applied_change,
                reset_effort_from: Some(old_effort),
            });
        }
        Ok(CheckedModelChange {
            options,
            change: applied_change,
            reset_effort_from: None,
        })
    } else {
        validate_effort(catalog, &options)?;
        Ok(CheckedModelChange {
            options,
            change: applied_change,
            reset_effort_from: None,
        })
    }
}

impl SessionOptions {
    pub(super) fn apply_change(&mut self, change: &Value) {
        if let Some(model) = change["model"].as_str() {
            self.model = model.into();
        }
        if let Some(effort) = change.get("effort") {
            self.reasoning_effort = effort.as_str().unwrap_or_default().into();
        }
    }

    pub(super) fn model_line(settings: &Value) -> String {
        let value = |key: &str| {
            settings[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("默认")
        };
        format!("模型：{}\n推理强度：{}", value("model"), value("effort"))
    }

    pub(super) fn jiajia_settings(&self) -> Value {
        json!({"configured": true, "model": self.model, "effort": self.reasoning_effort})
    }

    pub(super) fn display_model(&self) -> String {
        let model = if self.model.is_empty() {
            "默认"
        } else {
            &self.model
        };
        let effort = if self.reasoning_effort.is_empty() {
            "默认"
        } else {
            &self.reasoning_effort
        };
        format!("模型：{model}\n推理强度：{effort}")
    }

    pub(super) fn model_reply(&self, label: &str) -> String {
        format!("{label}设置已更新，下一轮生效。\n{}", self.display_model())
    }

    pub(super) fn model_reply_with_note(
        &self,
        label: &str,
        reset_effort_from: Option<&str>,
    ) -> String {
        let mut reply = self.model_reply(label);
        if let Some(old) = reset_effort_from {
            if self.reasoning_effort.is_empty() {
                reply.push_str(&format!(
                    "\n原推理强度 {old} 不受新模型支持，已恢复为新模型默认档位。"
                ));
            } else {
                reply.push_str(&format!(
                    "\n原推理强度 {old} 不受新模型支持，已恢复为新模型默认档位（{}）。",
                    self.reasoning_effort
                ));
            }
        }
        reply
    }
}

pub fn session_tool_spec() -> Value {
    json!({
        "type": "function", "name": "weixin_session_settings",
        "description": "查看或按用户明确要求修改当前微信联系人的模型及推理强度。get 查看，set 保存 model/reasoningEffort，空字符串继承连接默认值，reset 显式重置会话并清除联系人覆盖值。设置及重置均从下一条消息生效，保留原历史，不改当前回合或全局配置。",
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type":"string","enum":["get","set","reset"]},
                "model": {"type":"string"},
                "reasoningEffort": {"type":"string"}
            },
            "required":["action"], "additionalProperties":false
        }
    })
}

impl SessionOptions {
    pub fn resolve_for_turn(&self, defaults: &Self, catalog: &Value) -> (Self, bool) {
        let resolved = self.resolve(defaults, catalog);
        if self.model.is_empty() && self.reasoning_effort.is_empty() {
            return (resolved, false);
        }
        if self.validate_resolved(catalog, &resolved).is_ok() {
            return (resolved, false);
        }
        (Self::default().resolve(defaults, catalog), true)
    }

    pub(super) fn validate_resolved(&self, catalog: &Value, resolved: &Self) -> anyhow::Result<()> {
        // 连接默认模型可能来自原生配置而不在公开目录中，只校验联系人的覆盖值。
        if self.model.is_empty() {
            validate_effort(catalog, resolved)
        } else {
            validate_options(catalog, resolved)
        }
    }

    pub fn with_defaults(&self, defaults: &Self) -> Self {
        effective_options(defaults, self)
    }

    pub fn resolve(&self, defaults: &Self, catalog: &Value) -> Self {
        let mut resolved = self.with_defaults(defaults);
        if resolved.model.is_empty() {
            resolved.model = catalog["model"]
                .as_str()
                .or_else(|| catalog["default_model"].as_str())
                .unwrap_or_default()
                .to_string();
        }
        if resolved.reasoning_effort.is_empty() {
            resolved.reasoning_effort =
                catalog["modelMetadata"][&resolved.model]["defaultReasoningEffort"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
        }
        resolved
    }
}

pub fn updated_options(
    catalog: &Value,
    defaults: &SessionOptions,
    previous: &SessionOptions,
    args: &serde_json::Map<String, Value>,
) -> anyhow::Result<SessionOptions> {
    if !args.contains_key("model") && !args.contains_key("reasoningEffort") {
        bail!("没有指定需要修改的设置");
    }
    let mut next = previous.clone();
    if let Some(value) = args.get("model") {
        next.model = value
            .as_str()
            .context("model 必须为字符串")?
            .trim()
            .to_string();
    }
    if let Some(value) = args.get("reasoningEffort") {
        next.reasoning_effort = value
            .as_str()
            .context("reasoningEffort 必须为字符串")?
            .trim()
            .to_string();
    }
    next.validate_resolved(catalog, &next.resolve(defaults, catalog))?;
    Ok(next)
}

pub fn apply_native_model_defaults(
    defaults: &mut SessionOptions,
    catalog: &mut Value,
    response: &Value,
) {
    let Some(models) = response["data"].as_array() else {
        return;
    };
    for model in models {
        let Some(name) = model["model"].as_str().or_else(|| model["id"].as_str()) else {
            continue;
        };
        if defaults.model.is_empty() && model["isDefault"] == true {
            defaults.model = name.to_string();
        }
        for key in ["defaultReasoningEffort", "supportedReasoningEfforts"] {
            if catalog["modelMetadata"][name][key].is_null()
                && let Some(value) = model.get(key)
            {
                catalog["modelMetadata"][name][key] = value.clone();
            }
        }
    }
}

pub(super) fn supported_efforts(catalog: &Value, model: &str) -> Option<Vec<String>> {
    if model.is_empty() {
        return None;
    }
    let metadata = &catalog["modelMetadata"][model];
    let levels = metadata
        .get("supportedReasoningEfforts")
        .or_else(|| metadata.get("supported_reasoning_levels"))
        .or_else(|| metadata.get("supportedReasoningLevels"))
        .and_then(Value::as_array)?;
    Some(
        levels
            .iter()
            .filter_map(|level| {
                level
                    .as_str()
                    .or_else(|| level.get("effort").and_then(Value::as_str))
                    .or_else(|| level.get("reasoningEffort").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .collect(),
    )
}

pub(super) fn default_effort(catalog: &Value, model: &str) -> String {
    if model.is_empty() {
        return String::new();
    }
    let candidate = catalog["modelMetadata"][model]["defaultReasoningEffort"]
        .as_str()
        .or_else(|| catalog["modelMetadata"][model]["default_reasoning_level"].as_str())
        .or_else(|| catalog["modelMetadata"][model]["defaultReasoningLevel"].as_str())
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    if candidate.is_empty() {
        return candidate;
    }
    let check = SessionOptions {
        model: model.to_string(),
        reasoning_effort: candidate.clone(),
        reset_request: None,
    };
    if validate_effort(catalog, &check).is_ok() {
        candidate
    } else {
        String::new()
    }
}

fn validate_model(catalog: &Value, model: &str) -> anyhow::Result<()> {
    if !model.is_empty() {
        let available = catalog["models"].as_array().context("当前模型目录不可用")?;
        if !available.iter().any(|item| item.as_str() == Some(model)) {
            bail!("该模型不在当前模型列表中，请先查看可用模型");
        }
    }
    Ok(())
}

pub fn validate_options(catalog: &Value, options: &SessionOptions) -> anyhow::Result<()> {
    validate_model(catalog, &options.model)?;
    validate_effort(catalog, options)
}

pub(super) fn validate_effort(catalog: &Value, options: &SessionOptions) -> anyhow::Result<()> {
    if !options.model.is_empty() {
        if let Some(levels) = supported_efforts(catalog, &options.model) {
            if !options.reasoning_effort.is_empty()
                && !levels
                    .iter()
                    .any(|level| level == &options.reasoning_effort)
            {
                if levels.is_empty() {
                    bail!("当前模型不支持该推理强度");
                }
                bail!(
                    "当前模型不支持推理强度 {}，可用档位：{}",
                    options.reasoning_effort,
                    levels.join(" / ")
                );
            }
            return Ok(());
        }
        if ![
            "",
            "none",
            "minimal",
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "ultra",
            "persistent",
        ]
        .contains(&options.reasoning_effort.as_str())
        {
            bail!("当前模型目录未声明该推理强度");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_only_preserves_a_native_model_but_cannot_select_an_unknown_model() {
        let catalog =
            json!({"models":[], "modelMetadata":{"native":{"supportedReasoningEfforts":["low"]}}});
        let current = json!({"model":"native"});
        let change = json!({"effort":"low"});
        let resolved = checked_model_change(&catalog, &current, &change)
            .unwrap()
            .options;
        assert_eq!(resolved.model, "native");
        let err = checked_model_change(&catalog, &current, &json!({"effort":"high"}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("low"), "不支持的档位应提示可用档位：{err}");
        assert!(checked_model_change(&catalog, &current, &json!({"model":"unknown"})).is_err());
        let overrides = SessionOptions {
            reasoning_effort: "low".into(),
            ..Default::default()
        };
        assert_eq!(
            overrides.resolve_for_turn(&resolved, &catalog),
            (resolved, false)
        );
        let args = json!({"reasoningEffort":"low"});
        assert_eq!(
            updated_options(
                &catalog,
                &SessionOptions {
                    model: "native".into(),
                    ..Default::default()
                },
                &SessionOptions::default(),
                args.as_object().unwrap()
            )
            .unwrap(),
            overrides
        );
    }

    #[test]
    fn weixin_short_model_names_require_a_unique_route() {
        let cmd = model_command("模型切换到6.3astra，持续 档位（最高档）").unwrap();
        assert!(!cmd.slash);
        let mut catalog = json!({"models":["cpx-a/gpt-6.3-astra"]});
        assert_eq!(
            model_change(cmd.key, cmd.arg, &catalog).unwrap(),
            json!({"model":"cpx-a/gpt-6.3-astra","effort":"persistent"})
        );
        catalog["models"]
            .as_array_mut()
            .unwrap()
            .push(json!("cpx-b/gpt-6.3-astra"));
        assert!(model_change(cmd.key, cmd.arg, &catalog).is_err());
        assert_eq!(
            model_change("model", "5mini", &json!({"models":["a/gpt-5-mini"]})).unwrap()["model"],
            "a/gpt-5-mini"
        );
        assert_eq!(
            model_change("effort", "高", &catalog).unwrap(),
            json!({"effort":"high"})
        );
        assert!(model_command("解释一下模型切换到6.3astra").is_none());
    }

    #[test]
    fn natural_language_never_swallows_normal_tasks_while_slash_commands_report_errors() {
        let catalog = json!({"models":["cpx-a/gpt-5", "cpx-a/gpt-6.3-astra"]});
        // 普通任务句子必须放行，不能被当成设置吞掉
        for sentence in [
            "把模型切换到 gpt-5 后帮我排查登录报错",
            "模型切换到 X 之后还是很慢，怎么回事",
            "把模型切换到 gpt-5\n然后帮我查日志",
            "把模型切换到 nonexistent-model",
            "把推理强度调到高之后还是慢",
        ] {
            let resolved =
                model_command(sentence).and_then(|cmd| resolve_model_command(cmd, &catalog));
            assert!(resolved.is_none(), "应放行普通消息：{sentence}");
        }
        // 单行完整设置应被拦截并正确解析
        let ok = model_command("把模型切换到 gpt-5，高。")
            .and_then(|cmd| resolve_model_command(cmd, &catalog))
            .unwrap()
            .unwrap();
        assert_eq!(ok, json!({"model": "cpx-a/gpt-5", "effort": "high"}));
        // 斜杠命令忽略 ASCII 大小写，且非法参数仍明确报错
        for slash in [
            "/Model gpt-5",
            "／MODEL gpt-5",
            "/Effort high",
            "／EFFORT 高",
        ] {
            let cmd = model_command(slash).unwrap();
            assert!(cmd.slash, "{slash}");
            assert!(
                resolve_model_command(cmd, &catalog).unwrap().is_ok(),
                "{slash}"
            );
        }
        for bad_slash in [
            "/Model",
            "/Effort",
            "/Model unknown",
            "/Model gpt-5 bogus",
            "/Effort bogus",
        ] {
            let cmd = model_command(bad_slash).unwrap();
            assert!(cmd.slash, "{bad_slash}");
            assert!(
                resolve_model_command(cmd, &catalog).unwrap().is_err(),
                "{bad_slash}"
            );
        }
    }

    #[test]
    fn model_change_matches_by_priority_layers_without_guessing_provider() {
        // 1. 精确完整名（含空格与档位词）
        let spaced =
            json!({"models":["provider/My Model high", "provider/My Model", "OpenAI GPT 5"]});
        assert_eq!(
            model_change("model", "provider/My Model high", &spaced).unwrap(),
            json!({"model": "provider/My Model high"})
        );
        // 2. 忽略大小写匹配完整名（支持空格与末尾档位剥离）
        assert_eq!(
            model_change("model", "openai gpt 5", &spaced).unwrap(),
            json!({"model": "OpenAI GPT 5"})
        );
        assert_eq!(
            model_change("model", "openai gpt 5 high", &spaced).unwrap(),
            json!({"model": "OpenAI GPT 5", "effort": "high"})
        );
        // 3. 去掉供应商保留 [..] 后缀
        let suffixed = json!({"models":["cpx-a/gpt-5[1M]", "cpx-b/gpt-5[256k]"]});
        assert_eq!(
            model_change("model", "gpt-5[1M]", &suffixed).unwrap(),
            json!({"model": "cpx-a/gpt-5[1M]"})
        );
        let dup_suffix = json!({"models":["cpx-a/gpt-5[1M]", "cpx-b/gpt-5[1M]"]});
        assert!(
            model_change("model", "gpt-5[1M]", &dup_suffix).is_err(),
            "同后缀多供应商不猜"
        );
        // 4. 保留供应商去掉 [..] 后缀
        assert_eq!(
            model_change("model", "cpx-a/gpt-5", &dup_suffix).unwrap(),
            json!({"model": "cpx-a/gpt-5[1M]"})
        );
        let same_provider_multi = json!({"models":["cpx-a/gpt-5[1M]", "cpx-a/gpt-5[256k]"]});
        assert!(
            model_change("model", "cpx-a/gpt-5", &same_provider_multi).is_err(),
            "同供应商多窗口应提示选择"
        );
        // 5. 裸名与 gpt- 简写（多供应商时提示选择，唯一时命中）
        assert!(model_change("model", "gpt-5", &dup_suffix).is_err());
        assert_eq!(
            model_change("model", "5[1M]", &json!({"models":["cpx-a/gpt-5"]})).is_err(),
            true
        );
        assert_eq!(
            model_change(
                "model",
                "5mini",
                &json!({"models":["cpx-a/gpt-5-mini[1M]"]})
            )
            .unwrap(),
            json!({"model": "cpx-a/gpt-5-mini[1M]"})
        );
    }

    #[test]
    fn switching_model_resets_unsupported_effort_to_default_while_explicit_effort_errors() {
        let catalog = json!({
            "models": ["m-astra", "m-basic", "m-no-default"],
            "modelMetadata": {
                "m-astra": {"defaultReasoningEffort": "high", "supportedReasoningEfforts": ["low", "high", "persistent"]},
                "m-basic": {"defaultReasoningEffort": "medium", "supportedReasoningEfforts": ["low", "medium", "high"]},
                "m-no-default": {"supportedReasoningEfforts": ["low", "high"]}
            }
        });
        let current = json!({"model": "m-astra", "effort": "persistent"});
        // 只换模型且旧档位不被支持：回退到新模型默认档位
        let checked =
            checked_model_change(&catalog, &current, &json!({"model": "m-basic"})).unwrap();
        assert_eq!(checked.options.model, "m-basic");
        assert_eq!(checked.options.reasoning_effort, "medium");
        assert_eq!(
            checked.change,
            json!({"model": "m-basic", "effort": "medium"})
        );
        assert_eq!(checked.reset_effort_from.as_deref(), Some("persistent"));
        let reply = checked
            .options
            .model_reply_with_note("直连", checked.reset_effort_from.as_deref());
        assert!(
            reply.contains("persistent") && reply.contains("medium"),
            "{reply}"
        );

        // 新模型未声明默认档位时回退为 null / 默认
        let checked =
            checked_model_change(&catalog, &current, &json!({"model": "m-no-default"})).unwrap();
        assert_eq!(checked.options.reasoning_effort, "");
        assert_eq!(
            checked.change,
            json!({"model": "m-no-default", "effort": null})
        );
        assert_eq!(checked.reset_effort_from.as_deref(), Some("persistent"));

        // 明确指定不支持的档位：报错并提示可用档位
        let err = checked_model_change(
            &catalog,
            &current,
            &json!({"model": "m-basic", "effort": "persistent"}),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("low / medium / high"), "{err}");
    }

    #[test]
    fn explicit_resets_clear_overrides_and_do_not_clear_newer_requests() {
        let temp = tempfile::tempdir().unwrap();
        let first = SessionOptionsStore::in_directory(temp.path(), "Bot.1@wx", "peer-a");
        let other = SessionOptionsStore::in_directory(temp.path(), "Bot.1@wx", "peer-b");
        other
            .save(SessionOptions {
                model: "other-model".into(),
                ..SessionOptions::default()
            })
            .unwrap();
        first.request_reset().unwrap();
        let request = first.load().unwrap().reset_request.unwrap();
        first
            .save(SessionOptions {
                model: "m".into(),
                ..SessionOptions::default()
            })
            .unwrap();
        assert_eq!(
            first.load().unwrap().reset_request.as_deref(),
            Some(request.as_str())
        );
        assert!(other.load().unwrap().reset_request.is_none());
        first.request_reset().unwrap();
        first.complete_reset(&request).unwrap();
        let next = first.load().unwrap().reset_request.unwrap();
        assert_ne!(request, next);
        first.complete_reset(&next).unwrap();
        assert!(first.load().unwrap().reset_request.is_none());
        assert_eq!(first.load().unwrap(), SessionOptions::default());
        assert_eq!(other.load().unwrap().model, "other-model");
    }

    #[test]
    fn stale_contact_options_fall_back_to_current_defaults_before_a_turn() {
        let defaults = SessionOptions {
            model: "current".into(),
            reasoning_effort: "low".into(),
            ..SessionOptions::default()
        };
        let catalog = json!({"models":["current","other"],"modelMetadata":{
            "current":{"supportedReasoningEfforts":["low"]},
            "other":{"supportedReasoningEfforts":["high"]}
        }});
        for options in [
            SessionOptions {
                model: "removed".into(),
                ..SessionOptions::default()
            },
            SessionOptions {
                model: "current".into(),
                reasoning_effort: "high".into(),
                ..SessionOptions::default()
            },
        ] {
            let (resolved, recovered) = options.resolve_for_turn(&defaults, &catalog);
            assert!(recovered);
            assert_eq!(resolved, defaults);
        }
        let valid = SessionOptions {
            model: "other".into(),
            reasoning_effort: "high".into(),
            ..SessionOptions::default()
        };
        assert_eq!(
            valid.resolve_for_turn(&defaults, &catalog),
            (valid.clone(), false)
        );
        assert_eq!(
            SessionOptions::default().resolve_for_turn(&defaults, &json!({})),
            (defaults, false)
        );
    }

    #[test]
    fn native_default_model_is_resolved_before_validating_saved_effort() {
        let mut defaults = SessionOptions::default();
        let mut catalog = json!({"model":"", "models":[], "modelMetadata":{}});
        apply_native_model_defaults(
            &mut defaults,
            &mut catalog,
            &json!({"data":[{
                "model":"native-default", "isDefault":true, "defaultReasoningEffort":"low",
                "supportedReasoningEfforts":[{"reasoningEffort":"low"}]
            }]}),
        );
        let saved = SessionOptions {
            reasoning_effort: "high".into(),
            ..SessionOptions::default()
        };
        let (resolved, recovered) = saved.resolve_for_turn(&defaults, &catalog);
        assert!(recovered);
        assert_eq!(resolved.model, "native-default");
        assert_eq!(resolved.reasoning_effort, "low");
        let saved = SessionOptions {
            reasoning_effort: "low".into(),
            ..SessionOptions::default()
        };
        assert!(!saved.resolve_for_turn(&defaults, &catalog).1);
        assert!(defaults.reasoning_effort.is_empty());
    }

    #[test]
    fn account_paths_do_not_collide_or_load_unpublished_options() {
        let temp = tempfile::tempdir().unwrap();
        let accounts = [
            "a/b",
            "a\\b",
            "a:b",
            "a\0b",
            "a_b",
            "A_b",
            "",
            "../a",
            "中文",
            "Bot@wx.example",
            "bot@wx.example",
            "default",
        ];
        let mut paths = std::collections::BTreeSet::new();
        for (index, account) in accounts.iter().enumerate() {
            let store = SessionOptionsStore::in_directory(temp.path(), account, "peer");
            assert!(paths.insert(store.path.to_string_lossy().to_lowercase()));
            store
                .save(SessionOptions {
                    model: index.to_string(),
                    reasoning_effort: String::new(),
                    reset_request: None,
                })
                .unwrap();
        }
        for (index, account) in accounts.iter().enumerate() {
            assert_eq!(
                SessionOptionsStore::in_directory(temp.path(), account, "peer")
                    .load()
                    .unwrap()
                    .model,
                index.to_string()
            );
        }
        let legacy = temp.path().join("weixin-session-options-ordinary_123.json");
        std::fs::write(
            &legacy,
            br#"{"peer":{"model":"legacy","reasoningEffort":"low"}}"#,
        )
        .unwrap();
        let store = SessionOptionsStore::in_directory(temp.path(), "ordinary_123", "peer");
        assert_ne!(store.path, legacy);
        assert_eq!(store.load().unwrap(), SessionOptions::default());
        let upper = temp.path().join("weixin-session-options-Upper_123.json");
        std::fs::write(&upper, br#"{"peer":{"model":"legacy-upper"}}"#).unwrap();
        let store = SessionOptionsStore::in_directory(temp.path(), "Upper_123", "peer");
        assert_eq!(store.load().unwrap(), SessionOptions::default());
        store
            .save(SessionOptions {
                model: "new".into(),
                reasoning_effort: String::new(),
                reset_request: None,
            })
            .unwrap();
        assert_eq!(store.load().unwrap().model, "new");
        assert!(
            std::fs::read_to_string(upper)
                .unwrap()
                .contains("legacy-upper")
        );
    }

    #[test]
    fn next_message_reloads_overrides_and_clearing_uses_connection_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let a = SessionOptionsStore::in_directory(temp.path(), "account", "a");
        let b = SessionOptionsStore::in_directory(temp.path(), "account", "b");
        let defaults = SessionOptions {
            model: "global".into(),
            reasoning_effort: "low".into(),
            reset_request: None,
        };
        let current = effective_options(&defaults, &a.load().unwrap());
        let overrides = SessionOptions {
            model: "override".into(),
            reasoning_effort: "high".into(),
            reset_request: None,
        };
        a.save(overrides.clone()).unwrap();
        assert_eq!(current, defaults);
        assert_eq!(effective_options(&defaults, &a.load().unwrap()), overrides);
        assert_eq!(effective_options(&defaults, &b.load().unwrap()), defaults);
        a.save(SessionOptions::default()).unwrap();
        let next = effective_options(&defaults, &a.load().unwrap());
        assert_eq!(next, defaults);
        let catalog = json!({"models":["global","override"],"modelMetadata":{
            "global":{"supportedReasoningEfforts":[{"reasoningEffort":"low"}]},
            "override":{"supportedReasoningEfforts":[{"reasoningEffort":"high"}]}
        }});
        validate_options(&catalog, &next).unwrap();
        assert!(
            validate_options(
                &catalog,
                &SessionOptions {
                    model: "global".into(),
                    reasoning_effort: "high".into(),
                    reset_request: None,
                }
            )
            .is_err()
        );
    }

    #[test]
    fn metadata_effort_shapes_are_validated() {
        for key in [
            "supportedReasoningEfforts",
            "supported_reasoning_levels",
            "supportedReasoningLevels",
        ] {
            for levels in [
                json!(["low"]),
                json!([{"effort":"low"}]),
                json!([{"reasoningEffort":"low"}]),
            ] {
                let mut catalog = json!({"models":["m"],"modelMetadata":{"m":{}}});
                catalog["modelMetadata"]["m"][key] = levels;
                validate_options(
                    &catalog,
                    &SessionOptions {
                        model: "m".into(),
                        reasoning_effort: "low".into(),
                        reset_request: None,
                    },
                )
                .unwrap();
                assert!(
                    validate_options(
                        &catalog,
                        &SessionOptions {
                            model: "m".into(),
                            reasoning_effort: "high".into(),
                            reset_request: None,
                        }
                    )
                    .is_err()
                );
            }
        }
    }

    #[test]
    fn session_options_are_scoped_and_survive_reload() {
        let temp = tempfile::tempdir().unwrap();
        let a = SessionOptionsStore {
            path: temp.path().join("options.json"),
            peer: "a".into(),
        };
        let b = SessionOptionsStore {
            peer: "b".into(),
            ..a.clone()
        };
        a.save(SessionOptions {
            model: "m".into(),
            reasoning_effort: "low".into(),
            reset_request: None,
        })
        .unwrap();
        assert_eq!(b.load().unwrap(), SessionOptions::default());
        b.save(SessionOptions {
            model: "n".into(),
            reasoning_effort: "high".into(),
            reset_request: None,
        })
        .unwrap();
        assert_eq!(a.load().unwrap().reasoning_effort, "low");
        assert_eq!(b.load().unwrap().model, "n");
    }

    #[test]
    fn invalid_models_and_unsupported_efforts_are_rejected() {
        let catalog = json!({"models":["m"],"modelMetadata":{"m":{"supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"high"}]}}});
        let mut options = SessionOptions {
            model: "m".into(),
            reasoning_effort: "low".into(),
            reset_request: None,
        };
        validate_options(&catalog, &options).unwrap();
        options.reasoning_effort = "xhigh".into();
        assert!(validate_options(&catalog, &options).is_err());
        options.model = "unknown".into();
        assert!(validate_options(&catalog, &options).is_err());
    }

    #[test]
    fn remote_change_and_reset_use_connection_defaults_not_previous_turn() {
        let catalog = json!({"models":["m","n"],"modelMetadata":{
            "m":{"supportedReasoningEfforts":[{"reasoningEffort":"high"}]},
            "n":{"supportedReasoningEfforts":[{"reasoningEffort":"low"}]}
        }});
        let defaults = SessionOptions {
            model: "m".into(),
            reasoning_effort: "high".into(),
            reset_request: None,
        };
        let args = json!({"model":"n","reasoningEffort":"low"});
        let next = updated_options(
            &catalog,
            &defaults,
            &SessionOptions::default(),
            args.as_object().unwrap(),
        )
        .unwrap();
        assert_eq!(next.model, "n");
        let reset = json!({"model":"","reasoningEffort":""});
        let reset =
            updated_options(&catalog, &defaults, &next, reset.as_object().unwrap()).unwrap();
        assert_eq!(reset.with_defaults(&defaults), defaults);
        let invalid = json!({"reasoningEffort":"high"});
        assert!(updated_options(&catalog, &defaults, &next, invalid.as_object().unwrap()).is_err());
        assert_eq!(next.reasoning_effort, "low");
    }

    #[test]
    fn inherited_effort_uses_model_default_when_global_effort_is_unset() {
        let defaults = SessionOptions {
            model: "m".into(),
            reasoning_effort: String::new(),
            reset_request: None,
        };
        let catalog = json!({"model":"m","models":["m"],"modelMetadata":{
            "m":{"defaultReasoningEffort":"adaptive","supportedReasoningEfforts":[{"reasoningEffort":"adaptive"}]}
        }});
        let inherited = SessionOptions::default().resolve(&defaults, &catalog);
        assert_eq!(inherited.reasoning_effort, "adaptive");
        validate_options(&catalog, &inherited).unwrap();
    }
}
