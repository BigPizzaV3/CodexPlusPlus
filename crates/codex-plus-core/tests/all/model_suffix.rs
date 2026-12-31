use std::collections::HashMap;
use std::ffi::OsString;

use codex_plus_core::model_suffix::{
    build_model_catalog_json, build_model_catalog_json_with_template, builtin_model_metadata,
    builtin_model_metadata_index, collect_catalog_entries, find_catalog_entry_for_test,
    model_ui_metadata, model_ui_metadata_with_override, native_cache_context_window,
    parse_model_suffix,
};

/// CODEX_HOME 环境变量是进程级全局，运行时缓存测试必须串行执行。
fn runtime_cache_env_lock() -> std::sync::MutexGuard<'static, ()> {
    crate::common::global_state_lock()
}

#[test]
fn priority_only_unknown_metadata_never_fabricates_native_descriptor_defaults() {
    let mode = serde_json::json!({"codex_plus_fast_support":"supported"});
    let ui = model_ui_metadata_with_override("custom-2443-priority-only", Some(&mode)).unwrap();
    for field in ["displayName", "description", "defaultReasoningEffort"] {
        assert!(ui.get(field).is_none(), "Fast-only metadata cannot invent {field}");
    }
    assert_eq!(ui["prioritySupportOverride"], true);
    let explicit = serde_json::json!({
        "codex_plus_fast_support":"supported", "display_name":"Provider Grok",
        "description":"Provider description", "default_reasoning_level":"high"
    });
    let ui = model_ui_metadata_with_override("custom-2443-priority-only", Some(&explicit)).unwrap();
    assert_eq!(ui["displayName"], "Provider Grok");
    assert_eq!(ui["description"], "Provider description");
    assert_eq!(ui["defaultReasoningEffort"], "high");
    let known = model_ui_metadata("gpt-5.6-sol").unwrap();
    for field in ["displayName", "description", "defaultReasoningEffort"] { assert!(known[field].is_string()); }
}

#[test]
fn unknown_hy4_does_not_fabricate_gpt_metadata() {
    assert!(builtin_model_metadata("hy4-flash-free").is_none());
    assert!(model_ui_metadata("hy4-flash-free").is_none());

    let entries = collect_catalog_entries(
        "hy4-flash-free",
        &HashMap::new(),
        &HashMap::new(),
        "hy4-flash-free",
    );
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    assert_eq!(catalog["models"][0]["display_name"], "hy4-flash-free");
    assert_eq!(catalog["models"][0]["description"], "hy4-flash-free");
}

#[test]
fn custom_priority_declarations_preserve_other_tiers_and_explicitly_override_known_models() {
    let original = serde_json::json!({
        "description":"provider description", "service_tiers":[{"id":"flex", "name":"Flex", "description":"Existing tier"}],
        "additional_speed_tiers":["slow"]
    });
    for (mode, expected) in [("supported", Some(true)), ("unsupported", Some(false)), ("inherit", Some(false))] {
        let mut metadata = original.clone();
        metadata["codex_plus_fast_support"] = serde_json::json!(mode);
        let ui = model_ui_metadata_with_override("gpt-5.4", Some(&metadata)).unwrap();
        assert_eq!(ui["prioritySupportOverride"].as_bool(), expected);
        assert_eq!(ui["description"], "provider description");
        assert_eq!(ui["serviceTiers"][0], original["service_tiers"][0]);
        assert_eq!(ui["additionalSpeedTiers"][0], "slow");
        assert_eq!(ui["serviceTiers"].as_array().unwrap().iter().any(|tier| tier["id"] == "priority"), mode == "supported");
        assert!(ui.get("codex_plus_fast_support").is_none());
    }
    assert!(model_ui_metadata_with_override("gpt-5.4", None).unwrap().get("prioritySupportOverride").is_none());
    assert!(model_ui_metadata_with_override("grok-fast-without-a-declaration", None).is_none());

    // 原生 ModelServiceTier 的 id/name/description 都是无 default 的必填 String。
    #[derive(serde::Deserialize)]
    struct NativeModelServiceTier { id: String, name: String, description: String }
    let declared = serde_json::json!({"codex_plus_fast_support":"supported"});
    let ui = model_ui_metadata_with_override("grok-custom", Some(&declared)).unwrap();
    let tiers: Vec<NativeModelServiceTier> = serde_json::from_value(ui["serviceTiers"].clone()).unwrap();
    assert_eq!(tiers[0].id, "priority");
    assert_eq!(tiers[0].name, "Fast");
    assert!(!tiers[0].description.is_empty());
}

/// #3042：图片输入能力经 UI 元数据白名单转发给注入层，两种写法都认、输出两种都带；
/// 用户声明优先于内置；没声明的模型不凭空补字段。
#[test]
fn model_ui_metadata_forwards_declared_image_input_capability() {
    use serde_json::json;
    let builtin = model_ui_metadata("deepseek-v4-pro").unwrap();
    assert_eq!(builtin["inputModalities"], json!(["text"]));
    assert_eq!(builtin["input_modalities"], json!(["text"]));
    assert_eq!(builtin["supportsImageDetailOriginal"], false);
    assert_eq!(builtin["supports_image_detail_original"], false);

    // 用户 camelCase 声明压过内置的 snake_case。
    let camel = json!({"inputModalities": ["text", "image"], "supportsImageDetailOriginal": true});
    let ui = model_ui_metadata_with_override("deepseek-v4-pro", Some(&camel)).unwrap();
    assert_eq!(ui["inputModalities"], json!(["text", "image"]));
    assert_eq!(ui["input_modalities"], json!(["text", "image"]));
    assert_eq!(ui["supportsImageDetailOriginal"], true);
    assert_eq!(ui["supports_image_detail_original"], true);

    let snake = json!({"input_modalities": ["text", "image", ""], "supports_image_detail_original": false});
    let ui = model_ui_metadata_with_override("vendor-3042-vision", Some(&snake)).unwrap();
    assert_eq!(ui["inputModalities"], json!(["text", "image"]));
    assert_eq!(ui["supportsImageDetailOriginal"], false);

    let undeclared = json!({"display_name": "Vendor Text"});
    let ui = model_ui_metadata_with_override("vendor-3042-text", Some(&undeclared)).unwrap();
    for field in [
        "inputModalities",
        "input_modalities",
        "supportsImageDetailOriginal",
        "supports_image_detail_original",
    ] {
        assert!(ui.get(field).is_none(), "未声明不能补 {field}：{ui}");
    }
}

/// 保存并恢复 CODEX_HOME 的守卫，参照 codex_home.rs 内部测试的模式。
struct CodexHomeEnvGuard {
    previous: Option<OsString>,
}

impl CodexHomeEnvGuard {
    fn set(path: &std::path::Path) -> Self {
        let previous = std::env::var_os("CODEX_HOME");
        unsafe {
            std::env::set_var("CODEX_HOME", path);
        }
        Self { previous }
    }
}

impl Drop for CodexHomeEnvGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var("CODEX_HOME", value),
                None => std::env::remove_var("CODEX_HOME"),
            }
        }
    }
}

#[test]
fn catalog_lookup_prefers_exact_case_before_case_insensitive_fallback() {
    let models = vec![
        serde_json::json!({ "slug": "foo", "display_name": "lower" }),
        serde_json::json!({ "slug": "Foo", "display_name": "exact" }),
    ];
    assert_eq!(
        find_catalog_entry_for_test(&models, "Foo").unwrap()["display_name"],
        "exact"
    );
    assert_eq!(
        find_catalog_entry_for_test(&models, "FOO").unwrap()["display_name"],
        "lower"
    );
}

#[test]
fn catalog_lookup_strips_known_vendor_prefix_as_fallback() {
    let models = vec![
        serde_json::json!({ "slug": "glm-5.3", "display_name": "GLM 5.3" }),
        serde_json::json!({ "slug": "MiniMax-M3", "display_name": "MiniMax M3" }),
    ];
    // 精确匹配仍优先。
    assert_eq!(
        find_catalog_entry_for_test(&models, "glm-5.3").unwrap()["display_name"],
        "GLM 5.3"
    );
    // 已知 vendor 前缀未命中后剥前缀重试（含大小写不敏感）。
    assert_eq!(
        find_catalog_entry_for_test(&models, "z-ai/glm-5.3").unwrap()["display_name"],
        "GLM 5.3"
    );
    assert_eq!(
        find_catalog_entry_for_test(&models, "minimax/minimax-m3").unwrap()["display_name"],
        "MiniMax M3"
    );
    // 未知 vendor 前缀不剥离，避免误命中。
    assert_eq!(
        find_catalog_entry_for_test(&models, "unknown-vendor/glm-5.3"),
        None
    );
    // 已知 vendor 前缀但裸名不存在，返回 None。
    assert_eq!(
        find_catalog_entry_for_test(&models, "z-ai/nonexistent"),
        None
    );
    // 完整 slug 与裸名同时存在时优先匹配完整 slug，不被剥前缀重试带偏。
    let both = vec![
        serde_json::json!({ "slug": "kimi-k3", "display_name": "prefixed" }),
        serde_json::json!({ "slug": "k3", "display_name": "bare" }),
    ];
    assert_eq!(
        find_catalog_entry_for_test(&both, "moonshotai/kimi-k3").unwrap()["display_name"],
        "prefixed"
    );
    assert_eq!(
        find_catalog_entry_for_test(&both, "moonshotai/k3").unwrap()["display_name"],
        "bare"
    );
}

