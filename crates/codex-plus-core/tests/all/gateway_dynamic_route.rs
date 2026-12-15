//! 动态路由（确定性规则 + 可选意图分类器）集成测试。
//!
//! 每个涉及模拟上游的用例使用独立的供应商 id，避免与进程内全局 Key 池状态互相干扰。

use std::time::Duration;

use codex_plus_core::gateway::dynamic_route::{
    DEFAULT_INTENT_MAX_PROMPT_CHARS, DEFAULT_INTENT_TIMEOUT_MS, DynamicRouteCondition,
    DynamicRouteMatch, DynamicRouteRule, DynamicRoutingSettings, IntentRouteEntry,
    IntentRouterConfig, RequestSignals, build_intent_classifier_body, classify_intent,
    evaluate_rules, is_websocket_continuation, parse_intent_label,
};
use codex_plus_core::resident_helper::{ensure_resident_helper, stop_resident_helper};
use codex_plus_core::gateway::store::{
    AgentBinding, GatewayGroup, GatewayProvider, GatewaySettings, GatewayStore, GroupMember,
    GroupMode,
};
use codex_plus_core::protocol_proxy::COMPACTION_SUMMARY_INSTRUCTION;
use codex_plus_core::settings::{BackendSettings, RelayMode, RelayProfile, RelayProtocol};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn test_provider(
    id: &str,
    base_url: &str,
    model: &str,
    protocol: RelayProtocol,
) -> GatewayProvider {
    let relay = RelayProfile {
        id: id.to_string(),
        name: id.to_string(),
        relay_mode: RelayMode::PureApi,
        protocol,
        base_url: base_url.to_string(),
        api_key: format!("sk-{id}"),
        model_list: model.to_string(),
        ..RelayProfile::default()
    };
    GatewayProvider::new(relay, "")
}

fn test_gateway(agent: &str, provider: GatewayProvider, default_model: &str) -> GatewaySettings {
    let mut gateway = GatewaySettings {
        providers: vec![provider],
        auto_models: false,
        ..GatewaySettings::default()
    };
    gateway.bindings.insert(
        agent.to_string(),
        AgentBinding {
            enabled: true,
            model: default_model.to_string(),
            ..AgentBinding::default()
        },
    );
    gateway
}

fn rule(
    id: &str,
    name: &str,
    condition: DynamicRouteCondition,
    target_model: &str,
) -> DynamicRouteRule {
    DynamicRouteRule {
        id: id.to_string(),
        name: name.to_string(),
        enabled: true,
        agents: Vec::new(),
        source_models: Vec::new(),
        condition,
        target_model: target_model.to_string(),
    }
}

