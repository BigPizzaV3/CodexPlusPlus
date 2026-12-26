use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use rusqlite::Connection;
use serde_json::Value;

use crate::settings::{RelayMode, RelayProfile, RelayProtocol};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CcsImportOrigin {
    pub kind: String,
    pub database: String,
    pub source_id: String,
}

fn legacy_source_id_matches(profile_id: &str, source_id: &str) -> bool {
    let base = format!("ccs-{}", sanitize_id(source_id));
    profile_id == base || profile_id.strip_prefix(&format!("{base}-"))
        .and_then(|suffix| suffix.parse::<u64>().ok()).is_some_and(|suffix| suffix >= 2)
}

fn legacy_profile_matches_source(profile: &RelayProfile, provider: &CcsProviderImport) -> bool {
    legacy_source_id_matches(&profile.id, &provider.source_id)
        && (profile.name.ends_with("（ccswitch）") || profile.name.ends_with("(ccswitch)"))
        && strip_ccs_name_suffix(&profile.name) == strip_ccs_name_suffix(&provider.name)
        && profile.protocol == provider.protocol
        && profile.upstream_base_url.trim().trim_end_matches('/') == provider.base_url.trim().trim_end_matches('/')
}

/// 来源身份来自实际解析成功的库路径；常规 DB 替换不会改变身份。
pub fn import_providers_with_origins(
    settings: &mut crate::settings::BackendSettings,
    source: &CcsProviderSource,
    bindings: &std::collections::BTreeMap<String, String>,
) -> anyhow::Result<(usize, usize)> {
    if source.providers.is_empty() {
        return Ok((0, 0));
    }
    let mut source_ids = std::collections::HashSet::new();
    for provider in &source.providers {
        anyhow::ensure!(!provider.source_id.trim().is_empty() && source_ids.insert(&provider.source_id),
            "cc-switch 来源 ID 为空或重复，未导入任何供应商");
    }
    let database = source.db_path.canonicalize()?.to_string_lossy().to_string();
    let mut next = settings.clone();
    let mut imported = 0;
    let mut linked = 0;
    for provider in &source.providers {
        let origin = CcsImportOrigin {
            kind: "cc-switch".into(),
            database: database.clone(),
            source_id: provider.source_id.clone(),
        };
        let existing: Vec<_> = next
            .ccs_import_sources
            .iter()
            .filter(|(id, value)| {
                **value == origin && next.relay_profiles.iter().any(|p| &p.id == *id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        if existing.len() > 1 {
            anyhow::bail!("同一 cc-switch 来源已关联多个供应商，请先明确关联关系");
        }
        if !existing.is_empty() {
            if bindings
                .get(&provider.source_id)
                .is_some_and(|id| id != &existing[0])
            {
                anyhow::bail!("此 cc-switch 来源已经导入，不能自动改绑其他供应商");
            }
            continue;
        }
        let explicit = bindings
            .get(&provider.source_id)
            .filter(|id| !id.trim().is_empty());
        let candidates: Vec<_> = next
            .relay_profiles
            .iter()
            .filter(|profile| {
                legacy_profile_matches_source(profile, provider)
                    && !next.ccs_import_sources.contains_key(&profile.id)
            })
            .map(|profile| profile.id.clone())
            .collect();
        let target = if let Some(id) = explicit {
            if !next.relay_profiles.iter().any(|profile| &profile.id == id) {
                anyhow::bail!("关联供应商不存在：{id}");
            }
            if next
                .ccs_import_sources
                .get(id)
                .is_some_and(|old| old != &origin)
            {
                anyhow::bail!("供应商 {id} 已关联其他来源，不能覆盖来源");
            }
            Some(id.clone())
        } else if candidates.len() == 1 {
            let profile = next.relay_profiles.iter().find(|profile| profile.id == candidates[0]).expect("candidate profile");
            anyhow::ensure!(source.providers.iter().filter(|source| legacy_profile_matches_source(profile, source)).count() == 1,
                "多个 cc-switch 来源匹配同一旧供应商，请显式选择来源关联，未自动合并");
            Some(candidates[0].clone())
        } else {
            if candidates.len() > 1
                || next.relay_profiles.iter().any(|profile| {
                    !next.ccs_import_sources.contains_key(&profile.id)
                        && legacy_source_id_matches(&profile.id, &provider.source_id)
                })
            {
                anyhow::bail!(
                    "旧 cc-switch 供应商「{}」来源不明确，请在导入菜单选择已有供应商进行关联",
                    provider.name
                );
            }
            None
        };
        if let Some(id) = target {
            next.ccs_import_sources.insert(id, origin);
            linked += 1;
        } else {
            let ids: Vec<_> = next
                .relay_profiles
                .iter()
                .map(|profile| profile.id.clone())
                .collect();
            let profile = relay_profile_from_ccs(provider, &ids);
            next.ccs_import_sources.insert(profile.id.clone(), origin);
            next.relay_profiles.push(profile);
            imported += 1;
        }
    }
    *settings = next;
    Ok((imported, linked))
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CcsProviderImport {
    pub source_id: String,
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    pub protocol: RelayProtocol,
    pub config_contents: String,
    pub auth_contents: String,
    #[serde(default)]
    pub catalog: ImportedCatalog,
}

/// 只导入支持的目录字段，不把源目录路径、凭据或任意模板指令写到新供应商。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedCatalog {
    models: Vec<String>,
    windows: std::collections::BTreeMap<String, String>,
    metadata: serde_json::Map<String, Value>,
}

fn import_catalog(config: &Value, protocol: RelayProtocol) -> ImportedCatalog {
    use crate::model_suffix::{parse_model_suffix, parse_window_token};
    use crate::upstream_model_meta::{normalize_level, normalize_levels};
    use serde_json::json;

    let mut result = ImportedCatalog::default();
    let mut seen = std::collections::HashSet::new();
    let Some(rows) = config.pointer("/modelCatalog/models").and_then(Value::as_array) else {
        return result;
    };
    for row in rows {
        let Some(raw) = row["model"].as_str() else { continue };
        let (slug, suffix) = parse_model_suffix(raw.trim());
        let slug = slug.trim();
        if slug.is_empty() || slug.contains([',', '\n', '\r']) || !seen.insert(slug.to_ascii_lowercase()) {
            continue;
        }
        result.models.push(slug.to_string());
        let window = &row["contextWindow"];
        if let Some(tokens) = window.as_u64().filter(|n| *n > 0)
            .or_else(|| window.as_str().and_then(parse_window_token)).or(suffix)
        {
            result.windows.insert(slug.to_owned(), tokens.to_string());
        }
        let mut fields = serde_json::Map::new();
        if let Some(name) = row["displayName"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            fields.insert("display_name".into(), json!(name));
        }
        if protocol == RelayProtocol::Responses
            && let Some(mode @ ("direct" | "code_mode_only")) = row["toolMode"].as_str()
        {
            fields.insert("tool_mode".into(), json!(mode));
        }
        if let Some(items) = row["reasoningLevels"].as_array() {
            let levels = normalize_levels(&items.iter().filter_map(Value::as_str).collect::<Vec<_>>());
            if let Some(highest) = levels.last() {
                let default = row["defaultReasoningLevel"].as_str().and_then(normalize_level)
                    .filter(|level| levels.iter().any(|item| item == level))
                    .unwrap_or(highest);
                fields.insert("default_reasoning_level".into(), json!(default));
                fields.insert("supported_reasoning_levels".into(), Value::Array(levels.iter()
                    .map(|level| json!({"effort":level, "description":level})).collect()));
            }
        }
        if !fields.is_empty() {
            result.metadata.insert(slug.to_ascii_lowercase(), Value::Object(fields));
        }
    }
    result
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcsProviderSource {
    pub configured_db_path: String,
    pub db_path: PathBuf,
    pub fallback_reason: Option<String>,
    pub providers: Vec<CcsProviderImport>,
}

pub fn default_ccs_db_path() -> PathBuf {
    let Some(home) = home_dir() else {
        return PathBuf::new();
    };
    home.join(format!(".{}-{}", "cc", "switch"))
        .join(format!("{}-{}.db", "cc", "switch"))
}

pub fn default_ccs_skills_dir() -> PathBuf {
    let Some(home) = home_dir() else {
        return PathBuf::new();
    };
    home.join(".cc-switch").join("skills")
}

pub fn list_codex_providers_from_default_db() -> anyhow::Result<Vec<CcsProviderImport>> {
    list_codex_providers_from_db(&default_ccs_db_path())
}

pub fn resolve_codex_provider_source(
    configured_db_path: &str,
) -> anyhow::Result<CcsProviderSource> {
    resolve_codex_provider_source_with_default(configured_db_path, default_ccs_db_path())
}

fn resolve_codex_provider_source_with_default(
    configured_db_path: &str,
    default_db_path: PathBuf,
) -> anyhow::Result<CcsProviderSource> {
    let configured_db_path = configured_db_path.trim().to_string();
    if configured_db_path.is_empty() {
        let providers = list_codex_providers_from_db(&default_db_path)?;
        return Ok(CcsProviderSource {
            configured_db_path,
            db_path: default_db_path,
            fallback_reason: None,
            providers,
        });
    }

    let custom_db_path = PathBuf::from(&configured_db_path);
    let custom_result = if custom_db_path.exists() {
        list_codex_providers_from_db(&custom_db_path)
    } else {
        Err(anyhow!("自定义数据库不存在：{}", custom_db_path.display()))
    };
    match custom_result {
        Ok(providers) => Ok(CcsProviderSource {
            configured_db_path,
            db_path: custom_db_path,
            fallback_reason: None,
            providers,
        }),
        Err(custom_error) => {
            let providers = list_codex_providers_from_db(&default_db_path).with_context(|| {
                format!(
                    "自定义数据库不可用（{custom_error}），默认数据库 {} 也无法读取",
                    default_db_path.display()
                )
            })?;
            Ok(CcsProviderSource {
                configured_db_path,
                db_path: default_db_path,
                fallback_reason: Some(format!(
                    "自定义数据库不可用（{custom_error}），已回退默认数据库。"
                )),
                providers,
            })
        }
    }
}

pub fn list_codex_providers_from_db(path: &Path) -> anyhow::Result<Vec<CcsProviderImport>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("failed to open provider database {}", path.display()))?;
    let mut stmt = conn.prepare(
        "SELECT id, name, settings_config
         FROM providers
         WHERE app_type = 'codex'
         ORDER BY COALESCE(sort_index, 999999), created_at ASC, id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        let source_id: String = row.get(0)?;
        let name: String = row.get(1)?;
        let settings_config: String = row.get(2)?;
        Ok((source_id, name, settings_config))
    })?;

    let mut providers = Vec::new();
    for row in rows {
        let (source_id, name, settings_config) = row?;
        let Ok(config) = serde_json::from_str::<Value>(&settings_config) else {
            continue;
        };
        if let Some(provider) = import_from_ccs_value(&source_id, &name, &config) {
            providers.push(provider);
        }
    }
    Ok(providers)
}

/// 这个来源里已经导入过（来源记录还在、对应的供应商也还在）的条目 id，导入对话框里标「已导入」用。
pub fn imported_source_ids(
    settings: &crate::settings::BackendSettings,
    source: &CcsProviderSource,
) -> Vec<String> {
    let Ok(database) = source.db_path.canonicalize() else {
        return Vec::new();
    };
    let database = database.to_string_lossy().to_string();
    source
        .providers
        .iter()
        .filter(|provider| {
            settings.ccs_import_sources.iter().any(|(profile_id, origin)| {
                origin.kind == "cc-switch"
                    && origin.database == database
                    && origin.source_id == provider.source_id
                    && settings.relay_profiles.iter().any(|profile| &profile.id == profile_id)
            })
        })
        .map(|provider| provider.source_id.clone())
        .collect()
}

pub fn imported_provider_identity(provider: &RelayProfile) -> String {
    ccs_import_key(
        strip_ccs_name_suffix(&provider.name),
        &provider.upstream_base_url,
    )
}

pub fn provider_identity_from_ccs(provider: &CcsProviderImport) -> String {
    ccs_import_key(&provider.name, &provider.base_url)
}

pub fn relay_profile_from_ccs(
    provider: &CcsProviderImport,
    existing_ids: &[String],
) -> RelayProfile {
    RelayProfile {
        id: unique_profile_id(
            &format!("ccs-{}", sanitize_id(&provider.source_id)),
            existing_ids,
        ),
        name: format!("{}（ccswitch）", strip_ccs_name_suffix(&provider.name)),
        model: String::new(),
        base_url: provider.base_url.clone(),
        upstream_base_url: provider.base_url.clone(),
        api_key: provider.api_key.clone(),
        api_keys: vec![crate::settings::RelayApiKey {
            id: "default".to_string(),
            name: "默认".to_string(),
            api_key: provider.api_key.clone(),
        }],
        active_api_key_id: "default".to_string(),
        protocol: provider.protocol,
        relay_mode: RelayMode::PureApi,
        official_mix_api_key: false,
        inactive_mixed_api: None,
        official_account_ref: String::new(),
        no_auth: false,
        hide_official_usage_alert: false,
        test_model: String::new(),
        config_contents: provider.config_contents.clone(),
        auth_contents: provider.auth_contents.clone(),
        use_common_config: true,
        context_window: String::new(),
        auto_compact_limit: String::new(),
        model_insert_mode: Default::default(),
        model_list: provider.catalog.models.join("\n"),
        model_windows: if provider.catalog.windows.is_empty() {
            String::new()
        } else {
            serde_json::to_string(&provider.catalog.windows).unwrap_or_default()
        },
        model_auto_compact: String::new(),
        model_metadata: if provider.catalog.metadata.is_empty() {
            String::new()
        } else {
            serde_json::to_string(&provider.catalog.metadata).unwrap_or_default()
        },
        model_vlm: String::new(),
        vlm_api_key: String::new(),
        vlm_model: String::new(),
        vlm_base_url: String::new(),
        vlm_provider_id: String::new(),
        vlm_protocol: String::new(),
        vlm_image_encoding: String::new(),
        image_compress: Default::default(),
        zstd_request_compression: false,
        compaction_model: String::new(),
        user_agent: String::new(),
        sub2api_enabled: false,
        sub2api_multiplier: String::new(),
        model_routes: Vec::new(),
        custom_headers: Vec::new(),
        standard_openai_protocol: false,
        web_search_history_compat: false,
        local_compaction_prompt_at_end: false,
        text_compaction: false,
        trust_upstream_catalog_lite: false,
        strict_responses_reasoning: false,
        strip_image_generation_tool: false,
        strip_responses_image_detail: false,
        strip_responses_output_encrypted_content: false,
        disable_tool_search: false,
        pure_api_image_generation: false,
        auto_review_model: String::new(),
        multi_agent: String::new(),
        anthropic_auth_header: String::new(),
        anthropic_max_tokens: 0,
        anthropic_prompt_cache: true,
        anthropic_impersonate_claude_code: false,
        anthropic_thinking_mode: String::new(),
        gateway_proxy: None,
        gateway_key_scope: None,
        accounts: Vec::new(),
        model_protocols: std::collections::BTreeMap::new(),
        direct_only: false,
        account_id: String::new(),
    }
}

/// 别的第三方来源（Magpie）导入成直连供应商：只有名称、地址、Key、协议，其余字段和 cc-switch 导入用同一套默认值。
pub(crate) fn third_party_relay_profile(
    id_base: &str,
    name: String,
    base_url: &str,
    api_key: &str,
    protocol: RelayProtocol,
    existing_ids: &[String],
) -> RelayProfile {
    let provider = CcsProviderImport {
        source_id: String::new(),
        name: String::new(),
        base_url: base_url.to_string(),
        api_key: api_key.to_string(),
        protocol,
        config_contents: build_config_toml(base_url, api_key, protocol),
        auth_contents: build_auth_json(api_key),
        catalog: ImportedCatalog::default(),
    };
    let mut profile = relay_profile_from_ccs(&provider, existing_ids);
    profile.id = unique_profile_id(&sanitize_id(id_base), existing_ids);
    profile.name = name;
    profile
}

fn import_from_ccs_value(source_id: &str, name: &str, config: &Value) -> Option<CcsProviderImport> {
    let base_url = extract_base_url(config)?;
    let api_key = extract_api_key(config).unwrap_or_default();
    let protocol = extract_protocol(config);
    let config_contents = extract_config_contents(config)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| build_config_toml(&base_url, &api_key, protocol));
    let auth_contents = extract_auth_contents(config)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| build_auth_json(&api_key));
    Some(CcsProviderImport {
        source_id: source_id.to_string(),
        name: name.to_string(),
        base_url,
        api_key,
        protocol,
        config_contents,
        auth_contents,
        catalog: import_catalog(config, protocol),
    })
}