#[test]
fn catalog_lookup_strips_snapshot_suffix_after_exact_misses() {
    let models = vec![
        serde_json::json!({ "slug": "gemini-3.1-pro", "display_name": "release" }),
        serde_json::json!({ "slug": "deepseek-v4-flash", "display_name": "flash" }),
        serde_json::json!({ "slug": "kimi-k2.8-preview", "display_name": "exact preview" }),
    ];
    // `-preview` 兜底到正式条目。
    assert_eq!(
        find_catalog_entry_for_test(&models, "gemini-3.1-pro-preview").unwrap()["display_name"],
        "release"
    );
    // 日期快照：YYYYMMDD 与 MMDD。
    assert_eq!(
        find_catalog_entry_for_test(&models, "deepseek-v4-flash-20260423").unwrap()["display_name"],
        "flash"
    );
    assert_eq!(
        find_catalog_entry_for_test(&models, "deepseek-v4-flash-0423").unwrap()["display_name"],
        "flash"
    );
    // 带 vendor 前缀时先剥前缀再剥后缀。
    assert_eq!(
        find_catalog_entry_for_test(&models, "google/gemini-3.1-pro-preview").unwrap()["display_name"],
        "release"
    );
    assert_eq!(
        find_catalog_entry_for_test(&models, "deepseek/deepseek-v4-flash-0423").unwrap()["display_name"],
        "flash"
    );
    // 后缀叠两层（快照 + 日期）也能落到正式条目。
    assert_eq!(
        find_catalog_entry_for_test(&models, "google/gemini-3.1-pro-preview-20260401").unwrap()
            ["display_name"],
        "release"
    );
    // 资产里精确登记过快照时精确匹配优先，不被剥成正式条目。
    assert_eq!(
        find_catalog_entry_for_test(&models, "kimi-k2.8-preview").unwrap()["display_name"],
        "exact preview"
    );
    // 只认确定的三种形态：6 位日期、任意单词都不截。
    assert_eq!(
        find_catalog_entry_for_test(&models, "gemini-3.1-pro-260401"),
        None
    );
    assert_eq!(
        find_catalog_entry_for_test(&models, "gemini-3.1-pro-ghost"),
        None
    );
    // 4 位 / 8 位数字必须落在真实日期范围里：按年份区分版本、窗口或变体编号都不截。
    for invalid in [
        "gemini-3.1-pro-2025",
        "gemini-3.1-pro-2026",
        "gemini-3.1-pro-4096",
        "gemini-3.1-pro-8192",
        "gemini-3.1-pro-1301",
        "gemini-3.1-pro-0000",
        "gemini-3.1-pro-20261301",
        // 含多字节 UTF-8 且字节长度恰好为 4 或 8 的尾段不能触发 split_at panic。
        "gemini-3.1-pro-a测",
        "gemini-3.1-pro-测试12",
    ] {
        assert_eq!(
            find_catalog_entry_for_test(&models, invalid),
            None,
            "{invalid} 不该被当成快照剥掉"
        );
    }
    // Anthropic 原生 ID 的破折号写法兜底到点号条目。
    let anthropic = vec![serde_json::json!({ "slug": "claude-opus-5.5", "display_name": "opus" })];
    assert_eq!(
        find_catalog_entry_for_test(&anthropic, "claude-opus-5-5").unwrap()["display_name"],
        "opus"
    );
    // 非 claude 的 slug 不做破折号→点号改写，避免误命中。
    let others = vec![serde_json::json!({ "slug": "vendor-5.5", "display_name": "other" })];
    assert_eq!(find_catalog_entry_for_test(&others, "vendor-5-5"), None);
}

#[test]
fn snapshot_fallback_never_preempts_an_exact_entry_in_a_later_layer() {
    // 靠前的 compat 资产里只有 `gemini-3.1-pro`，靠后的运行时官方缓存里有精确的
    // `gemini-3.1-pro-preview`。兜底必须在所有层的精确查找都落空之后才允许，
    // 否则资产的模糊命中会截胡官方缓存里的精确条目。
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("models_cache.json"),
        serde_json::json!({
            "models": [{
                "slug": "gemini-3.1-pro-preview",
                "display_name": "Concrete preview",
                "context_window": 1_000_000u64
            }]
        })
        .to_string(),
    )
    .unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());

    let exact = builtin_model_metadata("gemini-3.1-pro-preview").expect("应命中");
    assert_eq!(exact.source, "官方内置", "精确的官方条目优先于资产的快照兜底");
    assert_eq!(exact.entry["slug"], "gemini-3.1-pro-preview");
    assert_eq!(exact.entry["display_name"], "Concrete preview");

    // 没有任何层的精确条目时，快照兜底照旧生效。
    let fallback = builtin_model_metadata("gemini-3.1-pro-preview-20260401").expect("应兜底");
    assert_eq!(fallback.source, "Gemini");
    assert_eq!(fallback.entry["slug"], "gemini-3.1-pro");
}

#[test]
fn native_cache_window_stays_exact_only() {
    // 官方账号的窗口只认缓存里的同名条目：快照兜底会把「另一个模型」的窗口套上来。
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("models_cache.json"),
        serde_json::json!({
            "models": [{ "slug": "gemini-3.1-pro", "context_window": 777u64 }]
        })
        .to_string(),
    )
    .unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());

    assert_eq!(native_cache_context_window("gemini-3.1-pro"), Some(777));
    assert_eq!(native_cache_context_window("gemini-3.1-pro-preview"), None);
}

#[test]
fn parse_suffix_extracts_k_and_m_units() {
    assert_eq!(
        parse_model_suffix("deepseek-v4-pro[1M]"),
        ("deepseek-v4-pro".to_string(), Some(1_000_000))
    );
    assert_eq!(
        parse_model_suffix("claude-sonnet-4[200K]"),
        ("claude-sonnet-4".to_string(), Some(200_000))
    );
    assert_eq!(
        parse_model_suffix("gpt-5.5[512k]"),
        ("gpt-5.5".to_string(), Some(512_000))
    );
    assert_eq!(
        parse_model_suffix("gpt-5.5[1000000]"),
        ("gpt-5.5".to_string(), Some(1_000_000))
    );
}

#[test]
fn parse_suffix_returns_none_without_bracket() {
    assert_eq!(parse_model_suffix("gpt-5.5"), ("gpt-5.5".to_string(), None));
    assert_eq!(
        parse_model_suffix("  qwen3-coder  "),
        ("qwen3-coder".to_string(), None)
    );
}

#[test]
fn parse_suffix_keeps_original_slug_when_bracket_invalid() {
    // 括号内非合法窗口 token 时，整串（含括号）作为 slug，window=None
    let (slug, window) = parse_model_suffix("foo[bar]");
    assert_eq!(slug, "foo[bar]");
    assert_eq!(window, None);

    // 括号未闭合：不剥离
    let (slug2, window2) = parse_model_suffix("foo[1M");
    assert_eq!(slug2, "foo[1M");
    assert_eq!(window2, None);
}

#[test]
fn parse_suffix_rejects_zero_and_negative() {
    assert_eq!(parse_model_suffix("foo[0K]"), ("foo[0K]".to_string(), None));
}

#[test]
fn collect_entries_includes_current_model_and_strips_suffix() {
    let mut windows = HashMap::new();
    windows.insert("deepseek-v4-pro".to_string(), "1M".to_string());
    let entries = collect_catalog_entries(
        "deepseek-v4-pro\nqwen3-coder",
        &windows,
        &HashMap::new(),
        "deepseek-v4-pro",
    );
    // 当前 model 与列表去重后共 2 条
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].slug, "deepseek-v4-pro");
    assert_eq!(entries[0].suffix_window, Some(1_000_000));
    assert_eq!(entries[1].slug, "qwen3-coder");
    assert_eq!(entries[1].suffix_window, None);
}

#[test]
fn collect_entries_deduplicates() {
    let entries = collect_catalog_entries(
        "qwen3-coder\nqwen3-coder",
        &HashMap::new(),
        &HashMap::new(),
        "qwen3-coder",
    );
    assert_eq!(entries.len(), 1);
}