#[tokio::test]
async fn dynamic_route_advances_rotation_once_per_request() {
    // 网关读默认状态目录，在独立子进程里指定临时目录，避免影响同进程的其它测试。
    const CHILD: &str = "CODEX_PLUS_DYNAMIC_ROUTE_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let _lock = super::common::global_state_lock();
        let state = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "gateway_dynamic_route::dynamic_route_advances_rotation_once_per_request",
            ])
            .env(CHILD, "1")
            // 调试构建下网关完整请求链超过测试线程的默认栈大小。
            .env("RUST_MIN_STACK", "16777216")
            .env("CODEX_PLUS_STATE_DIR", state.path())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(state.path().join("gateway.json").is_file());
        return;
    }

    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "resp_rotate", "object": "response", "status": "completed",
            "output": [{"type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": "ok"}]}]
        })))
        .mount(&upstream)
        .await;
    let mut relay = codex_plus_core::provider_import::pool_relay_profile(
        "dyn-rotate",
        &format!("{}/v1", upstream.uri()),
        "test-only",
        RelayProtocol::Responses,
        "source",
        "source\nmodel-a\nmodel-b",
        &[],
    )
    .unwrap();
    relay.id = "dyn-rotate".into();
    let mut gateway = test_gateway("grok", GatewayProvider::new(relay, ""), "source");
    let binding = gateway.bindings.get_mut("grok").unwrap();
    binding.token = "dyn-test-token".into();
    let chat_binding = binding.clone();
    gateway.bindings.insert("opencode".into(), chat_binding);
    gateway.groups.push(GatewayGroup {
        id: "dyn-spin".into(),
        name: "dyn-spin".into(),
        mode: GroupMode::Rotate,
        members: ["model-a", "model-b"]
            .map(|model| GroupMember {
                model: format!("dyn-rotate/{model}"),
                weight: 1,
            })
            .into(),
        ..GatewayGroup::default()
    });
    gateway.dynamic_routing.enabled = true;
    gateway.dynamic_routing.rules.push(rule(
        "rotate",
        "rotate",
        DynamicRouteCondition::KeywordMatch {
            keywords: vec!["rotate".into()],
            case_sensitive: true,
        },
        "group/dyn-spin",
    ));
    GatewayStore::default().save(&gateway).unwrap();
    // 只在本用例的独立子进程内让真实 helper 监听临时回环端口。
    let addr = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    ensure_resident_helper(addr.port()).unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    for (path, body) in [
        (
            "/gw/grok/v1/responses",
            json!({"model": "source", "input": "rotate"}),
        ),
        (
            "/gw/opencode/v1/chat/completions",
            json!({"model": "source", "messages": [{"role": "user", "content": "rotate"}]}),
        ),
    ] {
        for _ in 0..2 {
            let response = client
                .post(format!("http://{addr}{path}"))
                .bearer_auth("dyn-test-token")
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = response.status();
            let text = response.text().await.unwrap();
            assert!(status.is_success(), "{path}: {status} {text}");
        }
    }
    stop_resident_helper();
    let models: Vec<_> = upstream
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| request.body_json::<serde_json::Value>().unwrap()["model"].clone())
        .collect();
    // 两条路径各发两次，预检查若也推进轮换，双成员组将始终选到同一成员。
    assert_eq!(models, ["model-a", "model-b", "model-a", "model-b"]);
}

/* —————————————— 配置默认值与序列化 —————————————— */

#[test]
fn settings_default_and_serde_roundtrip() {
    let defaults = DynamicRoutingSettings::default();
    assert!(defaults.is_default());
    assert_eq!(defaults.intent.timeout_ms, DEFAULT_INTENT_TIMEOUT_MS);
    assert_eq!(
        defaults.intent.max_prompt_chars,
        DEFAULT_INTENT_MAX_PROMPT_CHARS
    );

    let configured = DynamicRoutingSettings {
        enabled: true,
        rules: vec![
            rule(
                "r1",
                "long-context",
                DynamicRouteCondition::ContextTokensOver { min_tokens: 64_000 },
                "ds/deepseek-v4-pro",
            ),
            rule(
                "r2",
                "has-tools",
                DynamicRouteCondition::HasTools { min_tools: Some(2) },
                "group/coder",
            ),
            rule(
                "r3",
                "keyword",
                DynamicRouteCondition::KeywordMatch {
                    keywords: vec!["架构".into()],
                    case_sensitive: true,
                },
                "claude-opus-4",
            ),
        ],
        intent: IntentRouterConfig {
            enabled: true,
            classifier_model: "fast-classifier".into(),
            timeout_ms: 100, // 测试钳位下限
            max_prompt_chars: 99_999, // 测试钳位上限
            agents: vec!["codex".into()],
            routes: vec![IntentRouteEntry {
                intent: "deep_coding".into(),
                description: "Complex debugging or refactoring".into(),
                target_model: "claude-opus-4".into(),
            }],
        },
    };
    assert!(!configured.is_default());
    assert_eq!(configured.intent.effective_timeout_ms(), 500);
    assert_eq!(configured.intent.effective_max_prompt_chars(), 8_000);

    let encoded = serde_json::to_value(&configured).unwrap();
    assert_eq!(encoded["rules"][0]["condition"]["type"], "contextTokensOver");
    assert_eq!(encoded["rules"][0]["condition"]["minTokens"], 64_000);
    assert_eq!(encoded["rules"][1]["condition"]["type"], "hasTools");
    assert_eq!(encoded["rules"][1]["condition"]["minTools"], 2);
    assert_eq!(encoded["rules"][2]["condition"]["type"], "keywordMatch");
    assert_eq!(encoded["rules"][2]["condition"]["caseSensitive"], true);

    let decoded: DynamicRoutingSettings = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, configured);
}

