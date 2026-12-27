//! 原生 Fast 的本机身份投影；只输出布尔值，不把供应商地址或凭据送入补丁。

use crate::settings::BackendSettings;
use serde::Serialize;
use std::path::Path;
use toml_edit::{DocumentMut, Item};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeSettings {
    pub enhancements_enabled: bool,
    pub codex_app_native_fast_unlock: bool,
    pub native_fast_local_api_configured: bool,
}

pub(crate) fn runtime_settings(settings: &BackendSettings, api: &LocalApiModes) -> RuntimeSettings {
    RuntimeSettings {
        enhancements_enabled: settings.enhancements_enabled,
        codex_app_native_fast_unlock: settings.codex_app_native_fast_unlock,
        native_fast_local_api_configured: api.fast,
    }
}

/// Fast 仍只认纯 API。预测还需要供应商 ID 与会话逐次核对，共用同一份生效配置快照。
#[derive(Default)]
pub(crate) struct LocalApiModes {
    pub fast: bool,
    pub predictions_provider: Option<String>,
    // 仅后端校验精简请求的连接，不投影到运行时。
    pub endpoint: String,
}

pub(crate) fn local_api_modes(home: &Path) -> LocalApiModes {
    std::fs::read_to_string(home.join("config.toml"))
        .ok()
        .and_then(|contents| parse_local_api_modes(&contents))
        .unwrap_or_default()
}

#[cfg(test)]
pub(crate) fn local_api_configured_from_home(home: &Path) -> bool {
    local_api_modes(home).fast
}

#[cfg(test)]
fn local_api_configured_from_config(contents: &str) -> bool {
    parse_local_api_modes(contents).is_some_and(|api| api.fast)
}