#[test]
fn build_catalog_json_writes_context_window_and_strips_suffix() {
    let mut windows = HashMap::new();
    windows.insert("deepseek-v4-pro".to_string(), "1M".to_string());
    windows.insert("claude-sonnet-4".to_string(), "200K".to_string());
    let entries = collect_catalog_entries(
        "deepseek-v4-pro\nclaude-sonnet-4",
        &windows,
        &HashMap::new(),
        "",
    );
    let catalog = build_model_catalog_json(&entries, None);
    assert!(catalog.contains(r#""slug": "deepseek-v4-pro""#));
    assert!(catalog.contains(r#""context_window": 1000000"#));
    assert!(catalog.contains(r#""max_context_window": null"#));
    assert!(catalog.contains(r#""slug": "claude-sonnet-4""#));
    assert!(catalog.contains(r#""context_window": 200000"#));
    // 后缀不得进入 catalog
    assert!(!catalog.contains("[1M]"));
    assert!(!catalog.contains("[200K]"));
    // auto_compact 留 null（codex 按比例算）
    assert!(catalog.contains(r#""auto_compact_token_limit": null"#));
}

#[test]
fn build_catalog_json_uses_fallback_for_no_suffix_entries() {
    let entries = collect_catalog_entries("qwen3-coder", &HashMap::new(), &HashMap::new(), "");
    let catalog = build_model_catalog_json(&entries, Some(272_000));
    assert!(catalog.contains(r#""slug": "qwen3-coder""#));
    assert!(catalog.contains(r#""context_window": 272000"#));
}

#[test]
fn build_catalog_json_fills_base_instructions_for_bundled_template_entries() {
    // #2492：Codex Beta 26.727 起每个 model entry 都必须带 base_instructions，
    // bundled 模板首条（gpt-5.5）没有该字段，clone 出来的条目必须补齐；
    // 取值镜像条目自身的 instructions_template（Codex legacy 序列化规则）。
    let entries = collect_catalog_entries(
        "codex-plus-unknown-model-for-base-instructions",
        &HashMap::new(),
        &HashMap::new(),
        "",
    );
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    let model = &catalog["models"][0];
    let base = model["base_instructions"]
        .as_str()
        .expect("base_instructions 必须存在且为字符串");
    let template = model["model_messages"]["instructions_template"]
        .as_str()
        .expect("bundled 模板条目应带 instructions_template");
    assert_eq!(base, template);
    assert!(!base.is_empty());
}

#[test]
fn build_catalog_json_uses_runtime_compatible_gpt56_metadata() {
    let entries = collect_catalog_entries(
        "gpt-5.6-sol\ngpt-5.6-terra\ngpt-5.6-luna",
        &HashMap::new(),
        &HashMap::new(),
        "gpt-5.6-sol",
    );
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    let models = catalog["models"].as_array().unwrap();

    for (slug, default_reasoning, expected_efforts) in [
        (
            "gpt-5.6-sol",
            "low",
            vec!["low", "medium", "high", "xhigh", "max", "ultra"],
        ),
        (
            "gpt-5.6-terra",
            "medium",
            vec!["low", "medium", "high", "xhigh", "max", "ultra"],
        ),
        (
            "gpt-5.6-luna",
            "medium",
            vec!["low", "medium", "high", "xhigh", "max"],
        ),
    ] {
        let model = models.iter().find(|model| model["slug"] == slug).unwrap();
        let efforts = model["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["effort"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(model["context_window"], 272_000);
        // 默认窗口不变，但不把可覆盖窗口固定在启动时目录的上限。
        assert!(model["max_context_window"].is_null());
        assert_eq!(model["default_reasoning_level"], default_reasoning);
        assert_eq!(efforts, expected_efforts);
        assert!(!efforts.contains(&"minimal"));
        assert_eq!(model["additional_speed_tiers"], serde_json::json!(["fast"]));
        assert_eq!(model["service_tiers"][0]["id"], "priority");
        assert_eq!(model["supports_search_tool"], true);
        assert_eq!(model["use_responses_lite"], true);
    }
}

#[test]
fn build_catalog_json_preserves_template_responses_lite_behavior() {
    let entries = collect_catalog_entries(
        "official-model",
        &HashMap::new(),
        &HashMap::new(),
        "official-model",
    );
    let template = serde_json::json!({
        "slug": "official-template",
        "supports_search_tool": true,
        "use_responses_lite": true
    });
    let catalog: serde_json::Value = serde_json::from_str(&build_model_catalog_json_with_template(
        &entries,
        None,
        Some(&template),
    ))
    .unwrap();

    assert_eq!(catalog["models"][0]["use_responses_lite"], true);
    assert_eq!(catalog["models"][0]["supports_search_tool"], true);
}

#[test]
fn astra_metadata_exposes_max_ultra_in_catalog_and_ui() {
    use codex_plus_core::model_suffix::requires_bundled_metadata_catalog;

    assert!(requires_bundled_metadata_catalog("gpt-6-astra"));
    assert!(!requires_bundled_metadata_catalog("gpt-6-astra-custom"));
    assert!(model_ui_metadata("gpt-6-astra-custom").is_none());
    let entries = collect_catalog_entries("gpt-6-astra", &HashMap::new(), &HashMap::new(), "");
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    let model = &catalog["models"][0];
    let metadata = model_ui_metadata("gpt-6-astra").unwrap();
    let expected = vec!["low", "medium", "high", "xhigh", "max", "ultra"];
    for (levels, key) in [
        (&model["supported_reasoning_levels"], "effort"),
        (&metadata["supportedReasoningEfforts"], "reasoningEffort"),
    ] {
        let efforts: Vec<_> = levels
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level[key].as_str().unwrap())
            .collect();
        assert_eq!(efforts, expected);
    }
    assert_eq!(model["display_name"], "GPT-6-Astra");
    assert_eq!(metadata["displayName"], model["display_name"]);
    assert_eq!(model["default_reasoning_level"], "medium");
    assert_eq!(metadata["defaultReasoningEffort"], "medium");
    assert_eq!(model["context_window"], 272_000);
    assert!(model["max_context_window"].is_null());
    assert_eq!(model["supports_search_tool"], true);
    assert_eq!(model["supports_image_detail_original"], true);
    assert_eq!(model["use_responses_lite"], false);
    assert_eq!(model["additional_speed_tiers"], serde_json::json!(["fast"]));
    assert_eq!(
        metadata["additionalSpeedTiers"],
        model["additional_speed_tiers"]
    );
    assert_eq!(model["service_tiers"][0]["id"], "priority");
    assert_eq!(model["service_tiers"][0]["name"], "Fast");
    assert_eq!(metadata["serviceTiers"], model["service_tiers"]);

    let overridden: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, Some(200_000))).unwrap();
    assert_eq!(overridden["models"][0]["context_window"], 200_000);
    // 默认值随配置改变，运行时覆盖不受旧目录上限截断。
    assert!(overridden["models"][0]["max_context_window"].is_null());
}

#[test]
fn model_ui_metadata_exposes_fast_service_tier_capability() {
    let metadata = model_ui_metadata("gpt-5.6-sol").expect("Sol metadata should exist");

    assert_eq!(
        metadata["additionalSpeedTiers"],
        serde_json::json!(["fast"])
    );
    assert_eq!(metadata["serviceTiers"][0]["id"], "priority");
}

#[test]
fn gpt61_sol_metadata_exposes_max_ultra_fast_and_272k_default() {
    use codex_plus_core::model_suffix::requires_bundled_metadata_catalog;

    assert!(requires_bundled_metadata_catalog("gpt-6.1-sol"));
    assert!(requires_bundled_metadata_catalog("GPT-6.1-SOL"));
    assert!(!requires_bundled_metadata_catalog("gpt-6.1-sol-custom"));
    assert!(model_ui_metadata("gpt-6.1-sol-custom").is_none());
    let entries = collect_catalog_entries("gpt-6.1-sol", &HashMap::new(), &HashMap::new(), "");
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    let model = &catalog["models"][0];
    let ui = model_ui_metadata("gpt-6.1-sol").unwrap();
    for (levels, key) in [
        (&model["supported_reasoning_levels"], "effort"),
        (&ui["supportedReasoningEfforts"], "reasoningEffort"),
    ] {
        let efforts = levels
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level[key].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(efforts, ["low", "medium", "high", "xhigh", "max", "ultra"]);
    }
    assert_eq!(model["slug"], "gpt-6.1-sol");
    assert_eq!(model["display_name"], "GPT-6.1-Sol");
    assert_eq!(ui["displayName"], model["display_name"]);
    assert_eq!(ui["description"], model["description"]);
    assert_eq!(model["default_reasoning_level"], "medium");
    assert_eq!(ui["defaultReasoningEffort"], "medium");
    assert_eq!(model["context_window"], 272_000);
    assert!(model["max_context_window"].is_null());
    assert_eq!(model["effective_context_window_percent"], 100);
    assert!(model["auto_compact_token_limit"].is_null());
    assert_eq!(model["additional_speed_tiers"], serde_json::json!(["fast"]));
    assert_eq!(ui["additionalSpeedTiers"], model["additional_speed_tiers"]);
    assert_eq!(model["service_tiers"][0]["id"], "priority");
    assert_eq!(model["service_tiers"][0]["name"], "Fast");
    assert_eq!(ui["serviceTiers"], model["service_tiers"]);
    assert_eq!(model["input_modalities"], serde_json::json!(["text", "image"]));
    assert_eq!(model["supports_search_tool"], true);
    assert_eq!(model["use_responses_lite"], false);

    let mut windows = HashMap::new();
    windows.insert("gpt-6.1-sol".to_string(), "200K".to_string());
    for (entries, fallback, expected_window) in [
        (&entries, Some(300_000), 300_000),
        (
            &collect_catalog_entries("gpt-6.1-sol", &windows, &HashMap::new(), ""),
            Some(300_000),
            200_000,
        ),
    ] {
        let overridden: serde_json::Value =
            serde_json::from_str(&build_model_catalog_json(entries, fallback)).unwrap();
        assert_eq!(overridden["models"][0]["context_window"], expected_window);
        assert!(overridden["models"][0]["max_context_window"].is_null());
    }
}

#[test]
fn collect_entries_adopts_suffix_for_current_model_from_list() {
    // 当前 model 本身无后缀，但 model_list 中靠后位置有同名带后缀条目。
    let mut windows = HashMap::new();
    windows.insert("deepseek-v4-pro".to_string(), "1M".to_string());
    let entries = collect_catalog_entries(
        "qwen3-coder\ndeepseek-v4-pro",
        &windows,
        &HashMap::new(),
        "deepseek-v4-pro",
    );
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].slug, "deepseek-v4-pro");
    assert_eq!(entries[0].suffix_window, Some(1_000_000));
}

#[test]
fn collect_entries_prefers_later_suffix_for_duplicate_slug() {
    // 同一 slug 先出现无后缀条目，后出现带后缀条目，应采纳后者窗口。
    let mut windows = HashMap::new();
    windows.insert("deepseek/deepseek-v4-flash".to_string(), "1M".to_string());
    let entries = collect_catalog_entries(
        "deepseek/deepseek-v4-flash\ndeepseek/deepseek-v4-flash",
        &windows,
        &HashMap::new(),
        "",
    );
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].slug, "deepseek/deepseek-v4-flash");
    assert_eq!(entries[0].suffix_window, Some(1_000_000));
}

#[test]
fn collect_entries_prefers_later_suffix_when_reversed() {
    // 同一 slug 先出现 [1M]，后出现 [200K]，后者应覆盖前者。
    let mut windows = HashMap::new();
    windows.insert("deepseek/deepseek-v4-flash".to_string(), "200K".to_string());
    let entries = collect_catalog_entries(
        "deepseek/deepseek-v4-flash\ndeepseek/deepseek-v4-flash",
        &windows,
        &HashMap::new(),
        "",
    );
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].slug, "deepseek/deepseek-v4-flash");
    assert_eq!(entries[0].suffix_window, Some(200_000));
}

#[test]
fn migrate_model_list_with_suffixes_splits_slug_and_window() {
    let input = "deepseek-v4-flash[1M]\ndeepseek-v4-pro\nnvidia/...:free[200K]";
    let (clean_list, windows) =
        codex_plus_core::model_suffix::migrate_model_list_with_suffixes(input);
    assert_eq!(
        clean_list,
        "deepseek-v4-flash\ndeepseek-v4-pro\nnvidia/...:free"
    );
    assert_eq!(
        windows.get("deepseek-v4-flash"),
        Some(&"1000000".to_string())
    );
    assert_eq!(windows.get("deepseek-v4-pro"), None);
    assert_eq!(windows.get("nvidia/...:free"), Some(&"200000".to_string()));
}

#[test]
fn build_catalog_json_prefers_runtime_models_cache_entry() {
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let cache = serde_json::json!({
        "models": [{
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5 Runtime",
            "description": "runtime cache wins",
            "context_window": 272000u64,
            "max_context_window": 872000u64,
            "shell_type": "unified_exec"
        }]
    });
    std::fs::create_dir_all(&temp).unwrap();
    std::fs::write(
        temp.path().join("models_cache.json"),
        serde_json::to_string(&cache).unwrap(),
    )
    .unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());

    let entries = collect_catalog_entries("gpt-5.5", &HashMap::new(), &HashMap::new(), "");
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    let model = &catalog["models"][0];

    assert_eq!(model["slug"], "gpt-5.5");
    // 运行时缓存命中：display_name / shell_type 来自 models_cache.json（issue #2141）
    assert_eq!(model["display_name"], "GPT-5.5 Runtime");
    assert_eq!(model["shell_type"], "unified_exec");
    // 默认窗口来自缓存，不把缓存的 max 固定成运行时覆盖上限。
    assert_eq!(model["context_window"], 272_000);
    assert!(model["max_context_window"].is_null());
}

#[test]
fn build_catalog_json_falls_back_to_bundled_without_runtime_cache() {
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(&temp).unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());

    let entries = collect_catalog_entries("gpt-5.5", &HashMap::new(), &HashMap::new(), "");
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    let model = &catalog["models"][0];

    // 无运行时缓存时回落静态资产，字段仍然齐全
    assert_eq!(model["slug"], "gpt-5.5");
    assert_eq!(model["display_name"], "GPT-5.5");
    assert_eq!(model["context_window"], 272_000);
    assert!(model["supported_reasoning_levels"].as_array().is_some());
}

#[test]
fn native_fast_static_catalog_matches_picker_without_leaking_to_other_models() {
    let _lock = runtime_cache_env_lock();
    let home = tempfile::tempdir().unwrap();
    let _guard = CodexHomeEnvGuard::set(home.path());
    let entries = collect_catalog_entries(
        "gpt-5.5[1M]\ngpt-5.4\ngpt-5.5-preview\nother/gpt-5.5\ncustom",
        &HashMap::new(), &HashMap::new(), "",
    );
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    let models = catalog["models"].as_array().unwrap();
    assert_eq!(models.len(), 5);
    for entry in models {
        let slug = entry["slug"].as_str().unwrap();
        let supports = matches!(slug, "gpt-5.5" | "gpt-5.4");
        assert_eq!(entry["service_tiers"][0]["id"] == "priority", supports, "{slug}");
        if supports {
            assert!(entry["service_tiers"][0]["description"].is_string());
            assert_eq!(entry["additional_speed_tiers"], serde_json::json!(["fast"]));
            let ui = model_ui_metadata(slug).unwrap();
            assert_eq!(ui["serviceTiers"], entry["service_tiers"]);
            for deny in [serde_json::json!({"service_tiers": []}),
                         serde_json::json!({"additional_speed_tiers": []}),
                         serde_json::json!({"codex_plus_fast_support":"unsupported"})] {
                let ui = model_ui_metadata_with_override(slug, Some(&deny)).unwrap();
                assert_eq!(ui["prioritySupportOverride"], false);
                assert_eq!(ui["serviceTiers"], serde_json::json!([]));
                assert_eq!(ui["additionalSpeedTiers"], serde_json::json!([]));
            }
        }
    }
}

#[test]
fn catalog_metadata_matches_slug_case_insensitively() {
    use codex_plus_core::model_suffix::requires_bundled_metadata_catalog;

    // 供应商 Model Key 大小写不统一（GLM-5.3-FlashX），界面填大写也应命中内置元数据。
    assert!(requires_bundled_metadata_catalog("GPT-6-Astra"));
    assert!(!requires_bundled_metadata_catalog("gpt-6-astra-custom"));
    let metadata = model_ui_metadata("GPT-5.6-SOL").expect("Sol metadata should exist");
    assert_eq!(metadata["displayName"], "GPT-5.6-Sol");
}

#[test]
fn bundled_template_matches_slug_case_insensitively() {
    // codex bundled catalog 全小写 slug，界面填大写（GPT-5.4）也应命中模板：
    // 命中时保留模板默认窗口，运行时覆盖不受模板 max 限制。
    // 隔离 CODEX_HOME：否则查找链会先命中本机官方 models_cache.json，机器相关。
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());
    let entries = collect_catalog_entries("GPT-5.4", &HashMap::new(), &HashMap::new(), "GPT-5.4");
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    assert_eq!(catalog["models"][0]["slug"], "GPT-5.4");
    assert_eq!(catalog["models"][0]["context_window"], 272_000);
    assert!(catalog["models"][0]["max_context_window"].is_null());
}

#[test]
fn vendor_metadata_chain_matches_all_providers() {
    use codex_plus_core::model_suffix::requires_bundled_metadata_catalog;

    // 未配置窗口时，供应商元数据直接提供默认窗口与展示字段。
    assert!(requires_bundled_metadata_catalog("kimi-k3"));
    let entries = collect_catalog_entries(
        "kimi-k3\nglm-5.3\nqwen3.8-max\ngrok-4.7\nMiniMax-M3\nMiniMax-M3.1-Flash",
        &HashMap::new(),
        &HashMap::new(),
        "",
    );
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    let models = catalog["models"].as_array().unwrap();
    let find = |slug: &str| {
        models
            .iter()
            .find(|model| model["slug"] == slug)
            .expect(slug)
            .clone()
    };

    let k3 = find("kimi-k3");
    assert_eq!(k3["display_name"], "Kimi K3");
    assert_eq!(k3["context_window"], 1_048_576);
    assert!(k3["max_context_window"].is_null());
    assert_eq!(k3["apply_patch_tool_type"], "freeform");
    let efforts = effort_list(&k3);
    assert_eq!(efforts, vec!["low", "high", "max"]);

    let glm = find("glm-5.3");
    assert_eq!(glm["display_name"], "glm-5.3");
    assert_eq!(glm["context_window"], 1_048_576);
    assert_eq!(effort_list(&glm), vec!["low", "high", "max"]);

    let qwen = find("qwen3.8-max");
    assert_eq!(qwen["context_window"], 1_000_000);
    assert!(qwen["max_context_window"].is_null());
    assert_eq!(effort_list(&qwen), vec!["low", "medium", "xhigh"]);

    let grok = find("grok-4.7");
    assert_eq!(grok["display_name"], "Grok 4.7");
    assert_eq!(grok["context_window"], 500_000);
    assert_eq!(effort_list(&grok), vec!["low", "medium", "high", "xhigh"]);

    let minimax = find("MiniMax-M3");
    assert_eq!(minimax["display_name"], "MiniMax-M3");
    assert_eq!(minimax["context_window"], 1_048_576);
    assert_eq!(effort_list(&minimax), vec!["none", "high"]);

    let flash = find("MiniMax-M3.1-Flash");
    assert_eq!(flash["display_name"], "MiniMax-M3.1-Flash");
    assert_eq!(flash["context_window"], 1_048_576);
    assert_eq!(flash["default_reasoning_level"], "max");
    assert_eq!(
        effort_list(&flash),
        vec!["low", "medium", "high", "xhigh", "max"]
    );
}

fn effort_list(model: &serde_json::Value) -> Vec<&str> {
    model["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|level| level["effort"].as_str())
        .collect()
}

#[test]
fn vendor_metadata_chain_matches_case_insensitively() {
    // 界面填大写供应商 slug（GLM-5.3）也应命中内置供应商元数据。
    let entries = collect_catalog_entries("GLM-5.3", &HashMap::new(), &HashMap::new(), "GLM-5.3");
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    assert_eq!(catalog["models"][0]["slug"], "GLM-5.3");
    assert_eq!(catalog["models"][0]["display_name"], "glm-5.3");
    assert_eq!(catalog["models"][0]["context_window"], 1_048_576);
}

#[test]
fn compat_overlay_composes_with_runtime_cache_base() {
    // 精调层与官方 App 热更新的冲突裁决：官方缓存做基座（未被精调覆盖的字段
    // 流入官方最新值），精调字段覆盖其上（产品特性不被官方数据冲掉）。
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let cache = serde_json::json!({
        "models": [{
            "slug": "gpt-5.6-sol",
            "display_name": "GPT-5.6 Sol Runtime",
            "context_window": 400_000u64,
            "max_context_window": 400_000u64,
            "shell_type": "shell_command",
            // 精调文件未定义的字段：官方热更新应原样流入
            "truncation_policy": { "mode": "tokens", "limit": 999 }
        }]
    });
    std::fs::create_dir_all(temp.path()).unwrap();
    std::fs::write(temp.path().join("models_cache.json"), cache.to_string()).unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());

    let entries = collect_catalog_entries("gpt-5.6-sol", &HashMap::new(), &HashMap::new(), "");
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    let model = &catalog["models"][0];
    // 精调覆盖：窗口与 Fast 档保持产品级取值
    assert_eq!(model["context_window"], 272_000);
    assert!(model["max_context_window"].is_null());
    assert_eq!(model["additional_speed_tiers"], serde_json::json!(["fast"]));
    // 官方流入：精调未定义的截断策略取缓存最新值
    assert_eq!(model["truncation_policy"]["limit"], 999);
}

#[test]
fn builtin_model_metadata_matches_with_source() {
    // builtin_model_metadata 会读 CODEX_HOME/models_cache.json，与其他
    // 临时改写 CODEX_HOME 的测试互斥。
    let _lock = runtime_cache_env_lock();

    // 供应商事实层：附带来源名
    let kimi = builtin_model_metadata("kimi-k3").expect("kimi-k3 内置");
    assert_eq!(kimi.source, "Kimi");
    assert_eq!(kimi.entry["display_name"], "Kimi K3");
    // 大小写不敏感 + [1M] 后缀剥除
    let sol = builtin_model_metadata("GPT-5.6-SOL[1M]").expect("gpt-5.6-sol 内置");
    assert_eq!(sol.source, "gpt-5.6 兼容");
    assert_eq!(sol.entry["slug"], "gpt-5.6-sol");
    // 官方 bundled 层
    let official = builtin_model_metadata("gpt-5.5").expect("gpt-5.5 官方内置");
    assert_eq!(official.source, "官方内置");
    // 快照名兜底：`-preview` 与日期后缀落到资产里的正式条目。
    let snapshot = builtin_model_metadata("google/gemini-3.1-pro-preview").expect("快照名兜底");
    assert_eq!(snapshot.entry["slug"], "gemini-3.1-pro");
    assert_eq!(snapshot.source, "Gemini");
    // 未命中 → None（生成时回退 gpt-5.5 模板）
    assert!(builtin_model_metadata("unknown-model-xyz").is_none());
    assert!(builtin_model_metadata("").is_none());
}

#[test]
fn anthropic_asset_covers_claude_effort_levels() {
    let _lock = runtime_cache_env_lock();

    fn efforts(entry: &serde_json::Value) -> Vec<String> {
        entry["supported_reasoning_levels"]
            .as_array()
            .expect("带思考等级")
            .iter()
            .map(|level| level["effort"].as_str().unwrap().to_string())
            .collect()
    }

    // 中转常见的 `anthropic/` 前缀写法：剥掉前缀后命中资产。
    let opus = builtin_model_metadata("anthropic/claude-opus-5.5").expect("claude-opus-5.5 内置");
    assert_eq!(opus.source, "Anthropic");
    assert_eq!(opus.entry["slug"], "claude-opus-5.5");
    // 官方 Effort 页：opus-5.5 默认 medium（其余多数默认 high）。
    assert_eq!(opus.entry["default_reasoning_level"], "medium");
    assert_eq!(
        efforts(&opus.entry),
        vec!["low", "medium", "high", "xhigh", "max"]
    );
    // 官方 Models overview：当前在售模型 1M 上下文 / 128K 输出、文本 + 图片输入。
    assert_eq!(opus.entry["context_window"], 1_000_000);
    assert_eq!(opus.entry["max_output_tokens"], 128_000);
    assert_eq!(
        opus.entry["input_modalities"],
        serde_json::json!(["text", "image"])
    );

    // 官方：sonnet-4.6 支持 max 但不支持 xhigh（"Not every model that supports max supports xhigh"）。
    let sonnet = builtin_model_metadata("claude-sonnet-4.6").expect("claude-sonnet-4.6 内置");
    assert_eq!(sonnet.entry["default_reasoning_level"], "high");
    assert_eq!(
        efforts(&sonnet.entry),
        vec!["low", "medium", "high", "max"]
    );

    // 11 个 Claude 模型全部命中，不再落到通用四档。
    for slug in [
        "claude-fable-5",
        "claude-fable-5.1",
        "claude-fable-5.2",
        "claude-opus-4.7",
        "claude-opus-4.8",
        "claude-opus-5",
        "claude-opus-5.5",
        "claude-sonnet-4.6",
        "claude-sonnet-5",
        "claude-sonnet-5.5",
        "claude-haiku-5.5",
    ] {
        let metadata = builtin_model_metadata(slug).unwrap_or_else(|| panic!("{slug} 内置"));
        assert_eq!(metadata.source, "Anthropic");
        assert!(!efforts(&metadata.entry).is_empty(), "{slug} 缺思考等级");
    }
}

#[test]
fn builtin_resolution_and_catalog_requirement_share_suffix_and_case_rules() {
    use codex_plus_core::model_suffix::requires_bundled_metadata_catalog;

    let _lock = runtime_cache_env_lock();

    let metadata = builtin_model_metadata("  GPT-6-SOL[1M]  ")
        .expect("规范化后应命中 gpt-6-sol 兼容元数据");
    assert_eq!(metadata.entry["slug"], "gpt-6-sol");
    assert!(requires_bundled_metadata_catalog("GPT-6-SOL[1M]"));
    assert!(requires_bundled_metadata_catalog("gpt-6-sol"));
    assert!(!requires_bundled_metadata_catalog(" unknown-model-xyz[1M] "));

    let entries = collect_catalog_entries("GPT-6-SOL[1M]", &HashMap::new(), &HashMap::new(), "");
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    let model = &catalog["models"][0];
    assert_eq!(model["slug"], "GPT-6-SOL");
    assert_eq!(model["context_window"], 1_000_000);
}

#[test]
fn builtin_model_metadata_index_covers_all_embedded_entries() {
    let _lock = runtime_cache_env_lock();

    let index = builtin_model_metadata_index();
    // 60 条精调/供应商全量 + 官方 bundled 静态资产（随 sync_official_models.py
    // 增长，与精调层重叠的官方 slug 以精调来源优先去重）——不锁死总数，
    // 只断言结构完整与已知覆盖。
    assert!(index.len() >= 60, "内置索引至少覆盖 60 条精调/供应商条目");
    let mut seen = std::collections::HashSet::new();
    for entry in &index {
        let slug = entry["slug"].as_str().expect("slug");
        assert!(seen.insert(slug.to_ascii_lowercase()), "slug 重复：{slug}");
        assert!(entry["source"].as_str().is_some_and(|s| !s.is_empty()));
    }
    for expected in [
        "kimi-k3",
        "gpt-5.6-sol",
        "gpt-6-astra",
        "gpt-5.5",
        "deepseek-v4.1-flash",
    ] {
        assert!(
            seen.contains(&expected.to_ascii_lowercase()),
            "缺少 {expected}"
        );
    }
    let kimi = index.iter().find(|e| e["slug"] == "kimi-k3").unwrap();
    assert_eq!(kimi["source"], "Kimi");
    assert_eq!(kimi["context_window"], 1_048_576);
    // 「思考等级」列的内置初值随索引一起下发（effort 数组 + 默认档）。
    let kimi_efforts: Vec<_> = kimi["supported_reasoning_levels"]
        .as_array()
        .expect("内置条目带思考等级")
        .iter()
        .map(|level| level["effort"].as_str().unwrap())
        .collect();
    assert_eq!(kimi_efforts, vec!["low", "high", "max"]);
    // 官方：low/high/max，默认 max。
    assert_eq!(kimi["default_reasoning_level"], "max");
}

#[test]
fn builtin_model_metadata_hits_runtime_cache_layer() {
    // 运行时官方缓存（models_cache.json）命中的模型：来源标为官方内置，
    // 且预填/查询用运行时的窗口数据而不是静态资产的。
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path()).unwrap();
    std::fs::write(
        temp.path().join("models_cache.json"),
        serde_json::json!({
            "models": [{
                "slug": "runtime-only-model",
                "display_name": "Runtime Only Model",
                "context_window": 1_048_222u64,
                "max_context_window": 1_048_222u64,
                "truncation_policy": { "mode": "tokens", "limit": 12345 }
            }]
        })
        .to_string(),
    )
    .unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());

    let metadata = builtin_model_metadata("runtime-only-model").expect("运行时缓存命中");
    assert_eq!(metadata.source, "官方内置");
    assert_eq!(metadata.entry["display_name"], "Runtime Only Model");
    // 运行时数据（非静态资产）被取到
    assert_eq!(metadata.entry["truncation_policy"]["limit"], 12345);

    // 索引同样收录运行时层 slug
    let index = builtin_model_metadata_index();
    assert!(
        index.iter().any(|e| e["slug"] == "runtime-only-model"),
        "索引应覆盖运行时官方缓存条目"
    );
}

#[test]
fn builtin_model_metadata_index_dedupes_case_variants_and_skips_invalid() {
    // 大小写变体去重 + 无 slug / 非对象条目跳过（脏数据防御）
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path()).unwrap();
    std::fs::write(
        temp.path().join("models_cache.json"),
        serde_json::json!({
            "models": [
                { "slug": "Glm-5.3", "display_name": "case variant dup" },
                { "display_name": "no slug, must be skipped" },
                "not-an-object"
            ]
        })
        .to_string(),
    )
    .unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());

    let index = builtin_model_metadata_index();
    // glm-5.3 静态层先命中（Kimi 等供应商顺序在前），大小写变体被去重
    let glm: Vec<_> = index
        .iter()
        .filter(|e| e["slug"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("glm-5.3")))
        .collect();
    assert_eq!(glm.len(), 1, "大小写变体只应保留首次命中的来源");
    assert_eq!(glm[0]["source"], "GLM");
}

#[test]
fn collect_entries_prefers_inline_suffix_over_model_windows_map() {
    // 行内后缀（model_list 里的 `slug[1M]` 写法）是用户显式意图，优先于
    // model_windows map 里同名条目的窗口值。
    let mut windows = HashMap::new();
    windows.insert("deepseek-v4-pro".to_string(), "256K".to_string());
    let entries = collect_catalog_entries("deepseek-v4-pro[1M]", &windows, &HashMap::new(), "");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].slug, "deepseek-v4-pro");
    assert_eq!(entries[0].suffix_window, Some(1_000_000));
}