/* —————————————— 四协议信号提取 —————————————— */

#[test]
fn extract_signals_responses_format() {
    let body = json!({
        "model": "gpt-5",
        "reasoning": { "effort": "high" },
        "tools": [
            { "type": "function", "name": "shell" },
            { "type": "function", "name": "read_file" }
        ],
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [
                    { "type": "input_text", "text": "a".repeat(800) },
                    { "type": "input_image", "image_url": format!("data:image/png;base64,{}", "A".repeat(40_000)) }
                ]
            },
            {
                "type": "reasoning",
                "encrypted_content": "B".repeat(40_000)
            },
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "帮我排查这个崩溃" }]
            }
        ]
    });

    let signals = RequestSignals::extract(&body, "/responses", "gpt-5");
    assert!(
        (200..400).contains(&signals.estimated_tokens),
        "图片 base64 与 encrypted_content 不计入估算：{}",
        signals.estimated_tokens
    );
    assert!(signals.thinking_enabled);
    assert_eq!(signals.tool_count, 2);
    assert!(signals.has_images);
    assert!(!signals.is_background);
    assert_eq!(signals.last_user_text, "帮我排查这个崩溃");

    // reasoning.effort = "none" 不算开启思考，除非 include 含 reasoning.encrypted_content
    let effort_none = json!({
        "reasoning": { "effort": "none" },
        "tool_choice": "none",
        "tools": [{ "type": "function", "name": "shell" }],
        "input": "hello"
    });
    let signals_none = RequestSignals::extract(&effort_none, "/responses", "gpt-5");
    assert!(!signals_none.thinking_enabled);
    assert_eq!(signals_none.tool_count, 0);
    assert_eq!(signals_none.last_user_text, "hello");

    let with_include = json!({
        "include": ["reasoning.encrypted_content"],
        "input": "hi"
    });
    assert!(RequestSignals::extract(&with_include, "/responses", "gpt-5").thinking_enabled);
}

#[test]
fn extract_signals_anthropic_format() {
    let body = json!({
        "model": "claude-sonnet-4",
        "thinking": { "type": "enabled", "budget_tokens": 8192 },
        "tools": [
            { "name": "bash", "input_schema": { "type": "object" } },
            { "name": "edit", "input_schema": { "type": "object" } },
            { "name": "read", "input_schema": { "type": "object" } }
        ],
        "messages": [
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": "请分析这张报错截图" },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AAAA" } }
                ]
            },
            {
                "role": "assistant",
                "content": [{ "type": "tool_use", "id": "tu_1", "name": "read", "input": {} }]
            },
            {
                "role": "user",
                "content": [{ "type": "tool_result", "tool_use_id": "tu_1", "content": "file contents" }]
            }
        ]
    });

    let signals = RequestSignals::extract(&body, "/messages", "claude-sonnet-4");
    assert!(signals.thinking_enabled);
    assert_eq!(signals.tool_count, 3);
    assert!(signals.has_images);
    assert!(!signals.is_background);
    // 跳过末尾纯 tool_result 用户回合，拿到真正的最后一条用户文本
    assert_eq!(signals.last_user_text, "请分析这张报错截图");

    // output_config.effort 也能识别思考；tool_choice = {type: "none"} 工具数归零
    let effort_body = json!({
        "model": "claude-opus-4",
        "output_config": { "effort": "high" },
        "tools": [{ "name": "bash", "input_schema": {} }],
        "tool_choice": { "type": "none" },
        "messages": [{ "role": "user", "content": "解释下所有权" }]
    });
    let signals_effort = RequestSignals::extract(&effort_body, "/messages", "claude-opus-4");
    assert!(signals_effort.thinking_enabled);
    assert_eq!(signals_effort.tool_count, 0);
}