fn extract_base_url(config: &Value) -> Option<String> {
    string_at(config, &["base_url", "baseURL"])
        .or_else(|| {
            config
                .get("config")
                .and_then(|value| string_at(value, &["base_url", "baseURL"]))
        })
        .or_else(|| {
            config
                .get("config")
                .and_then(Value::as_str)
                .and_then(extract_toml_base_url)
        })
        .map(trim_trailing_slash)
        .filter(|value| !value.is_empty())
}

fn extract_api_key(config: &Value) -> Option<String> {
    if let Some(key) = config
        .pointer("/env/OPENAI_API_KEY")
        .and_then(Value::as_str)
    {
        return Some(key.to_string());
    }
    if let Some(key) = config
        .pointer("/auth/OPENAI_API_KEY")
        .and_then(Value::as_str)
    {
        return Some(key.to_string());
    }
    string_at(config, &["apiKey", "api_key"]).or_else(|| {
        config
            .get("config")
            .and_then(|value| string_at(value, &["apiKey", "api_key"]))
    })
}

fn extract_protocol(config: &Value) -> RelayProtocol {
    if let Some(api_format) = string_at(config, &["api_format", "apiFormat"]) {
        if is_chat_protocol(&api_format) {
            return RelayProtocol::ChatCompletions;
        }
        // 导入源的 Codex 供应商允许把上游设为 Anthropic Messages，
        // 导入时要保住协议，否则会退化成 Responses 直连并必然 404。
        if is_anthropic_protocol(&api_format) {
            return RelayProtocol::AnthropicMessages;
        }
    }
    if let Some(wire_api) = config
        .get("config")
        .and_then(Value::as_str)
        .and_then(extract_toml_wire_api)
    {
        if is_chat_protocol(&wire_api) {
            return RelayProtocol::ChatCompletions;
        }
    }
    if extract_base_url(config)
        .map(|value| value.to_ascii_lowercase().ends_with("/chat/completions"))
        .unwrap_or(false)
    {
        return RelayProtocol::ChatCompletions;
    }
    RelayProtocol::Responses
}