// 补回被 02ee176 无意删除的 sol/luna 元数据覆盖（commit message 当时未说明
// 删除原因；资产与解析链路均未变化，断言原样保留）。
#[test]
fn gpt6_sol_luna_metadata_matches_official_efforts_fast_and_default_window() {
    use codex_plus_core::model_suffix::requires_bundled_metadata_catalog;

    // catalog 生成链会读 CODEX_HOME/models_cache.json，与其他临时改写
    // CODEX_HOME 的测试互斥。
    let _lock = runtime_cache_env_lock();

    let entries = collect_catalog_entries(
        "gpt-6-sol\ngpt-6-luna",
        &HashMap::new(),
        &HashMap::new(),
        "gpt-6-sol",
    );
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    for slug in ["gpt-6-sol", "gpt-6-luna"] {
        let mut expected_efforts = vec!["none", "low", "medium", "high", "xhigh", "max"];
        if slug == "gpt-6-sol" {
            expected_efforts.push("ultra");
        }
        assert!(requires_bundled_metadata_catalog(slug));
        let model = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["slug"] == slug)
            .unwrap();
        let ui = model_ui_metadata(slug).unwrap();
        for (levels, key) in [
            (&model["supported_reasoning_levels"], "effort"),
            (&ui["supportedReasoningEfforts"], "reasoningEffort"),
        ] {
            let efforts = levels
                .as_array()
                .unwrap()
                .iter()
                .map(|level| level[key].as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(efforts, expected_efforts);
        }
        assert_eq!(ui["displayName"], model["display_name"]);
        assert_eq!(model["default_reasoning_level"], "medium");
        assert_eq!(ui["defaultReasoningEffort"], "medium");
        assert_eq!(model["context_window"], 272_000);
        assert!(model["max_context_window"].is_null());
        assert_eq!(model["additional_speed_tiers"], serde_json::json!(["fast"]));
        assert_eq!(ui["additionalSpeedTiers"], model["additional_speed_tiers"]);
        assert_eq!(model["service_tiers"][0]["id"], "priority");
        assert_eq!(ui["serviceTiers"], model["service_tiers"]);
        assert_eq!(model["supports_search_tool"], true);
        assert_eq!(model["use_responses_lite"], false);
    }

    assert!(!requires_bundled_metadata_catalog("gpt-6-sol-custom"));
    assert!(model_ui_metadata("gpt-6-luna-custom").is_none());
    let overridden: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, Some(200_000))).unwrap();
    for model in overridden["models"].as_array().unwrap() {
        assert_eq!(model["context_window"], 200_000);
        assert!(model["max_context_window"].is_null());
    }
}

