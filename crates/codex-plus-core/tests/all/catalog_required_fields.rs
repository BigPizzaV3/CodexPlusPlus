//! #3342：模型目录里每条都要带 `supports_reasoning_summaries`（部分 Codex 版本必填，缺了整份目录解析失败）。
//! 模板从本机 Codex 的 models_cache.json 借来时，新版缓存里已经没有这个字段，生成的目录要补上。

use codex_plus_core::relay_config::apply_relay_profile_to_home_with_switch_rules;
use codex_plus_core::settings::{RelayMode, RelayProfile};
use serde_json::{Value, json};

struct CodexHome(Option<std::ffi::OsString>);
impl CodexHome {
    fn set(path: &std::path::Path) -> Self {
        let previous = std::env::var_os("CODEX_HOME");
        unsafe { std::env::set_var("CODEX_HOME", path) };
        Self(previous)
    }
}
impl Drop for CodexHome {
    fn drop(&mut self) {
        match self.0.take() {
            Some(value) => unsafe { std::env::set_var("CODEX_HOME", value) },
            None => unsafe { std::env::remove_var("CODEX_HOME") },
        }
    }
}

#[test]
fn generated_catalog_always_has_reasoning_summaries_flag() {
    let _state = crate::common::IsolatedTestState::new();
    let cache_home = tempfile::tempdir().unwrap();
    std::fs::write(
        cache_home.path().join("models_cache.json"),
        json!({ "models": [{
            "slug": "cache-only-model",
            "display_name": "cache-only-model",
            "base_instructions": "You are Codex.",
            "supports_parallel_tool_calls": true,
            "supported_reasoning_levels": [{ "effort": "high", "description": "high" }],
            "default_reasoning_level": "high",
            "context_window": 200_000u64
        }]})
        .to_string(),
    )
    .unwrap();
    let _codex_home = CodexHome::set(cache_home.path());

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let profile = RelayProfile {
        id: "relay-a".into(),
        relay_mode: RelayMode::PureApi,
        no_auth: true,
        config_contents: "model='cache-only-model'\nmodel_provider='custom'\n[model_providers.custom]\nbase_url='http://127.0.0.1:1/v1'\nwire_api='responses'\n".into(),
        model_list: "cache-only-model\nunknown-model".into(),
        ..RelayProfile::default()
    };
    apply_relay_profile_to_home_with_switch_rules(home, &profile, "").unwrap();
    let catalog: Value = serde_json::from_str(
        &std::fs::read_to_string(home.join("model-catalogs/relay-a.json")).unwrap(),
    )
    .unwrap();
    let models = catalog["models"].as_array().unwrap();
    assert!(!models.is_empty());
    for model in models {
        assert!(
            model["supports_reasoning_summaries"].is_boolean(),
            "{} 缺 supports_reasoning_summaries：{model}",
            model["slug"]
        );
    }
}