fn extract_config_contents(config: &Value) -> Option<String> {
    config
        .get("config")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn extract_auth_contents(config: &Value) -> Option<String> {
    config.get("auth").and_then(|auth| {
        if auth.is_object() {
            serde_json::to_string_pretty(auth)
                .ok()
                .map(|value| format!("{value}\n"))
        } else {
            auth.as_str().map(str::to_string)
        }
    })
}

fn string_at(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::to_string)
}

fn trim_trailing_slash(value: String) -> String {
    value.trim().trim_end_matches('/').to_string()
}

fn is_chat_protocol(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "chat" | "chat_completions" | "chat-completions" | "openai_chat" | "openai-chat"
    )
}

fn is_anthropic_protocol(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "anthropic"
            | "anthropic_messages"
            | "anthropic-messages"
            | "claude"
            | "claude_messages"
    )
}

fn extract_toml_base_url(text: &str) -> Option<String> {
    extract_toml_string_value(text, "base_url")
}

fn extract_toml_wire_api(text: &str) -> Option<String> {
    extract_toml_string_value(text, "wire_api")
}

fn extract_toml_string_value(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(key) else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let quote = rest.chars().next()?;
        if quote != '"' && quote != '\'' {
            continue;
        }
        let rest = &rest[quote.len_utf8()..];
        let end = rest.find(quote)?;
        return Some(rest[..end].to_string());
    }
    None
}