/// Kimi 的 Responses 接口不认 `tool_search`：内置元数据按模型名声明关闭，
/// 管理器元数据面板（按模型名查）与任意上游生成的 catalog（含第三方中转）都是 false。
#[test]
fn kimi_builtin_metadata_disables_search_tool() {
    for slug in ["kimi-k3", "k3", "kimi-k2.6", "kimi-k2.7-code-highspeed", "kimi-k3[1M]"] {
        let metadata = builtin_model_metadata(slug).unwrap_or_else(|| panic!("{slug} 应命中内置元数据"));
        assert_eq!(metadata.entry["supports_search_tool"], false, "{slug}");
    }
    let entries = collect_catalog_entries("kimi-k3", &HashMap::new(), &HashMap::new(), "kimi-k3");
    let catalog: serde_json::Value =
        serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap();
    assert_eq!(catalog["models"][0]["supports_search_tool"], false);
}

#[test]
fn deepseek_metadata_carries_its_own_instructions_template() {
    // 第三方模型克隆 bundled 模板首条（gpt-5.5）补齐字段；DeepSeek 条目若不带
    // model_messages.instructions_template，就会继承 gpt-5.5 的提示词。那份提示词
    // 没有 commentary / final 通道规则，模型会把"我接下来要做 X"当成一轮的结束：
    // Codex 只在回复带工具调用时才继续下一轮，于是任务在每段说明后中断。
    // DeepSeek 官方 setup 脚本的提示词写明了两通道规则，这里必须随条目下发。
    for slug in [
        "deepseek-v4-flash",
        "deepseek-v4-pro",
        "deepseek-v4.1-flash",
        "deepseek-flash",
        "deepseek-v4-flash-0731",
        "deepseek-v4-pro-0813",
        "deepseek-v4-flash-vision",
        "deepseek-v4-flash-vision-exp",
    ] {
        let metadata =
            builtin_model_metadata(slug).unwrap_or_else(|| panic!("{slug} 应有内置元数据"));
        let template = metadata
            .entry
            .get("model_messages")
            .and_then(|messages| messages.get("instructions_template"))
            .and_then(|value| value.as_str())
            .unwrap_or_else(|| {
                panic!("{slug} 必须自带 instructions_template，不能继承 gpt-5.5 的")
            });
        assert!(
            template.contains("`commentary` channel") && template.contains("`final` channel"),
            "{slug} 的提示词缺少 commentary/final 两通道规则"
        );
        assert!(
            template.contains("end your turn by sending a final message"),
            "{slug} 的提示词没有说明 commentary 不算结束本轮"
        );
        // 官方文案里的弯引号（’ “ ”）按 UTF-8 写入；曾被按 Latin-1 误解码成 â 乱码。
        assert!(
            !template.contains('\u{e2}') && template.contains("user’s request"),
            "{slug} 的提示词含编码乱码"
        );
        // base_instructions 有值时生成链不会从 instructions_template 镜像
        // （model_suffix.rs 只在它缺失时补），所以必须由条目自己给出，
        // 否则 codex 读到的仍是克隆来的 gpt-5.5 文案。
        let base = metadata
            .entry
            .get("base_instructions")
            .and_then(|value| value.as_str())
            .unwrap_or_else(|| panic!("{slug} 必须自带 base_instructions"));
        assert_eq!(
            base, template,
            "{slug} 的 base_instructions 必须与 instructions_template 一致"
        );
        assert!(
            base.contains("end your turn by sending a final message"),
            "{slug} 的 base_instructions 仍是旧文案，codex 实际读的是它"
        );
    }
}