#[test]
fn extract_signals_chat_completions_format() {
    let body = json!({
        "model": "deepseek-v4",
        "enable_thinking": true,
        "functions": [
            { "name": "search", "parameters": {} }
        ],
        "messages": [
            { "role": "system", "content": "You are a helpful coder." },
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": "看图写 SQL" },
                    { "type": "image_url", "image_url": { "url": "https://example.com/a.png" } }
                ]
            }
        ]
    });

    let signals = RequestSignals::extract(&body, "/chat/completions", "deepseek-v4");
    assert!(signals.thinking_enabled);
    assert_eq!(signals.tool_count, 1);
    assert!(signals.has_images);
    assert!(!signals.is_background);
    assert_eq!(signals.last_user_text, "看图写 SQL");

    let effort_chat = json!({
        "reasoning_effort": "medium",
        "messages": [{ "role": "user", "content": "hello" }]
    });
    assert!(RequestSignals::extract(&effort_chat, "/chat/completions", "o3").thinking_enabled);

    let effort_none = json!({
        "reasoning_effort": "none",
        "enable_thinking": false,
        "messages": [{ "role": "user", "content": "hello" }]
    });
    assert!(!RequestSignals::extract(&effort_none, "/chat/completions", "o3").thinking_enabled);
}

#[test]
fn extract_signals_gemini_format() {
    let body = json!({
        "generationConfig": {
            "thinkingConfig": {
                "thinkingBudget": 4096
            }
        },
        "tools": [
            {
                "functionDeclarations": [
                    { "name": "read_file", "description": "Read a file" },
                    { "name": "write_file", "description": "Write a file" }
                ]
            },
            {
                "googleSearch": {}
            }
        ],
        "contents": [
            {
                "role": "user",
                "parts": [
                    { "text": "帮我看看这张架构图" },
                    { "inlineData": { "mimeType": "image/jpeg", "data": "AAAA" } }
                ]
            },
            {
                "role": "model",
                "parts": [
                    { "text": "thinking...", "thought": true },
                    { "functionCall": { "name": "read_file", "args": {} } }
                ]
            },
            {
                "role": "user",
                "parts": [
                    { "functionResponse": { "name": "read_file", "response": { "output": "ok" } } }
                ]
            }
        ]
    });

    let signals = RequestSignals::extract(
        &body,
        "/v1beta/models/gemini-2.5-pro:generateContent",
        "gemini-2.5-pro",
    );
    assert!(signals.thinking_enabled);
    assert_eq!(signals.tool_count, 3); // 2 functionDeclarations + 1 googleSearch
    assert!(signals.has_images);
    assert!(!signals.is_background);
    assert_eq!(signals.last_user_text, "帮我看看这张架构图");

    // thinkingBudget == 0 关闭思考；toolConfig mode NONE 归零工具数
    let disabled = json!({
        "generation_config": {
            "thinking_config": { "thinking_budget": 0 }
        },
        "toolConfig": {
            "functionCallingConfig": { "mode": "NONE" }
        },
        "tools": [{ "functionDeclarations": [{ "name": "a" }] }],
        "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }]
    });
    let s2 = RequestSignals::extract(&disabled, "/v1beta/models/gemini:generateContent", "gemini");
    assert!(!s2.thinking_enabled);
    assert_eq!(s2.tool_count, 0);

    // thinkingLevel 开启思考
    let with_level = json!({
        "generationConfig": { "thinkingConfig": { "thinkingLevel": "high" } },
        "contents": [{ "parts": [{ "text": "solve this" }] }]
    });
    assert!(
        RequestSignals::extract(&with_level, "/v1beta/models/gemini:generateContent", "gemini")
            .thinking_enabled
    );
}