fn build_config_toml(base_url: &str, api_key: &str, protocol: RelayProtocol) -> String {
    // Codex 26.901+ 不再支持 wire_api = "chat"（openai/codex discussion #7782），
    // Chat Completions 上游由本地协议代理转换，对 Codex 始终暴露 "responses"。
    let _ = protocol;
    let wire_api = "responses";
    [
        "model_provider = \"CodexPlusPlus\"".to_string(),
        String::new(),
        "[model_providers.CodexPlusPlus]".to_string(),
        "name = \"CodexPlusPlus\"".to_string(),
        format!("wire_api = \"{wire_api}\""),
        "requires_openai_auth = true".to_string(),
        format!("base_url = \"{}\"", toml_string(base_url)),
        format!("experimental_bearer_token = \"{}\"", toml_string(api_key)),
        String::new(),
    ]
    .join("\n")
}

fn build_auth_json(api_key: &str) -> String {
    format!(
        "{}\n",
        serde_json::to_string_pretty(&serde_json::json!({ "OPENAI_API_KEY": api_key }))
            .unwrap_or_else(|_| "{\"OPENAI_API_KEY\":\"\"}".to_string())
    )
}

fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xFFFF {
                    out.push_str(&format!("\\u{code:04X}"));
                } else {
                    out.push_str(&format!("\\U{code:08X}"));
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn ccs_import_key(name: &str, base_url: &str) -> String {
    format!(
        "{}\n{}",
        strip_ccs_name_suffix(name).trim().to_ascii_lowercase(),
        base_url.trim().trim_end_matches('/').to_ascii_lowercase()
    )
}

fn strip_ccs_name_suffix(name: &str) -> &str {
    name.trim()
        .strip_suffix("（ccswitch）")
        .or_else(|| name.trim().strip_suffix("(ccswitch)"))
        .unwrap_or_else(|| name.trim())
}

fn sanitize_id(value: &str) -> String {
    let mut result = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            result.push(ch.to_ascii_lowercase());
        } else if !result.ends_with('-') {
            result.push('-');
        }
    }
    let result = result.trim_matches('-').to_string();
    if result.is_empty() {
        "provider".to_string()
    } else {
        result
    }
}

