//! 内置资产对官方在售模型的覆盖：条目缺一条，那个模型就会退回 Codex 通用四档。
//!
//! 这里锁「来源 + 档位 + 默认档 + 能力字段」。新增条目必须是**完整字段**：
//! 只写几个字段的极简条目会以 `gpt-5.5` 为底板合并，继承它的 `base_instructions`
//! （"You are Codex, a coding agent based on GPT-5..."）与 272K 窗口。

use codex_plus_core::model_suffix::builtin_model_metadata;

fn runtime_cache_env_lock() -> std::sync::MutexGuard<'static, ()> {
    crate::common::global_state_lock()
}

#[test]
fn vendor_assets_cover_their_current_models() {
    let _lock = runtime_cache_env_lock();

    // (slug, 来源, 档位, 默认档, 上下文窗口, 最大输出, 并行工具调用)
    #[allow(clippy::type_complexity)]
    let cases: &[(&str, &str, &[&str], &str, u64, Option<u64>, bool)] = &[
        (
            "gemini-3-flash-preview",
            "Gemini",
            &["minimal", "low", "medium", "high"],
            "high",
            1_000_000,
            Some(65_536),
            true,
        ),
        (
            "gemini-3.1-flash-lite",
            "Gemini",
            &["minimal", "low", "medium", "high"],
            "minimal",
            1_000_000,
            Some(65_536),
            true,
        ),
        (
            "gemini-3.5-flash",
            "Gemini",
            &["minimal", "low", "medium", "high"],
            "medium",
            1_000_000,
            Some(65_536),
            true,
        ),
        (
            "gemini-helium",
            "Gemini",
            &["minimal", "low", "medium", "high", "xhigh"],
            "high",
            1_048_576,
            Some(65_536),
            true,
        ),
        (
            "gemini-helium-cyber-permissive",
            "Gemini",
            &["minimal", "low", "medium", "high", "xhigh"],
            "high",
            1_048_576,
            Some(65_536),
            true,
        ),
        (
            "gemini-4-neon",
            "Gemini",
            &["low", "medium", "high", "xhigh"],
            "high",
            1_048_576,
            Some(65_536),
            true,
        ),
        (
            "gemini-4-neon-cyber-permissive",
            "Gemini",
            &["low", "medium", "high", "xhigh"],
            "high",
            1_048_576,
            Some(65_536),
            true,
        ),
        (
            "gemini-4-hydrogen",
            "Gemini",
            &["low", "medium", "high", "xhigh"],
            "high",
            1_048_576,
            Some(65_536),
            true,
        ),
        (
            "gemini-4-carbon",
            "Gemini",
            &["low", "medium", "high"],
            "medium",
            1_048_576,
            Some(65_536),
            true,
        ),
        (
            "gemini-4-carbon-cyber-permissive",
            "Gemini",
            &["low", "medium", "high"],
            "high",
            1_048_576,
            Some(65_536),
            true,
        ),
        (
            "gemini-4-argon",
            "Gemini",
            &["low", "medium", "high"],
            "medium",
            1_048_576,
            Some(65_536),
            true,
        ),
        (
            "gemini-4-argon-cyber-permissive",
            "Gemini",
            &["low", "medium", "high"],
            "high",
            1_048_576,
            Some(65_536),
            true,
        ),
        (
            "kimi-k3.1-pro",
            "Kimi",
            &["low", "high", "max"],
            "max",
            1_048_576,
            Some(131_072),
            true,
        ),
        (
            "qwen4-max",
            "Qwen",
            &["none", "low", "high", "xhigh"],
            "high",
            1_000_000,
            Some(131_072),
            false,
        ),
        (
            "doubao-seed-2.0-pro",
            "豆包",
            &["none", "minimal", "low", "medium", "high"],
            "medium",
            262_144,
            Some(131_072),
            true,
        ),
        (
            "doubao-seed-character",
            "豆包",
            &["none", "minimal", "low", "medium", "high"],
            "medium",
            262_144,
            Some(131_072),
            true,
        ),
        (
            "grok-4.3",
            "Grok",
            &["none", "low", "medium"],
            "low",
            1_000_000,
            None,
            true,
        ),
        // 带 vendor 前缀的写法也要命中（剥前缀后查表）。
        (
            "z-ai/glm-5.4",
            "GLM",
            &["low", "high", "max"],
            "max",
            1_048_576,
            Some(131_072),
            true,
        ),
    ];

    for (slug, source, levels, default, context, max_output, parallel) in cases {
        let metadata =
            builtin_model_metadata(slug).unwrap_or_else(|| panic!("{slug} 应在内置资产里"));
        assert_eq!(metadata.source, *source, "{slug} 的来源");
        let entry = &metadata.entry;
        let actual: Vec<&str> = entry["supported_reasoning_levels"]
            .as_array()
            .unwrap_or_else(|| panic!("{slug} 应带思考等级"))
            .iter()
            .map(|level| level["effort"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(actual, *levels, "{slug} 的档位");
        assert_eq!(entry["default_reasoning_level"], *default, "{slug} 的默认档");
        assert_eq!(entry["context_window"], *context, "{slug} 的上下文窗口");
        if let Some(max_output) = max_output {
            assert_eq!(entry["max_output_tokens"], *max_output, "{slug} 的最大输出");
        }
        // 完整字段：不能继承 gpt-5.5 的身份文案 / 并行工具开关。
        assert_eq!(entry["base_instructions"], "", "{slug} 不该继承底板提示词");
        assert_eq!(
            entry["supports_parallel_tool_calls"], *parallel,
            "{slug} 的并行工具调用"
        );
        assert_eq!(
            entry["input_modalities"],
            serde_json::json!(["text", "image"]),
            "{slug} 的输入模态"
        );
    }

    for slug in ["gemini-4-argon", "gemini-4-argon-cyber-permissive"] {
        let metadata = builtin_model_metadata(slug).unwrap();
        assert_eq!(
            metadata.entry["description"]
                .as_str()
                .unwrap_or_default()
                .contains("2026-12-15"),
            slug == "gemini-4-argon",
            "{slug} 的生命周期说明"
        );
    }
}