#[test]
fn extract_signals_background_tasks_and_websocket_continuation() {
    // 1. Codex 起名请求
    let title = json!({
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_text",
                "text": "You are a helpful assistant. You will be presented with a user prompt, and your job is to provide a short title for a task\nFix login"
            }]
        }]
    });
    assert!(RequestSignals::extract(&title, "/responses", "gpt-5").is_background);

    // 2. 内联压缩请求
    let inline_compact = json!({
        "input": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hello" }] },
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": COMPACTION_SUMMARY_INSTRUCTION }] }
        ]
    });
    assert!(RequestSignals::extract(&inline_compact, "/responses", "gpt-5").is_background);

    // 3. v2 远程压缩 & 旧版 /responses/compact 端点
    let v2_compact = json!({
        "input": [{ "type": "compaction_trigger" }]
    });
    assert!(RequestSignals::extract(&v2_compact, "/responses", "gpt-5").is_background);
    assert!(RequestSignals::extract(&json!({ "input": "x" }), "/responses/compact", "gpt-5").is_background);

    // 4. codex-auto-review 审批模型
    let normal_body = json!({ "input": "review command" });
    assert!(RequestSignals::extract(&normal_body, "/responses", "codex-auto-review").is_background);
    assert!(
        RequestSignals::extract(&normal_body, "/responses", "openai/codex-auto-review")
            .is_background
    );

    // 5. 极小 max_tokens 探活（无工具 -> 后台任务；带工具 -> 非后台任务）
    let probe = json!({
        "max_tokens": 1,
        "messages": [{ "role": "user", "content": "hi" }]
    });
    assert!(RequestSignals::extract(&probe, "/messages", "claude-sonnet-4").is_background);

    let probe_with_tools = json!({
        "max_tokens": 16,
        "tools": [{ "name": "bash", "input_schema": {} }],
        "messages": [{ "role": "user", "content": "hi" }]
    });
    assert!(!RequestSignals::extract(&probe_with_tools, "/messages", "claude-sonnet-4").is_background);

    // 6. Claude Code 单轮标题生成启发式（无工具 + 单轮）
    let claude_title = json!({
        "system": "Please write a 5-10 word title for the following conversation.",
        "messages": [{ "role": "user", "content": "Fix my webpack build error" }]
    });
    assert!(RequestSignals::extract(&claude_title, "/messages", "claude-haiku-4").is_background);

    // 多轮对话不应误判为后台标题任务
    let multi_turn = json!({
        "system": "Please write a 5-10 word title for the following conversation.",
        "messages": [
            { "role": "user", "content": "turn 1" },
            { "role": "assistant", "content": "ok" },
            { "role": "user", "content": "turn 2" }
        ]
    });
    assert!(!RequestSignals::extract(&multi_turn, "/messages", "claude-haiku-4").is_background);

    // 7. WebSocket 增量续接判定
    assert!(is_websocket_continuation(&json!({ "previous_response_id": "resp_123" })));
    assert!(!is_websocket_continuation(&json!({ "previous_response_id": "   " })));
    assert!(!is_websocket_continuation(&json!({ "input": "hi" })));
}

/* —————————————— 确定性规则评估 —————————————— */