fn unique_profile_id(base: &str, existing_ids: &[String]) -> String {
    if !existing_ids.iter().any(|id| id == base) {
        return base.to_string();
    }
    let mut index = 2;
    loop {
        let candidate = format!("{base}-{index}");
        if !existing_ids.iter().any(|id| id == &candidate) {
            return candidate;
        }
        index += 1;
    }
}

fn home_dir() -> Option<PathBuf> {
    crate::user_dirs::BaseDirs::new()
        .map(|dirs| dirs.home_dir().to_path_buf())
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use serde_json::json;

    fn create_ccs_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute(
            "CREATE TABLE providers (
                id TEXT NOT NULL,
                app_type TEXT NOT NULL,
                name TEXT NOT NULL,
                settings_config TEXT NOT NULL,
                created_at INTEGER,
                sort_index INTEGER,
                PRIMARY KEY (id, app_type)
            )",
            [],
        )
        .unwrap();
    }

    fn insert_provider(path: &Path, id: &str, name: &str, config: Value, sort_index: i64) {
        let conn = Connection::open(path).unwrap();
        conn.execute(
            "INSERT INTO providers (id, app_type, name, settings_config, created_at, sort_index)
             VALUES (?1, 'codex', ?2, ?3, ?4, ?5)",
            params![id, name, config.to_string(), 1000 + sort_index, sort_index],
        )
        .unwrap();
    }

    #[test]
    fn imports_direct_base_url_and_api_key_provider() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(format!("{}-{}.db", "cc", "switch"));
        create_ccs_db(&db);
        insert_provider(
            &db,
            "one",
            "One",
            json!({
                "base_url": "https://example.com/v1/",
                "apiKey": "key-1",
                "api_format": "chat_completions"
            }),
            1,
        );

        let providers = list_codex_providers_from_db(&db).unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].base_url, "https://example.com/v1");
        assert_eq!(providers[0].api_key, "key-1");
        assert_eq!(providers[0].protocol, RelayProtocol::ChatCompletions);
    }

    #[test]
    fn catalog_import_keeps_per_model_windows_tools_and_supported_reasoning_levels() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cc-switch.db");
        create_ccs_db(&db);
        let mut config = json!({
            "base_url": "https://upstream.test/v1",
            "modelCatalog": {"models": [
                {"model": "Muse", "toolMode": "code_mode_only", "contextWindow": "128k",
                 "reasoningLevels": ["high", "junk", "low", "high"], "defaultReasoningLevel": "low",
                 "baseInstructions": "do not copy"},
                {"model": "other", "toolMode": "direct", "contextWindow": 200000},
                {"model": "broken", "toolMode": "bogus", "contextWindow": -1},
                {"model": "muse"}, {"model": "bad,slug"}, {}, null
            ]}
        });
        insert_provider(&db, "one", "one", config.clone(), 1);
        config["apiFormat"] = json!("chat");
        insert_provider(&db, "two", "two", config, 2);
        let providers = list_codex_providers_from_db(&db).unwrap();
        let profile = relay_profile_from_ccs(&providers[0], &[]);
        assert_eq!(profile.model_list, "Muse\nother\nbroken");
        let windows: Value = serde_json::from_str(&profile.model_windows).unwrap();
        assert_eq!(windows, json!({"Muse": "128000", "other": "200000"}));
        let meta: Value = serde_json::from_str(&profile.model_metadata).unwrap();
        assert_eq!(meta["muse"]["tool_mode"], "code_mode_only");
        assert_eq!(meta["other"]["tool_mode"], "direct");
        assert_eq!(meta["muse"]["default_reasoning_level"], "low");
        assert_eq!(meta["muse"]["supported_reasoning_levels"][1]["effort"], "high");
        assert!(meta.get("broken").is_none());
        assert!(!profile.model_metadata.contains("do not copy"));
        assert!(!relay_profile_from_ccs(&providers[1], &[]).model_metadata.contains("tool_mode"));
    }

    #[test]
    fn imports_toml_config_provider() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(format!("{}-{}.db", "cc", "switch"));
        create_ccs_db(&db);
        insert_provider(
            &db,
            "two",
            "Two",
            json!({
                "config": "model_provider = 'custom'\n[model_providers.custom]\nwire_api = 'responses'\nbase_url = 'https://relay.example/v1'\n",
                "auth": { "OPENAI_API_KEY": "key-2" }
            }),
            1,
        );

        let providers = list_codex_providers_from_db(&db).unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].base_url, "https://relay.example/v1");
        assert_eq!(providers[0].api_key, "key-2");
        assert_eq!(providers[0].protocol, RelayProtocol::Responses);
    }

    #[test]
    fn resolved_source_prefers_a_valid_custom_database() {
        let dir = tempfile::tempdir().unwrap();
        let custom = dir.path().join("custom.db");
        let default = dir.path().join("default.db");
        create_ccs_db(&custom);
        create_ccs_db(&default);
        insert_provider(
            &custom,
            "custom",
            "Custom",
            json!({ "base_url": "https://custom.example/v1" }),
            1,
        );

        let source =
            resolve_codex_provider_source_with_default(&custom.to_string_lossy(), default.clone())
                .unwrap();

        assert_eq!(source.db_path, custom);
        assert_eq!(source.fallback_reason, None);
        assert_eq!(source.providers[0].name, "Custom");
    }

    #[test]
    fn resolved_source_falls_back_when_custom_database_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let custom = dir.path().join("missing.db");
        let default = dir.path().join("default.db");
        create_ccs_db(&default);
        insert_provider(
            &default,
            "default",
            "Default",
            json!({ "base_url": "https://default.example/v1" }),
            1,
        );

        let source =
            resolve_codex_provider_source_with_default(&custom.to_string_lossy(), default.clone())
                .unwrap();

        assert_eq!(source.configured_db_path, custom.to_string_lossy());
        assert_eq!(source.db_path, default);
        assert!(
            source
                .fallback_reason
                .as_deref()
                .unwrap()
                .contains("不存在")
        );
        assert_eq!(source.providers[0].name, "Default");
    }

    #[test]
    fn resolved_source_falls_back_when_custom_schema_is_incompatible() {
        let dir = tempfile::tempdir().unwrap();
        let custom = dir.path().join("custom.db");
        let default = dir.path().join("default.db");
        Connection::open(&custom)
            .unwrap()
            .execute("CREATE TABLE unrelated (id TEXT)", [])
            .unwrap();
        create_ccs_db(&default);

        let source =
            resolve_codex_provider_source_with_default(&custom.to_string_lossy(), default.clone())
                .unwrap();

        assert_eq!(source.db_path, default);
        assert!(source.fallback_reason.is_some());
        assert!(source.providers.is_empty());
    }
}
