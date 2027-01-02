//! #3445 回归测试：固定过一次的模型，其选择失效后仍被池内供应商服务时，不得从模型列表消失。
//!
//! 写 cordis.patch.yml（`write_dsh`）与 `GET /gw/<agent>/v1/models` 用的是同一个
//! `route::binding_exposed_models()`，这里丢就两边一起丢，DSH 里永远选不到。
//! 复现：多家供应商互相交叉声明「本家 id / 模型」与裸名（真实聚合商的常见形态），
//! 裸名固定过一次后，固定别名 `<供应商 id>/<模型>` 因被多家同时声明拼不出唯一一份，
//! 该模型就被无声剔除——尽管请求路由本来就能落到这些供应商。

use codex_plus_core::gateway::route::binding_exposed_models;
use codex_plus_core::gateway::store::{
    AgentBinding, DefaultModelSelection, GatewayProvider, GatewaySettings,
};
use codex_plus_core::settings::{RelayMode, RelayProfile};
use codex_plus_core::tools::ToolId;

fn provider(id: &str, models: &str) -> GatewayProvider {
    GatewayProvider {
        linked_codex_relay: None,
        owner: String::new(),
        enabled: true,
        source: String::new(),
        price: None,
        model_prices: Default::default(),
        model_windows: Default::default(),
        context_window: None,
        max_output_tokens: None,
        model_max_output_tokens: Default::default(),
        proxy: String::new(), proxy_profile_id: String::new(),
        key_rpm: None,
        key_concurrency: None,
        upstream_new: Vec::new(),
        upstream_gone: Vec::new(),
        models_checked_at_ms: 0,
        newapi_access: None,
        upstream_meta: Default::default(),
        auto_compact: Default::default(),
        subscription_policy: None,
        upstream_reasoning: None,
        relay: relay(id, models),
        extra: Default::default(),
        credentials: Default::default(),
    }
}

fn relay(id: &str, models: &str) -> RelayProfile {
    RelayProfile {
        id: id.to_string(),
        name: id.to_string(),
        relay_mode: RelayMode::PureApi,
        base_url: format!("https://{id}.test/v1"),
        api_key: format!("sk-{id}"),
        model_list: models.to_string(),
        ..RelayProfile::default()
    }
}

#[test]
fn stale_selection_keeps_still_served_models_listed() {
    // 两家供应商都声明裸名与两家的带前缀写法（聚合商互相转载的常见形态）。
    let list = "gpt-6.2-sol\nchatgpt-2/gpt-6.2-sol\nagent-router/gpt-6.2-sol";
    let mut gateway = GatewaySettings {
        providers: vec![
            provider("ds", "deepseek-v4-flash"),
            provider("chatgpt-2", list),
            provider("agent-router", list),
        ],
        ..GatewaySettings::default()
    };
    gateway.bindings.insert(
        "claude".to_string(),
        AgentBinding {
            enabled: true,
            model: "gpt-6.2-sol".to_string(),
            ..AgentBinding::default()
        },
    );
    let binding = gateway.binding(&ToolId::Claude).unwrap().clone();
    // 裸名是主模型且固定过一次，但所选供应商后来被编辑 / 重建
    //（provider_source 对不上 → selected_provider 报错）。
    let mut stale = binding.clone();
    stale.default_model_selection = Some(DefaultModelSelection {
        provider_id: "chatgpt-2".to_string(),
        upstream_model: "gpt-6.2-sol".to_string(),
        provider_source: "preset:gone".to_string(),
        provider_removed: false,
    });
    // 上游同时自带 `<本家 id>/模型` 时（#3268 形态），这条登记名与上游声明冲突也会判失效。
    stale.model_selections.push(DefaultModelSelection {
        provider_id: "chatgpt-2".to_string(),
        upstream_model: "gpt-6.2-sol".to_string(),
        provider_source: "preset:gone".to_string(),
        provider_removed: false,
    });
    let models = binding_exposed_models(&gateway, &stale);
    println!("MODELS={models:?}");
    for expected in [
        "gpt-6.2-sol",
        "chatgpt-2/gpt-6.2-sol",
        "agent-router/gpt-6.2-sol",
    ] {
        assert!(
            models.iter().any(|model| model == expected),
            "{expected} 不应在列表里消失: {models:?}"
        );
    }
}
