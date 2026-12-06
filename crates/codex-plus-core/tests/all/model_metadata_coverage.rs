//! 内置资产对官方在售模型的覆盖：条目缺一条，那个模型就会退回 Codex 通用四档。
//!
//! 这里只锁「档位集合 + 默认档」，能力字段允许留空（社区口径：未知字段由模板兜底）。

use codex_plus_core::model_suffix::builtin_model_metadata;

fn runtime_cache_env_lock() -> std::sync::MutexGuard<'static, ()> {
    crate::common::global_state_lock()
}

#[test]
fn vendor_assets_cover_their_current_models() {
    let _lock = runtime_cache_env_lock();

    // (slug, 来源, 档位, 默认档)。默认档 None = 资产里刻意没写，交给模板兜底。
    let cases: &[(&str, &str, &[&str], Option<&str>)] = &[
        (
            "gemini-3-flash-preview",
            "Gemini",
            &["minimal", "low", "medium", "high"],
            Some("high"),
        ),
        (
            "gemini-3.1-flash-lite",
            "Gemini",
            &["minimal", "low", "medium", "high"],
            Some("minimal"),
        ),
        (
            "gemini-3.5-flash",
            "Gemini",
            &["minimal", "low", "medium", "high"],
            Some("medium"),
        ),
        (
            "gemini-4-argon",
            "Gemini",
            &["low", "medium", "high"],
            Some("medium"),
        ),
        (
            "gemini-4-hydrogen",
            "Gemini",
            &["low", "medium", "high", "xhigh"],
            Some("high"),
        ),
        (
            "kimi-k3.1-pro",
            "Kimi",
            &["low", "high", "max"],
            Some("max"),
        ),
        (
            "qwen4-max",
            "Qwen",
            &["none", "low", "high", "xhigh"],
            Some("high"),
        ),
        (
            "doubao-seed-2.0-pro",
            "豆包",
            &["none", "minimal", "low", "medium", "high"],
            Some("medium"),
        ),
        (
            "doubao-seed-character",
            "豆包",
            &["none", "minimal", "low", "medium", "high"],
            Some("medium"),
        ),
        ("grok-4.3", "Grok", &["none", "low", "medium"], Some("low")),
        (
            "grok-4.1-fast",
            "Grok",
            &["low", "medium", "high"],
            None,
        ),
        // 带 vendor 前缀的写法也要命中（剥前缀后查表）。
        ("z-ai/glm-5.4", "GLM", &["low", "high", "max"], Some("max")),
    ];

    for (slug, source, levels, default) in cases {
        let metadata =
            builtin_model_metadata(slug).unwrap_or_else(|| panic!("{slug} 应在内置资产里"));
        assert_eq!(metadata.source, *source, "{slug} 的来源");
        let actual: Vec<&str> = metadata.entry["supported_reasoning_levels"]
            .as_array()
            .unwrap_or_else(|| panic!("{slug} 应带思考等级"))
            .iter()
            .map(|level| level["effort"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(actual, *levels, "{slug} 的档位");
        if let Some(default) = default {
            assert_eq!(
                metadata.entry["default_reasoning_level"], *default,
                "{slug} 的默认档"
            );
        }
    }
}
