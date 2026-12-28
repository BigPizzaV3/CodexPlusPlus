//! 原生输入预测（实验）只投影开关和用于核对会话的供应商 ID。

use crate::settings::BackendSettings;
use serde::Serialize;

// 精简模式走拓展的模型服务。渲染器读取摘要期间可能换了供应商，发请求与校验必须
// 使用同一份设置快照。拒绝聚合、模型路由、未受管的连接及不再匹配的配置。
fn check_compact_route(
    settings: &BackendSettings,
    expected: &serde_json::Value,
    model: &serde_json::Value,
    home: &std::path::Path,
) -> anyhow::Result<()> {
    use crate::settings::{RelayMode, RelayProtocol};
    let profile = settings.active_relay_profile();
    let live = crate::native_fast::local_api_modes(home);
    let Some(provider) = live.predictions_provider else {
        anyhow::bail!("本机未启用自定义预测供应商");
    };
    let endpoint = crate::relay_config::relay_profile_base_url(&profile);
    let matches_endpoint = reqwest::Url::parse(&endpoint).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && (live.endpoint.trim_end_matches('/') == url.as_str().trim_end_matches('/')
                || (settings.active_relay_uses_protocol_proxy()
                    && crate::protocol_proxy::is_managed_protocol_proxy_base_url(&live.endpoint)))
    });
    anyhow::ensure!(
        settings.enhancements_enabled
            && settings.codex_app_native_predictions
            && settings.codex_app_prediction_compact
            && settings.relay_profiles_enabled
            && settings.active_aggregate_relay_profile().is_none()
            && matches!(profile.relay_mode, RelayMode::MixedApi | RelayMode::PureApi)
            && profile.protocol == RelayProtocol::Responses
            && !profile.has_model_routes()
            && matches_endpoint
            && provider
                == crate::model_catalog::codex_model_provider_for_relay_profile(home, &profile)
            && expected["provider"] == provider
            && expected["source"] == crate::routes::model_catalog_source_identity(settings)
            && model.as_str().is_some_and(|name| !name.trim().is_empty())
            && expected["model"] == *model,
        "精简预测未启用或供应商与当前会话不匹配"
    );
    Ok(())
}