fn parse_local_api_modes(contents: &str) -> Option<LocalApiModes> {
    let document = contents.parse::<DocumentMut>().ok()?;
    // 关闭同步或外部编辑后，管理器中的选中档案可能与实际配置不同。
    let profile = match document.get("profile") {
        None => None,
        Some(item) => Some(
            document
                .get("profiles")?
                .as_table_like()?
                .get(item.as_str()?)?
                .as_table_like()?,
        ),
    };
    let provider_id = profile
        .and_then(|profile| profile.get("model_provider"))
        .or_else(|| document.get("model_provider"))
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    if ["openai", "amazon-bedrock", "amazonBedrock"]
        .iter()
        .any(|reserved| provider_id.eq_ignore_ascii_case(reserved))
    {
        return None;
    }
    let provider = document
        .get("model_providers")?
        .as_table_like()?
        .get(provider_id)?
        .as_table_like()?;
    let login = provider.get("requires_openai_auth")?.as_bool()?;
    if provider.get("wire_api")?.as_str()? != "responses" {
        return None;
    }
    let url = reqwest::Url::parse(provider.get("base_url")?.as_str()?.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    // 混合登录只接受本供应商显式配置的独立认证，不解析环境变量或登录凭据。
    let independent_auth = ["experimental_bearer_token", "env_key"].iter().any(|key| {
        provider
            .get(key)
            .and_then(Item::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    });
    Some(LocalApiModes {
        fast: !login,
        endpoint: url.to_string(),
        predictions_provider: (!login || independent_auth).then(|| provider_id.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CUSTOM: &str = r#"model_provider = "custom"
[model_providers.custom]
wire_api = "responses"
requires_openai_auth = false
base_url = "https://provider.example/v1"
experimental_bearer_token = "private-fixture-token"
"#;

    #[test]
    fn mixed_login_only_allows_predictions_for_the_selected_independently_authenticated_api() {
        let mixed = CUSTOM.replace("= false", "= true");
        let api = parse_local_api_modes(&mixed).unwrap();
        assert!(!api.fast);
        assert_eq!(api.predictions_provider.as_deref(), Some("custom"));
        let empty = mixed.replace("private-fixture-token", " ");
        assert!(
            parse_local_api_modes(&empty)
                .unwrap()
                .predictions_provider
                .is_none()
        );
        let env = format!(
            "profile = 'api'\n{empty}env_key = 'FIXTURE_API_KEY'\n[profiles.api]\nmodel_provider = 'custom'\n"
        );
        let api = parse_local_api_modes(&env).unwrap();
        assert!(!api.fast);
        assert_eq!(api.predictions_provider.as_deref(), Some("custom"));
        for invalid in [
            env.replace("'custom'", "'openai'"),
            env.replace("'custom'", "'amazon-bedrock'"),
            env.replace("'api'", "'unknown'"),
            env.replace("responses", "chat"),
            env.replace("https://", "file://"),
            env.replace("= true", "= 'true'"),
            env.replace("'FIXTURE_API_KEY'", "' '"),
        ] {
            assert!(
                parse_local_api_modes(&invalid)
                    .and_then(|api| api.predictions_provider)
                    .is_none()
            );
        }
        let pure = CUSTOM.replace("private-fixture-token", "");
        let api = parse_local_api_modes(&pure).unwrap();
        assert!(api.fast);
        assert_eq!(api.predictions_provider.as_deref(), Some("custom"));
    }

    #[test]
    fn custom_api_without_native_login_is_recognized_without_reading_auth() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), CUSTOM).unwrap();
        assert!(local_api_configured_from_home(dir.path()));
        assert!(!dir.path().join("auth.json").exists());
        // env_key、header 或无认证的本地 API 都不需要把凭据复制给 renderer。
        assert!(local_api_configured_from_config(&CUSTOM.replace(
            "experimental_bearer_token = \"private-fixture-token\"",
            "env_key = \"CUSTOM_API_KEY\""
        )));
    }

    #[test]
    fn missing_invalid_and_unknown_configs_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!local_api_configured_from_home(dir.path()));
        for config in [
            String::new(),
            "not = [valid".to_string(),
            CUSTOM.replace(
                "model_provider = \"custom\"",
                "model_provider = \"unknown\"",
            ),
            CUSTOM.replace("model_provider = \"custom\"", ""),
            CUSTOM.replace(
                "requires_openai_auth = false",
                "requires_openai_auth = true",
            ),
            CUSTOM.replace("requires_openai_auth = false", ""),
            CUSTOM.replace("wire_api = \"responses\"", "wire_api = \"chat\""),
            CUSTOM.replace("wire_api = \"responses\"", ""),
            CUSTOM.replace("https://provider.example/v1", ""),
            CUSTOM.replace("https://provider.example/v1", "not-a-url"),
            CUSTOM.replace("https://provider.example/v1", "file:///tmp/provider"),
            format!("profile = \"missing\"\n{CUSTOM}"),
        ] {
            assert!(!local_api_configured_from_config(&config));
        }
    }

    #[test]
    fn official_identities_cannot_be_reclassified_by_custom_provider_fields() {
        for provider in ["openai", "OpenAI", "amazon-bedrock", "amazonBedrock"] {
            assert!(!local_api_configured_from_config(
                &CUSTOM.replace("custom", provider)
            ));
        }
    }

    #[test]
    fn active_profile_selects_the_effective_provider() {
        let custom_profile = format!(
            "profile = \"api\"\n{}\n[profiles.api]\nmodel_provider = \"custom\"\n",
            CUSTOM.replace("model_provider = \"custom\"", "model_provider = \"openai\"")
        );
        assert!(local_api_configured_from_config(&custom_profile));
        let official_profile = format!(
            "profile = \"official\"\n{CUSTOM}\n[profiles.official]\nmodel_provider = \"openai\"\n"
        );
        assert!(!local_api_configured_from_config(&official_profile));
        assert!(local_api_configured_from_config(&format!(
            "profile = \"inherited\"\n{CUSTOM}\n[profiles.inherited]\nmodel = \"model\"\n"
        )));
    }

    #[test]
    fn runtime_projection_contains_only_flags() {
        let value = serde_json::to_value(RuntimeSettings {
            enhancements_enabled: true,
            codex_app_native_fast_unlock: true,
            native_fast_local_api_configured: local_api_configured_from_config(CUSTOM),
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "enhancementsEnabled": true,
                "codexAppNativeFastUnlock": true,
                "nativeFastLocalApiConfigured": true,
            })
        );
        assert!(!value.to_string().contains("private-fixture-token"));
        assert!(!value.to_string().contains("provider.example"));
    }
}