#[test]
fn evaluate_rules_priority_filters_self_loop_and_keywords() {
    let signals = RequestSignals {
        estimated_tokens: 120_000,
        thinking_enabled: true,
        tool_count: 4,
        has_images: true,
        is_background: false,
        last_user_text: "请帮我 Refactor 这个 Rust 模块".into(),
    };

    // 总开关关闭时返回 None
    let disabled_settings = DynamicRoutingSettings {
        enabled: false,
        rules: vec![rule(
            "r1",
            "thinking",
            DynamicRouteCondition::ThinkingEnabled,
            "opus",
        )],
        intent: IntentRouterConfig::default(),
    };
    assert_eq!(
        evaluate_rules(&disabled_settings, "claude", "sonnet", &signals),
        None
    );

    // 组合测试：停用规则、Agent 过滤、source_models 通配符过滤、自环跳过、关键词大小写敏感与不敏感、优先级顺序
    let settings = DynamicRoutingSettings {
        enabled: true,
        rules: vec![
            // 被停用：跳过
            DynamicRouteRule {
                enabled: false,
                ..rule(
                    "disabled",
                    "disabled-rule",
                    DynamicRouteCondition::HasImages,
                    "vision-model",
                )
            },
            // Agent 不匹配：跳过
            DynamicRouteRule {
                agents: vec!["codex".into()],
                ..rule(
                    "wrong-agent",
                    "codex-only",
                    DynamicRouteCondition::ThinkingEnabled,
                    "codex-think",
                )
            },
            // source_models 不匹配：跳过
            DynamicRouteRule {
                source_models: vec!["gpt-*".into()],
                ..rule(
                    "wrong-source",
                    "gpt-only",
                    DynamicRouteCondition::HasTools { min_tools: Some(2) },
                    "gpt-coder",
                )
            },
            // 自环（target == source）：跳过
            rule(
                "self-loop",
                "same-target",
                DynamicRouteCondition::ContextTokensOver {
                    min_tokens: 100_000,
                },
                "claude-sonnet-4",
            ),
            // 区分大小写的关键词不命中（"refactor" != "Refactor"）：跳过
            rule(
                "kw-sensitive-miss",
                "kw-case-sensitive",
                DynamicRouteCondition::KeywordMatch {
                    keywords: vec!["refactor".into()],
                    case_sensitive: true,
                },
                "wrong-model",
            ),
            // 通配符 source_models + 不区分大小写关键词命中：第一条生效！
            DynamicRouteRule {
                agents: vec!["CLAUDE".into()],
                source_models: vec!["claude-*".into()],
                ..rule(
                    "kw-hit",
                    "refactor-to-opus",
                    DynamicRouteCondition::KeywordMatch {
                        keywords: vec!["refactor".into()],
                        case_sensitive: false,
                    },
                    "anthropic/claude-opus-4",
                )
            },
            // 更靠后的命中规则：被优先级挡住
            rule(
                "later-rule",
                "vision-fallback",
                DynamicRouteCondition::HasImages,
                "vision-model",
            ),
        ],
        intent: IntentRouterConfig::default(),
    };

    let matched = evaluate_rules(&settings, "claude", "claude-sonnet-4[1M]", &signals)
        .expect("应命中第 6 条规则");
    assert_eq!(
        matched,
        DynamicRouteMatch {
            target_model: "anthropic/claude-opus-4".into(),
            reason: "dynamic_rule:refactor-to-opus".into(),
            rule_id: Some("kw-hit".into()),
            rule_name: "refactor-to-opus".into(),
            via_intent: false,
        }
    );

    // 验证 HasTools 阈值边界
    let tools_settings = DynamicRoutingSettings {
        enabled: true,
        rules: vec![
            rule(
                "need-5",
                "many-tools",
                DynamicRouteCondition::HasTools { min_tools: Some(5) },
                "too-high",
            ),
            rule(
                "need-default",
                "any-tools",
                DynamicRouteCondition::HasTools { min_tools: None },
                "tool-model",
            ),
        ],
        intent: IntentRouterConfig::default(),
    };
    let tool_match = evaluate_rules(&tools_settings, "claude", "sonnet", &signals).unwrap();
    assert_eq!(tool_match.target_model, "tool-model");
}

/* —————————————— 意图分类 Prompt 构造与标签解析 —————————————— */

#[test]
fn build_classifier_body_truncates_utf8_cleanly() {
    let cfg = IntentRouterConfig {
        enabled: true,
        classifier_model: "fast-mini".into(),
        max_prompt_chars: 200,
        routes: vec![
            IntentRouteEntry {
                intent: "simple_qa".into(),
                description: "Short factual question".into(),
                target_model: "flash".into(),
            },
            IntentRouteEntry {
                intent: "deep_coding".into(),
                description: "Complex engineering task".into(),
                target_model: "pro".into(),
            },
        ],
        ..IntentRouterConfig::default()
    };
    // 300 个多字节中文字符，验证截断到 200 字符且不 panic
    let long_chinese = "你好世界".repeat(75);
    let body = build_intent_classifier_body(&cfg, &long_chinese);
    assert_eq!(body["model"], "fast-mini");
    assert_eq!(body["max_output_tokens"], 32);
    assert_eq!(body["stream"], false);
    assert!(
        body["instructions"]
            .as_str()
            .unwrap()
            .contains("- deep_coding: Complex engineering task")
    );
    let sent_text = body["input"][0]["content"][0]["text"].as_str().unwrap();
    assert_eq!(sent_text.chars().count(), 200);
}