pub(crate) async fn open_compact_request(
    mut settings: BackendSettings,
    expected: &serde_json::Value,
    body: &serde_json::Value,
    home: &std::path::Path,
    agent: Option<&str>,
) -> anyhow::Result<crate::protocol_proxy::UpstreamProxyResponse> {
    check_compact_route(&settings, expected, &body["model"], home)?;
    // 精简预测不自动重试，不改持久化的代理重试偏好。
    settings.protocol_proxy_auto_retry = false;
    crate::protocol_proxy::open_responses_proxy_request_with_settings_and_user_agent(
        &body.to_string(),
        settings,
        agent,
        "/responses",
        None,
        Default::default(),
        None,
        None,
    )
    .await
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeSettings {
    pub enhancements_enabled: bool,
    pub codex_app_native_predictions: bool,
    pub native_predictions_local_api_configured: bool,
    pub native_predictions_provider: Option<String>,
}

pub(crate) fn runtime_settings(
    settings: &BackendSettings,
    api: &crate::native_fast::LocalApiModes,
) -> RuntimeSettings {
    RuntimeSettings {
        enhancements_enabled: settings.enhancements_enabled,
        codex_app_native_predictions: settings.codex_app_native_predictions,
        native_predictions_local_api_configured: api.predictions_provider.is_some(),
        native_predictions_provider: api.predictions_provider.clone(),
    }
}

/// 任一原生模块补丁开启时才需要模块补丁通道。
pub(crate) fn native_modules_requested(settings: &BackendSettings) -> bool {
    settings.native_model_modules_requested()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compact_prediction_requires_same_live_config_and_settings_snapshot() {
        use crate::settings::{RelayMode, RelayProtocol};
        let home = tempfile::tempdir().unwrap();
        let config = r#"model_provider = "custom"
[model_providers.custom]
wire_api = "responses"
base_url = "https://relay.example/v1"
requires_openai_auth = true
env_key = "TEST_ONLY"
"#;
        let path = home.path().join("config.toml");
        std::fs::write(&path, config).unwrap();
        let mut s = BackendSettings {
            codex_app_native_predictions: true,
            codex_app_prediction_compact: true,
            ..Default::default()
        };
        let profile = &mut s.relay_profiles[0];
        profile.config_contents = config.into();
        profile.base_url = "https://relay.example/v1".into();
        profile.upstream_base_url = profile.base_url.clone();
        profile.relay_mode = RelayMode::MixedApi;
        let model = json!("fixture");
        let route = json!({
            "source": crate::routes::model_catalog_source_identity(&s),
            "model": model, "provider": "custom",
        });
        let allowed =
            |s: &BackendSettings| check_compact_route(s, &route, &model, home.path()).is_ok();
        assert!(allowed(&s));
        let mut pure = s.clone();
        pure.relay_profiles[0].relay_mode = RelayMode::PureApi;
        std::fs::write(&path, config.replace("= true", "= false")).unwrap();
        let pure_route = json!({
            "source": crate::routes::model_catalog_source_identity(&pure),
            "model": model, "provider": "custom",
        });
        assert!(check_compact_route(&pure, &pure_route, &model, home.path()).is_ok());
        std::fs::write(&path, config).unwrap();
        assert!(check_compact_route(&s, &route, &json!("other"), home.path()).is_err());
        let mut changed = route.clone();
        changed["provider"] = json!("openai");
        assert!(check_compact_route(&s, &changed, &model, home.path()).is_err());
        changed = route.clone();
        changed["source"] = json!("another-profile");
        assert!(check_compact_route(&s, &changed, &model, home.path()).is_err());
        for mutate in [
            (|s: &mut BackendSettings| s.enhancements_enabled = false) as fn(&mut BackendSettings),
            |s| s.codex_app_native_predictions = false,
            |s| s.codex_app_prediction_compact = false,
            |s| s.relay_profiles_enabled = false,
            |s| s.relay_profiles[0].relay_mode = RelayMode::Official,
            |s| s.relay_profiles[0].relay_mode = RelayMode::Aggregate,
            |s| s.relay_profiles[0].protocol = RelayProtocol::ChatCompletions,
        ] {
            let mut next = s.clone();
            mutate(&mut next);
            assert!(!allowed(&next));
        }
        for invalid in [
            config.replace("relay.example", "changed.example"),
            config.replace("custom", "other"),
            config.replace("TEST_ONLY", ""),
            config.replace("custom", "openai"),
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert!(!allowed(&s));
        }
        let body = crate::extension_llm::request_body(
            &json!({"nativePredictionRoute": route, "model": model, "input": "fixture"}),
            None,
        )
        .unwrap();
        assert!(body.get("nativePredictionRoute").is_none());
    }

    #[tokio::test]
    async fn compact_prediction_uses_saved_options_and_sends_one_request_per_action() {
        use crate::routes::{BridgeContext, handle_bridge_request};
        use crate::settings::{RelayMode, SettingsStore};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // 桥接模型服务从默认目录读配置。只给隔离子进程设置路径，不影响其他并行用例。
        const CHILD: &str = "CODEX_PLUS_COMPACT_PREDICTION_TEST";
        let Some(dir) = std::env::var_os(CHILD) else {
            let dir = tempfile::tempdir().unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "native_predictions::tests::compact_prediction_uses_saved_options_and_sends_one_request_per_action"])
                .env(CHILD, dir.path())
                .env("CODEX_PLUS_STATE_DIR", dir.path())
                .env("CODEX_HOME", dir.path().join("home"))
                .env("RUST_MIN_STACK", "16777216")
                .status().unwrap();
            assert!(status.success());
            assert!(dir.path().join("settings.json").is_file());
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        let home = dir.join("home");
        assert_eq!(crate::codex_home::default_codex_home_dir(), home);
        assert_eq!(
            crate::paths::default_settings_path(),
            dir.join("settings.json")
        );
        std::fs::create_dir(&home).unwrap();
        let server = MockServer::start().await;
        let endpoint = format!("{}/v1", server.uri());
        let config = format!(
            r#"model = "different-default"
model_provider = "custom"
[model_providers.custom]
wire_api = "responses"
base_url = "{endpoint}"
requires_openai_auth = true
env_key = "TEST_ONLY"
"#
        );
        std::fs::write(home.join("config.toml"), &config).unwrap();
        let mut settings = BackendSettings {
            protocol_proxy_auto_retry: true,
            protocol_proxy_auto_retry_max_attempts: 2,
            protocol_proxy_auto_retry_interval_seconds: 0,
            protocol_proxy_auto_retry_status_codes: vec![503],
            ..Default::default()
        };
        let profile = &mut settings.relay_profiles[0];
        profile.config_contents = config;
        profile.base_url = endpoint.clone();
        profile.upstream_base_url = endpoint;
        profile.relay_mode = RelayMode::MixedApi;
        profile.api_key = "fixture".into();
        let store = SettingsStore::default();
        store.save(&settings).unwrap();
        let ctx = BridgeContext::with_test_settings(store.clone(), dir.join("app"));
        let flags = json!({
            "codexAppNativePredictions": true, "codexAppPredictionCompact": true,
        });
        handle_bridge_request(ctx.clone(), "/settings/set", flags.clone()).await;
        let saved = handle_bridge_request(ctx.clone(), "/settings/get", json!({})).await;
        for key in flags.as_object().unwrap().keys() {
            assert_eq!(saved[key], true, "{key}");
        }
        assert_eq!(saved["nativeFastLocalApiConfigured"], false);
        assert_eq!(saved["nativePredictionsLocalApiConfigured"], true);
        assert_eq!(saved["nativePredictionsProvider"], "custom");
        assert_eq!(saved["activeRelayCodexProvider"], "custom");
        assert_eq!(saved["activeRelayProfilePublic"]["relayMode"], "mixedApi");
        assert_eq!(saved["activeRelayProfilePublic"]["protocol"], "responses");
        let params = json!({
            "nativePredictionRoute": {
                "source": saved["modelCatalogSourceIdentity"], "model": "fixture",
                "provider": saved["nativePredictionsProvider"],
            },
            "model": "fixture", "reasoningEffort": "low", "maxOutputTokens": 512,
            "input": [{"role":"user", "content":"fixture excerpt"}],
        });
        let text = r#"{"suggestion":"next question"}"#;
        let event = json!({
            "type": "response.completed", "response": {
                "id": "resp_fixture", "model": "fixture", "status": "completed",
                "output": [{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}],
                "usage": {"input_tokens": 1400, "input_tokens_details": {"cached_tokens": 1024}},
            }
        });
        let route = "/extensions/llm/complete";
        for status in [200, 503] {
            let reply = if status == 200 {
                ResponseTemplate::new(status)
                    .set_body_raw(format!("data: {event}\n\n"), "text/event-stream")
            } else {
                ResponseTemplate::new(status).set_body_json(json!({"error":{"message":"busy"}}))
            };
            Mock::given(method("POST"))
                .and(path("/v1/responses"))
                .respond_with(reply)
                .expect(1)
                .mount(&server)
                .await;
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(8),
                handle_bridge_request(ctx.clone(), route, params.clone()),
            )
            .await
            .unwrap();
            if status == 200 {
                assert_eq!(result["status"], "ok", "{result}");
                assert_eq!(result["result"]["model"], "fixture");
                assert_eq!(result["result"]["text"], text);
                assert_eq!(
                    result["result"]["usage"]["input_tokens_details"]["cached_tokens"],
                    1024
                );
            } else {
                assert_ne!(result["status"], "ok");
                assert!(result.to_string().contains("503"));
            }
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            let body: serde_json::Value = requests[0].body_json().unwrap();
            assert_eq!(body["model"], "fixture");
            assert_eq!(body["input"][0]["content"][0]["text"], "fixture excerpt");
            assert_eq!(body["max_output_tokens"], 512);
            assert_eq!(body["reasoning"]["effort"], "low");
            assert_eq!(body["store"], false);
            assert!(body.get("nativePredictionRoute").is_none());
            server.reset().await;
        }
        assert!(store.load().unwrap().protocol_proxy_auto_retry);
        store
            .update(json!({"codexAppPredictionCompact": false}))
            .unwrap();
        let result = handle_bridge_request(ctx, route, params).await;
        assert_ne!(result["status"], "ok");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn projection_contains_only_feature_flags_and_provider_id() {
        let mut settings = BackendSettings::default();
        assert!(!settings.codex_app_native_predictions);
        assert!(!settings.codex_app_prediction_manual);
        assert!(!settings.codex_app_prediction_cache);
        assert!(!settings.codex_app_prediction_compact);
        assert!(!native_modules_requested(&settings));
        settings.codex_app_native_predictions = true;
        assert!(native_modules_requested(&settings));
        settings.enhancements_enabled = false;
        assert!(!native_modules_requested(&settings));
        settings.enhancements_enabled = true;
        let api = crate::native_fast::LocalApiModes {
            fast: false,
            predictions_provider: Some("custom".into()),
            endpoint: "https://private.example/v1".into(),
        };
        assert_eq!(
            serde_json::to_value(runtime_settings(&settings, &api)).unwrap(),
            json!({
                "enhancementsEnabled": true,
                "codexAppNativePredictions": true,
                "nativePredictionsLocalApiConfigured": true,
                "nativePredictionsProvider": "custom",
            })
        );
        settings.codex_app_native_predictions = false;
        settings.codex_app_native_fast_unlock = true;
        assert!(native_modules_requested(&settings));
    }
}