#[test]
fn model_ui_metadata_forwards_image_input_modalities() {
    // 内置元数据里 camelCase / snake_case 的模态声明都要能透传到 UI。
    let metadata = model_ui_metadata("gpt-6-astra").expect("Astra metadata should exist");
    assert_eq!(metadata["inputModalities"], serde_json::json!(["text", "image"]));
    assert_eq!(metadata["input_modalities"], serde_json::json!(["text", "image"]));
    assert_eq!(metadata["supportsImageDetailOriginal"], serde_json::json!(true));

    // 缺键时不能凭空添加字段，避免给纯文本模型错误宣称图片能力。
    let custom = serde_json::json!({
        "display_name": "Provider Text Only",
        "description": "Provider description"
    });
    let ui = model_ui_metadata_with_override("custom-text-only", Some(&custom)).unwrap();
    assert!(ui.get("inputModalities").is_none());
    assert!(ui.get("input_modalities").is_none());
    assert!(ui.get("supportsImageDetailOriginal").is_none());

    // 用户覆盖的 snake_case 声明优先级最高，且只有显式声明的模态数组才写 UI。
    let override_with_image = serde_json::json!({
        "input_modalities": ["text", "image"],
        "supports_image_detail_original": false
    });
    let ui = model_ui_metadata_with_override("custom-user-image", Some(&override_with_image)).unwrap();
    assert_eq!(ui["inputModalities"], serde_json::json!(["text", "image"]));
    assert_eq!(ui["input_modalities"], serde_json::json!(["text", "image"]));
    assert_eq!(ui["supportsImageDetailOriginal"], serde_json::json!(false));

    // camelCase 用户覆盖同样要读得到。
    let override_camel = serde_json::json!({
        "inputModalities": ["text"],
        "supportsImageDetailOriginal": true
    });
    let ui = model_ui_metadata_with_override("custom-user-camel", Some(&override_camel)).unwrap();
    assert_eq!(ui["inputModalities"], serde_json::json!(["text"]));
    assert_eq!(ui["input_modalities"], serde_json::json!(["text"]));
    assert_eq!(ui["supportsImageDetailOriginal"], serde_json::json!(true));
}

/// 取 catalog 里某个 slug 的条目（测试辅助）。
fn catalog_model<'a>(catalog: &'a serde_json::Value, slug: &str) -> &'a serde_json::Value {
    catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["slug"] == slug)
        .unwrap_or_else(|| panic!("catalog 缺少 {slug}"))
}

fn build_catalog_for(model_list: &str) -> serde_json::Value {
    let entries = collect_catalog_entries(model_list, &HashMap::new(), &HashMap::new(), "");
    serde_json::from_str(&build_model_catalog_json(&entries, None)).unwrap()
}

#[test]
fn gpt62_models_without_exact_entry_use_gpt6_family_identity() {
    // #3180：未收录的 GPT-6.x 型号（如 gpt-6.9-astra / gpt-6.9-sol）没有精确条目，旧逻辑回退 bundled 首条（gpt-5.5），
    // base_instructions 与 instructions_template 都带着 "based on GPT-5"，模型会自认 GPT-5。
    // 隔离 CODEX_HOME，避免本机 models_cache.json 影响选择。
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());
    let catalog = build_catalog_for("gpt-6.9-astra\ngpt-6.9-sol");

    for slug in ["gpt-6.9-astra", "gpt-6.9-sol"] {
        let model = catalog_model(&catalog, slug);
        let base = model["base_instructions"].as_str().expect("base_instructions 必须是字符串");
        let template = model["model_messages"]["instructions_template"]
            .as_str()
            .expect("应继承家族模板的 instructions_template");
        for (field, text) in [("base_instructions", base), ("instructions_template", template)] {
            assert!(!text.contains("based on GPT-5"), "{slug} 的 {field} 仍是 GPT-5 身份文案");
            assert!(text.contains("based on GPT-6"), "{slug} 的 {field} 应是 GPT-6 身份文案");
        }
        // 家族回退仍然是回退：展示名按列表条目生成，不冒用家族模板的名字和描述。
        assert_eq!(model["slug"], slug);
        assert_eq!(model["display_name"], slug);
        assert_eq!(model["description"], slug);
        // 借用模板不能证明并行工具调用，保持保守。
        assert_eq!(model["supports_parallel_tool_calls"], false);
        // 继承 GPT-6 家族能力字段，而不是 gpt-5.5 的。
        assert!(
            model["model_messages"].get("confirmation_policies").is_some(),
            "{slug} 应继承 GPT-6 家族的 model_messages"
        );
    }
}

#[test]
fn unknown_gpt5_models_keep_the_generic_fallback_template() {
    // 家族回退只修跨代（#3180）；未知 gpt-5.x 仍用 bundled 首条（gpt-5.5），
    // 不改借更新的 gpt-5.2 等模板（shell_type、截断策略、自我介绍都会跟着变）。
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());
    let catalog = build_catalog_for("gpt-5\ngpt-5.1\ngpt-5-codex\ngpt-5.1-codex-max");
    let fallback = codex_plus_core::model_suffix::fallback_template_info().unwrap().0;
    let fallback_template = builtin_model_metadata(&fallback).unwrap().entry["model_messages"]
        ["instructions_template"]
        .as_str()
        .unwrap()
        .to_string();
    for slug in ["gpt-5", "gpt-5.1", "gpt-5-codex", "gpt-5.1-codex-max"] {
        assert_eq!(
            catalog_model(&catalog, slug)["model_messages"]["instructions_template"]
                .as_str()
                .unwrap(),
            fallback_template,
            "{slug}"
        );
    }
}