#[test]
fn parse_intent_label_handles_edge_cases() {
    let routes = vec![
        IntentRouteEntry {
            intent: "simple_qa".into(),
            description: "Quick Q&A".into(),
            target_model: "flash".into(),
        },
        IntentRouteEntry {
            intent: "deep_coding".into(),
            description: "Deep coding".into(),
            target_model: "opus".into(),
        },
        IntentRouteEntry {
            intent: "translation".into(),
            description: "Translation".into(),
            target_model: "translator".into(),
        },
    ];

    assert_eq!(
        parse_intent_label("simple_qa", &routes).map(|e| e.intent.as_str()),
        Some("simple_qa")
    );
    assert_eq!(
        parse_intent_label("  DEEP_CODING  ", &routes).map(|e| e.intent.as_str()),
        Some("deep_coding")
    );
    assert_eq!(
        parse_intent_label("`deep_coding`", &routes).map(|e| e.intent.as_str()),
        Some("deep_coding")
    );
    assert_eq!(
        parse_intent_label("simple_qa.", &routes).map(|e| e.intent.as_str()),
        Some("simple_qa")
    );
    assert_eq!(
        parse_intent_label("```\ntranslation\n```", &routes).map(|e| e.intent.as_str()),
        Some("translation")
    );
    assert_eq!(
        parse_intent_label("deep_coding\nBecause this asks to refactor.", &routes)
            .map(|e| e.intent.as_str()),
        Some("deep_coding")
    );
    assert_eq!(
        parse_intent_label("intent: `translation`", &routes).map(|e| e.intent.as_str()),
        Some("translation")
    );

    // default / 未知 / 空白 均返回 None
    assert_eq!(parse_intent_label("default", &routes), None);
    assert_eq!(parse_intent_label("`Default.`", &routes), None);
    assert_eq!(parse_intent_label("unknown_category", &routes), None);
    assert_eq!(parse_intent_label("   ", &routes), None);
}

/* —————————————— 意图分类端到端测试（wiremock） —————————————— */

#[tokio::test]
async fn classify_intent_succeeds_with_responses_and_chat_upstreams() {
    // 1. Responses 协议分类器上游
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "resp_cls_1",
            "object": "response",
            "status": "completed",
            "model": "dyn-cls-fast",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "`deep_coding`." }]
            }]
        })))
        .mount(&server)
        .await;

    let provider = test_provider(
        "dyn-route-intent-ok",
        &format!("{}/v1", server.uri()),
        "dyn-cls-fast",
        RelayProtocol::Responses,
    );
    let gateway = test_gateway("codex", provider, "dyn-cls-fast");
    let routing = DynamicRoutingSettings {
        enabled: true,
        rules: Vec::new(),
        intent: IntentRouterConfig {
            enabled: true,
            classifier_model: "dyn-cls-fast".into(),
            timeout_ms: 2_500,
            max_prompt_chars: 1_500,
            agents: vec!["codex".into()],
            routes: vec![IntentRouteEntry {
                intent: "deep_coding".into(),
                description: "Complex code debugging".into(),
                target_model: "strong-coder".into(),
            }],
        },
    };
    let signals = RequestSignals {
        last_user_text: "请帮我重构这个异步状态机并修复死锁".into(),
        ..RequestSignals::default()
    };

    let matched = classify_intent(
        &BackendSettings::default(),
        &gateway,
        &routing,
        "codex",
        "default-model",
        &signals,
    )
    .await
    .expect("分类成功应返回路由命中");
    assert_eq!(
        matched,
        DynamicRouteMatch {
            target_model: "strong-coder".into(),
            reason: "dynamic_intent:deep_coding".into(),
            rule_id: None,
            rule_name: "deep_coding".into(),
            via_intent: true,
        }
    );

    // 自环防护：如果命中的 target_model 与 source_model 相同，应返回 None
    let self_loop = classify_intent(
        &BackendSettings::default(),
        &gateway,
        &routing,
        "codex",
        "strong-coder",
        &signals,
    )
    .await;
    assert_eq!(self_loop, None);

    // 2. Chat Completions 协议分类器上游
    let chat_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl_cls_1",
            "object": "chat.completion",
            "model": "dyn-cls-chat",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "simple_qa" },
                "finish_reason": "stop"
            }]
        })))
        .mount(&chat_server)
        .await;

    let chat_provider = test_provider(
        "dyn-route-intent-chat",
        &format!("{}/v1", chat_server.uri()),
        "dyn-cls-chat",
        RelayProtocol::ChatCompletions,
    );
    let chat_gateway = test_gateway("claude", chat_provider, "dyn-cls-chat");
    let chat_routing = DynamicRoutingSettings {
        enabled: true,
        rules: Vec::new(),
        intent: IntentRouterConfig {
            enabled: true,
            classifier_model: "dyn-cls-chat".into(),
            timeout_ms: 2_500,
            max_prompt_chars: 1_500,
            agents: Vec::new(),
            routes: vec![IntentRouteEntry {
                intent: "simple_qa".into(),
                description: "Simple question".into(),
                target_model: "cheap-flash".into(),
            }],
        },
    };
    let chat_match = classify_intent(
        &BackendSettings::default(),
        &chat_gateway,
        &chat_routing,
        "claude",
        "claude-opus-4",
        &RequestSignals {
            last_user_text: "HTTP 418 是什么意思？".into(),
            ..RequestSignals::default()
        },
    )
    .await
    .expect("Chat 上游分类器应正确解析");
    assert_eq!(chat_match.target_model, "cheap-flash");
    assert_eq!(chat_match.reason, "dynamic_intent:simple_qa");
    assert!(chat_match.via_intent);
}

#[tokio::test]
async fn classify_intent_falls_back_gracefully_on_timeout_and_skips_background() {
    let slow_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(1_500))
                .set_body_json(json!({
                    "id": "resp_slow",
                    "object": "response",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": "deep_coding" }]
                    }]
                })),
        )
        .mount(&slow_server)
        .await;

    let provider = test_provider(
        "dyn-route-intent-timeout",
        &format!("{}/v1", slow_server.uri()),
        "dyn-cls-slow",
        RelayProtocol::Responses,
    );
    let gateway = test_gateway("codex", provider, "dyn-cls-slow");
    let routing = DynamicRoutingSettings {
        enabled: true,
        rules: Vec::new(),
        intent: IntentRouterConfig {
            enabled: true,
            classifier_model: "dyn-cls-slow".into(),
            timeout_ms: 500,
            max_prompt_chars: 1_500,
            agents: vec!["codex".into()],
            routes: vec![IntentRouteEntry {
                intent: "deep_coding".into(),
                description: "Complex code debugging".into(),
                target_model: "strong-coder".into(),
            }],
        },
    };

    // 后台任务应直接跳过，不请求分类器上游
    let bg_result = classify_intent(
        &BackendSettings::default(),
        &gateway,
        &routing,
        "codex",
        "default-model",
        &RequestSignals {
            is_background: true,
            last_user_text: "generate a short title".into(),
            ..RequestSignals::default()
        },
    )
    .await;
    assert_eq!(bg_result, None);
    assert!(
        slow_server.received_requests().await.unwrap().is_empty(),
        "后台任务不应触发分类器请求"
    );

    // Agent 不在过滤名单里应直接跳过
    let wrong_agent = classify_intent(
        &BackendSettings::default(),
        &gateway,
        &routing,
        "claude",
        "default-model",
        &RequestSignals {
            last_user_text: "写个排序算法".into(),
            ..RequestSignals::default()
        },
    )
    .await;
    assert_eq!(wrong_agent, None);
    assert!(slow_server.received_requests().await.unwrap().is_empty());

    // 正常请求但上游超时 -> 静默返回 None，不阻断主请求
    let timed_out = classify_intent(
        &BackendSettings::default(),
        &gateway,
        &routing,
        "codex",
        "default-model",
        &RequestSignals {
            last_user_text: "请帮我排查这个并发竞态条件".into(),
            ..RequestSignals::default()
        },
    )
    .await;
    assert_eq!(timed_out, None);
}