#[test]
fn gpt62_family_template_prefers_same_series_and_closest_known_version() {
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());
    let catalog = build_catalog_for("gpt-6.9-astra\ngpt-6.9-sol\ngpt-6.2-luna\ngpt-6.2-terra");
    let template_of = |slug: &str| {
        catalog_model(&catalog, slug)["model_messages"]["instructions_template"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let bundled_template = |slug: &str| {
        builtin_model_metadata(slug).unwrap().entry["model_messages"]["instructions_template"]
            .as_str()
            .unwrap()
            .to_string()
    };
    // 同系列、版本最接近：astra 只有 gpt-6-astra；sol 取 gpt-6.1-sol 而非 gpt-6-sol。
    assert_eq!(template_of("gpt-6.9-astra"), bundled_template("gpt-6-astra"));
    assert_eq!(template_of("gpt-6.9-sol"), bundled_template("gpt-6.1-sol"));
    assert_eq!(template_of("gpt-6.2-luna"), bundled_template("gpt-6-luna"));
    assert_eq!(template_of("gpt-6.2-terra"), bundled_template("gpt-6.1-terra"));
    assert_ne!(bundled_template("gpt-6.1-sol"), bundled_template("gpt-6-sol"));

    // 没有同系列时退到同主版本（gpt-6*），而不是另一代的 gpt-5.5。
    let catalog = build_catalog_for("gpt-6.2-nova\ngpt-6.2");
    for slug in ["gpt-6.2-nova", "gpt-6.2"] {
        let model = catalog_model(&catalog, slug);
        let template = model["model_messages"]["instructions_template"].as_str().unwrap();
        assert!(template.contains("based on GPT-6"), "{slug} 应回退同主版本模板");
        assert!(!template.contains("based on GPT-5"), "{slug} 不应继承 GPT-5 文案");
    }
}

#[test]
fn gpt62_family_template_also_covers_runtime_cache_entries() {
    // 运行时官方缓存里的同家族条目与 bundled 一起参与挑选：
    // 缓存里更接近的 gpt-6.1-luna 要胜过 bundled 的 gpt-6-luna。
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let cache = serde_json::json!({
        "models": [{
            "slug": "gpt-6.1-luna",
            "display_name": "runtime luna",
            "context_window": 272000u64,
            "base_instructions": "You are Codex, an agent based on GPT-6 (runtime luna).",
            "model_messages": {
                "instructions_template": "You are Codex, an agent based on GPT-6 (runtime luna)."
            }
        }, {
            "slug": "gpt-6.9-sol",
            "display_name": "runtime sol",
            "context_window": 272000u64,
            "base_instructions": "You are Codex, an agent based on GPT-6 (runtime exact).",
            "model_messages": {
                "instructions_template": "You are Codex, an agent based on GPT-6 (runtime exact)."
            }
        }]
    });
    std::fs::write(temp.path().join("models_cache.json"), cache.to_string()).unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());

    let catalog = build_catalog_for("gpt-6.9-sol\ngpt-6.2-luna");
    // 缓存里有精确条目时仍走精确匹配，不受家族回退影响。
    let exact = catalog_model(&catalog, "gpt-6.9-sol");
    assert_eq!(exact["base_instructions"], "You are Codex, an agent based on GPT-6 (runtime exact).");
    assert_eq!(exact["display_name"], "runtime sol");
    // gpt-6.2-luna 没有精确条目：同系列且版本更近的缓存条目作为模板，但仍算回退。
    let luna = catalog_model(&catalog, "gpt-6.2-luna");
    assert_eq!(luna["base_instructions"], "You are Codex, an agent based on GPT-6 (runtime luna).");
    assert_eq!(luna["display_name"], "gpt-6.2-luna");
    assert_eq!(luna["supports_parallel_tool_calls"], false);
}

#[test]
fn exact_builtin_models_keep_their_own_prompts_after_family_fallback() {
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());
    let catalog = build_catalog_for("gpt-5.4\ngpt-5.5\ngpt-6-astra\ngpt-6.1-sol\ngpt-6-sol");
    for slug in ["gpt-5.4", "gpt-5.5", "gpt-6-astra", "gpt-6.1-sol", "gpt-6-sol"] {
        let built = catalog_model(&catalog, slug);
        let expected = builtin_model_metadata(slug).unwrap().entry;
        assert_eq!(
            built["model_messages"]["instructions_template"],
            expected["model_messages"]["instructions_template"],
            "{slug} 的 instructions_template 不应被回退逻辑改动"
        );
        if expected.get("base_instructions").is_some_and(|value| value.is_string()) {
            assert_eq!(built["base_instructions"], expected["base_instructions"], "{slug}");
        }
    }
    // 精确命中仍然使用自己的展示名，说明没有被当成回退。
    assert_eq!(catalog_model(&catalog, "gpt-6-astra")["display_name"], "GPT-6-Astra");
    assert_eq!(catalog_model(&catalog, "gpt-5.4")["display_name"], "gpt-5.4");
    assert!(catalog_model(&catalog, "gpt-5.4")["base_instructions"]
        .as_str()
        .unwrap()
        .contains("based on GPT-5"));
}

#[test]
fn family_fallback_is_not_reported_as_builtin_metadata() {
    use codex_plus_core::model_suffix::requires_bundled_metadata_catalog;

    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());
    // 家族模板只是 clone 底板，不算该 slug 自己的内置元数据。
    for slug in ["gpt-6.9-astra", "gpt-6.9-sol", "gpt-6.9-sol[1M]"] {
        assert!(builtin_model_metadata(slug).is_none(), "{slug}");
        assert!(!requires_bundled_metadata_catalog(slug), "{slug}");
    }
    // 管理器查询未命中时的回退提示应与生成链一致，返回真实家族模板而非误报 gpt-5.5。
    assert_eq!(
        codex_plus_core::model_suffix::fallback_template_info_for("gpt-6.9-sol").map(|(s, _)| s),
        Some("gpt-6.1-sol".to_string())
    );
    assert_eq!(
        codex_plus_core::model_suffix::fallback_template_info_for("my-custom-model").map(|(s, _)| s),
        codex_plus_core::model_suffix::fallback_template_info().map(|(s, _)| s)
    );
}

#[test]
fn unrelated_unknown_slugs_still_fall_back_to_first_bundled_template() {
    // 末级回退保持不变：不属于任何 gpt-N 家族的自定义模型继续克隆 bundled 首条，不 panic。
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());
    let first_template = builtin_model_metadata("gpt-5.5").unwrap().entry["model_messages"]
        ["instructions_template"]
        .clone();
    let catalog = build_catalog_for(
        "my-custom-model\ngpt-oss-120b-custom\ngpt-reserve-x\ngpt-9.1-zeta\ngpt-\ngpt-6.x-sol",
    );
    for slug in [
        "my-custom-model",
        "gpt-oss-120b-custom",
        "gpt-reserve-x",
        "gpt-9.1-zeta",
        "gpt-",
        "gpt-6.x-sol",
    ] {
        let model = catalog_model(&catalog, slug);
        assert_eq!(model["model_messages"]["instructions_template"], first_template, "{slug}");
        assert_eq!(model["display_name"], slug);
        assert!(!model["base_instructions"].as_str().unwrap().is_empty(), "{slug}");
    }
}

/// 官方链路专属字段：未命中官方条目的克隆不应带上（#3193）。
fn assert_no_official_only_fields(model: &serde_json::Value, slug: &str) {
    assert!(model.get("tool_mode").is_none_or(|value| value.is_null()), "{slug} 不应继承 tool_mode");
    assert!(model.get("prefer_websockets").is_none_or(|value| value.is_null()), "{slug} 不应继承 prefer_websockets");
    assert_eq!(model["use_responses_lite"], false, "{slug} 不应继承 use_responses_lite=true");
}

#[test]
fn unmatched_relay_slugs_do_not_inherit_official_only_family_fields() {
    // #3193：gpt-6.1-sol-relay 没有精确条目，家族回退整条 clone 了 gpt-6.1-sol，
    // tool_mode=code_mode_only 跟着进了目录；不支持 code mode exec 的中转因此拿不到任何工具。
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());
    let catalog = build_catalog_for(
        "gpt-6.1-sol-relay\ngpt-6.9-sol\ngpt-6.9-astra\ngpt-6.2-luna\ngpt-6.2-nova\ngpt-5.6-sol-relay",
    );
    for slug in [
        "gpt-6.1-sol-relay",
        "gpt-6.9-sol",
        "gpt-6.9-astra",
        "gpt-6.2-luna",
        "gpt-6.2-nova",
        "gpt-5.6-sol-relay",
    ] {
        assert_no_official_only_fields(catalog_model(&catalog, slug), slug);
    }

    // 只去掉官方专属字段，家族回退本身（#3180）不退化：GPT-6 未知模型仍是 GPT-6 身份文案。
    for slug in ["gpt-6.1-sol-relay", "gpt-6.9-sol", "gpt-6.9-astra"] {
        let model = catalog_model(&catalog, slug);
        let base = model["base_instructions"].as_str().unwrap();
        let template = model["model_messages"]["instructions_template"].as_str().unwrap();
        for (field, text) in [("base_instructions", base), ("instructions_template", template)] {
            assert!(!text.contains("based on GPT-5"), "{slug} 的 {field} 仍是 GPT-5 身份文案");
            assert!(text.contains("based on GPT-6"), "{slug} 的 {field} 应是 GPT-6 身份文案");
        }
        // 仍是回退：展示名按列表条目生成，并行工具调用保持保守。
        assert_eq!(model["display_name"], slug);
        assert_eq!(model["supports_parallel_tool_calls"], false);
    }
}

#[test]
fn exact_official_models_keep_their_official_only_fields() {
    // 精确命中（bundled + 兼容层）的官方模型不受影响：tool_mode / prefer_websockets 照旧。
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());
    let slugs = ["gpt-6.1-sol", "gpt-6.1-terra", "gpt-6-sol", "gpt-6-astra", "gpt-5.6-sol", "gpt-5.6-terra"];
    let catalog = build_catalog_for(&slugs.join("\n"));
    for slug in slugs {
        let built = catalog_model(&catalog, slug);
        let expected = builtin_model_metadata(slug).unwrap().entry;
        assert_eq!(expected["tool_mode"], "code_mode_only", "{slug} 的官方元数据应带 tool_mode");
        assert_eq!(built["tool_mode"], "code_mode_only", "{slug}");
        assert_eq!(built["prefer_websockets"], expected["prefer_websockets"], "{slug}");
        assert_eq!(built["use_responses_lite"], expected["use_responses_lite"], "{slug}");
    }
    // gpt-6.1-sol 的 prefer_websockets 来自 bundled 官方条目，必须保留。
    assert_eq!(catalog_model(&catalog, "gpt-6.1-sol")["prefer_websockets"], true);
}

#[test]
fn runtime_cache_family_templates_also_drop_official_only_fields() {
    // 家族模板取自运行时官方缓存时同样适用：缓存里的 gpt-6.2-sol 带 tool_mode，
    // 精确命中保留，借它做模板的 gpt-6.2-sol-relay 不继承。
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let cache = serde_json::json!({
        "models": [{
            "slug": "gpt-6.2-sol",
            "display_name": "runtime sol",
            "context_window": 272000u64,
            "base_instructions": "You are Codex, an agent based on GPT-6 (runtime exact).",
            "tool_mode": "code_mode_only",
            "use_responses_lite": true,
            "prefer_websockets": true,
            "supports_parallel_tool_calls": true,
            "model_messages": {
                "instructions_template": "You are Codex, an agent based on GPT-6 (runtime exact)."
            }
        }]
    });
    std::fs::write(temp.path().join("models_cache.json"), cache.to_string()).unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());

    let catalog = build_catalog_for("gpt-6.2-sol\ngpt-6.2-sol-relay");
    let exact = catalog_model(&catalog, "gpt-6.2-sol");
    assert_eq!(exact["tool_mode"], "code_mode_only");
    assert_eq!(exact["prefer_websockets"], true);
    assert_eq!(exact["use_responses_lite"], true);

    let relay = catalog_model(&catalog, "gpt-6.2-sol-relay");
    assert_eq!(relay["base_instructions"], "You are Codex, an agent based on GPT-6 (runtime exact).");
    assert_no_official_only_fields(relay, "gpt-6.2-sol-relay");
}

#[test]
fn gpt63_astra_exposes_persistent_reasoning_level_without_official_fast_tiers() {
    // #3656：中转站提供 gpt-6.3-astra（本机无官方登录缓存）时，
    // 目录与 UI 元数据应默认包含最新的 persistent（循环思考）档位，
    // 同时不泄漏官方专属字段（tool_mode / prefer_websockets / Fast service_tiers）。
    let _lock = runtime_cache_env_lock();
    let empty_home = tempfile::tempdir().unwrap();
    let _guard = CodexHomeEnvGuard::set(empty_home.path());

    let catalog = build_catalog_for("gpt-6.3-astra");
    let model = catalog_model(&catalog, "gpt-6.3-astra");
    let ui = model_ui_metadata("gpt-6.3-astra").expect("gpt-6.3-astra 应命中内置兼容元数据");
    assert_eq!(model["base_instructions"], "");
    assert!(
        model.get("model_messages").is_none(),
        "没有同名官方条目时不能借用 gpt-6-astra 的整套消息"
    );
    assert!(
        builtin_model_metadata("gpt-6.3-astra")
            .unwrap()
            .entry
            .get("model_messages")
            .is_none()
    );

    let expected = vec!["low", "medium", "high", "xhigh", "max", "ultra", "persistent"];
    for (levels, key) in [
        (&model["supported_reasoning_levels"], "effort"),
        (&ui["supportedReasoningEfforts"], "reasoningEffort"),
    ] {
        let efforts: Vec<_> = levels
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level[key].as_str().unwrap())
            .collect();
        assert_eq!(efforts, expected);
    }
    let persistent = model["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|level| level["effort"] == "persistent")
        .unwrap();
    assert_eq!(persistent["description"], "Keep working on long-running tasks");
    assert_eq!(model["display_name"], "GPT-6.3-Astra");
    let inputs = serde_json::json!(["text", "image", "audio"]);
    assert_eq!(model["input_modalities"], inputs);
    assert_eq!(ui["inputModalities"], inputs);
    assert_eq!(ui["input_modalities"], inputs);
    assert_eq!(model["service_tiers"], serde_json::json!([]));
    assert_eq!(model["additional_speed_tiers"], serde_json::json!([]));
    assert_no_official_only_fields(model, "gpt-6.3-astra");

    // 若本机已有官方运行时缓存的 gpt-6.3-astra，则保留其官方 Fast 档位与多模态字段，不被 compat 覆盖。
    let temp = tempfile::tempdir().unwrap();
    let cache = serde_json::json!({
        "models": [{
            "slug": "gpt-6.3-astra",
            "display_name": "GPT-6.3-Astra",
            "context_window": 272000u64,
            "input_modalities": ["text", "image", "audio"],
            "tool_mode": "code_mode_only",
            "use_responses_lite": true,
            "prefer_websockets": true,
            "service_tiers": [{ "id": "priority", "name": "Fast", "description": "2x speed, increased usage" }],
            "additional_speed_tiers": ["fast"],
            "base_instructions": "You are Codex, an agent based on GPT-6 (runtime 6.3).",
            "model_messages": {
                "instructions_template": "You are Codex, an agent based on GPT-6 (runtime 6.3)."
            }
        }]
    });
    std::fs::write(temp.path().join("models_cache.json"), cache.to_string()).unwrap();
    let _guard_cached = CodexHomeEnvGuard::set(temp.path());

    let cached_catalog = build_catalog_for("gpt-6.3-astra");
    let cached = catalog_model(&cached_catalog, "gpt-6.3-astra");
    assert_eq!(cached["service_tiers"][0]["id"], "priority");
    assert_eq!(cached["additional_speed_tiers"], serde_json::json!(["fast"]));
    assert_eq!(cached["input_modalities"], serde_json::json!(["text", "image", "audio"]));
    assert_eq!(cached["use_responses_lite"], true);
    assert_eq!(cached["tool_mode"], "code_mode_only");
}

/// #3878：未命中内置元数据的自定义/第三方模型（如 Opengateway 的
/// `deepseek/deepseek-v4.1-flash-eco`）借用通用模板时，不能把 GPT 模板里的
/// `supports_image_detail_original: true` 误带给模型目录，否则 Codex 会发出
/// 许多 Responses→Chat/SGLang 上游拒收的 `detail: "original"`。
#[test]
fn unknown_model_does_not_inherit_image_detail_original_from_fallback_template() {
    let _lock = runtime_cache_env_lock();
    let temp = tempfile::tempdir().unwrap();
    let _guard = CodexHomeEnvGuard::set(temp.path());
    let catalog = build_catalog_for("deepseek/deepseek-v4.1-flash-eco\ngpt-6-astra");
    let unknown = catalog_model(&catalog, "deepseek/deepseek-v4.1-flash-eco");
    assert_eq!(
        unknown["supports_image_detail_original"], false,
        "借用模板不应宣称支持 detail=original：{unknown}"
    );
    // 命中内置精确元数据的模型不受影响，仍保持其声明值。
    let known = catalog_model(&catalog, "gpt-6-astra");
    assert_eq!(known["supports_image_detail_original"], true);
}

#[test]
fn gpt62_sol_and_astra_match_builtin_metadata_without_leaking_official_fields() {
    use codex_plus_core::model_suffix::{
        builtin_model_has_service_tiers, builtin_model_metadata_index,
        requires_bundled_metadata_catalog,
    };

    let _lock = runtime_cache_env_lock();
    let empty_home = tempfile::tempdir().unwrap();
    let _guard = CodexHomeEnvGuard::set(empty_home.path());

    let index = builtin_model_metadata_index();
    let expected_levels = vec!["low", "medium", "high", "xhigh", "max", "ultra"];

    for (slug, display_name, expected_window, expected_source) in [
        ("gpt-6.2-sol", "GPT-6.2-Sol", 500_000u64, "gpt-6.2 Sol 兼容"),
        ("gpt-6.2-astra", "GPT-6.2-Astra", 272_000u64, "gpt-6-astra 兼容"),
    ] {
        assert!(requires_bundled_metadata_catalog(slug), "{slug} 应命中内置元数据");
        assert!(
            !builtin_model_has_service_tiers(slug),
            "{slug} 兼容条目不应自带官方 Fast 档位，保持官方池补齐与中转隔离"
        );
        let meta = builtin_model_metadata(slug).unwrap_or_else(|| panic!("{slug} 应命中内置元数据"));
        assert_eq!(meta.source, expected_source, "{slug} 来源");
        assert_eq!(meta.entry["display_name"], display_name, "{slug} 展示名");
        assert_eq!(meta.entry["context_window"], expected_window, "{slug} 窗口");
        assert!(
            index.iter().any(|item| item["slug"] == slug),
            "{slug} 应出现在 builtin_model_metadata_index"
        );

        let catalog = build_catalog_for(slug);
        let model = catalog_model(&catalog, slug);
        let ui = model_ui_metadata(slug).unwrap_or_else(|| panic!("{slug} 应有 UI 元数据"));
        for (levels, key) in [
            (&model["supported_reasoning_levels"], "effort"),
            (&ui["supportedReasoningEfforts"], "reasoningEffort"),
        ] {
            let efforts: Vec<_> = levels
                .as_array()
                .unwrap()
                .iter()
                .map(|level| level[key].as_str().unwrap())
                .collect();
            assert_eq!(efforts, expected_levels, "{slug} 思考档位");
        }
        assert_eq!(model["display_name"], display_name, "{slug}");
        assert_eq!(model["context_window"], expected_window, "{slug}");
        assert_eq!(model["supports_parallel_tool_calls"], true, "{slug}");
        assert_eq!(model["supports_image_detail_original"], true, "{slug}");
        assert_eq!(model["input_modalities"], serde_json::json!(["text", "image"]), "{slug}");
        assert_eq!(model["service_tiers"], serde_json::json!([]), "{slug}");
        assert_eq!(model["additional_speed_tiers"], serde_json::json!([]), "{slug}");
        assert_no_official_only_fields(model, slug);
        assert!(
            model["base_instructions"]
                .as_str()
                .unwrap_or_default()
                .contains("based on GPT-6"),
            "{slug} 应保留 GPT-6 身份文案"
        );
    }

    // 本机已有官方运行时缓存时，完整保留其官方 Fast 档位与官方链路字段。
    let temp = tempfile::tempdir().unwrap();
    let cache = serde_json::json!({
        "models": [{
            "slug": "gpt-6.2-sol",
            "display_name": "GPT-6.2-Sol",
            "context_window": 500000u64,
            "input_modalities": ["text", "image"],
            "tool_mode": "code_mode_only",
            "use_responses_lite": true,
            "prefer_websockets": true,
            "service_tiers": [{ "id": "priority", "name": "Fast", "description": "2x speed, increased usage" }],
            "additional_speed_tiers": ["fast"],
            "base_instructions": "You are Codex, an agent based on GPT-6 (runtime 6.2-sol).",
            "model_messages": {
                "instructions_template": "You are Codex, an agent based on GPT-6 (runtime 6.2-sol)."
            }
        }]
    });
    std::fs::write(temp.path().join("models_cache.json"), cache.to_string()).unwrap();
    let _guard_cached = CodexHomeEnvGuard::set(temp.path());

    let cached_catalog = build_catalog_for("gpt-6.2-sol");
    let cached = catalog_model(&cached_catalog, "gpt-6.2-sol");
    assert_eq!(cached["service_tiers"][0]["id"], "priority");
    assert_eq!(cached["additional_speed_tiers"], serde_json::json!(["fast"]));
    assert_eq!(cached["use_responses_lite"], true);
    assert_eq!(cached["tool_mode"], "code_mode_only");
    assert_eq!(cached["prefer_websockets"], true);
}
