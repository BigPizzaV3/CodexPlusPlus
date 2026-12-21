//! 共享供应商的「测试」：按这家供应商的协议、代理和 Key 发一条很短的请求，
//! 报出成功 / 失败、状态码、耗时、回复和排查分类；测试请求不碰 Key 池的冷却、
//! 限速名额、会话固定和测速。
//!
//! Key 池状态是进程内全局的：每个用例用自己的供应商名，id 不和别的测试撞。

use std::time::{Duration, Instant};

use codex_plus_core::gateway::apply::{ProviderInput, create_provider, set_provider_limits};
use codex_plus_core::gateway::key_pool::{self, KeyLimitState, KeyRef};
use codex_plus_core::gateway::probe::{
    ProbeOptions, probe_provider, probe_provider_with_timeout, probe_reasoning_levels, probe_with_options,
};
use codex_plus_core::gateway::speed;
use codex_plus_core::gateway::store::{GatewaySettings, GatewayStore, KeyRotationMode};
use codex_plus_core::settings::{BackendSettings, RelayProtocol};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const KEY_A: &str = "sk-alpha-0123456789abcdefghij-AAAA";
const KEY_B: &str = "sk-bravo-0123456789abcdefghij-BBBB";

/// 模拟上游收到的一条请求。
#[derive(Debug)]
struct Seen {
    request_line: String,
    head: String,
    body: Value,
}

impl Seen {
    fn header(&self, name: &str) -> Option<String> {
        self.head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    }
}

struct Reply {
    status: u16,
    content_type: &'static str,
    body: String,
}

fn reply(status: u16, content_type: &'static str, body: impl Into<String>) -> Reply {
    Reply {
        status,
        content_type,
        body: body.into(),
    }
}

/// 本地模拟上游：按顺序给每个连接回一条答复，收下请求后关掉连接。
async fn serve(listener: tokio::net::TcpListener, replies: Vec<Reply>) -> Vec<Seen> {
    let mut seen = Vec::new();
    for reply in replies {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = Vec::new();
        let mut chunk = [0; 4096];
        let (end, length) = loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "请求没读完连接就断了");
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                break (end + 4, length);
            }
        };
        while buffer.len() < end + length {
            let read = stream.read(&mut chunk).await.unwrap();
            buffer.extend_from_slice(&chunk[..read]);
        }
        let head = String::from_utf8_lossy(&buffer[..end]).to_string();
        seen.push(Seen {
            request_line: head.lines().next().unwrap_or_default().to_string(),
            body: serde_json::from_slice(&buffer[end..end + length]).unwrap_or(Value::Null),
            head,
        });
        let response = format!(
            "HTTP/1.1 {} X\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            reply.status,
            reply.content_type,
            reply.body.len(),
            reply.body
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        let _ = stream.shutdown().await;
    }
    seen
}

fn chat_stream(text: &str) -> String {
    let chunk = json!({ "choices": [{ "index": 0, "delta": { "content": text } }] });
    let stop = json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] });
    format!("data: {chunk}\n\ndata: {stop}\n\ndata: [DONE]\n\n")
}

fn input(name: &str, base_url: String, protocol: RelayProtocol, keys: &[&str]) -> ProviderInput {
    ProviderInput {
        name: name.into(),
        base_url,
        protocol,
        keys: keys.iter().map(|key| key.to_string()).collect(),
        model: "probe-default".into(),
        model_list: "probe-default\nprobe-other".into(),
        // 本机模拟上游：直连，不受系统代理影响。
        proxy: Some("direct".into()),
        ..ProviderInput::default()
    }
}

fn setup(input: ProviderInput) -> (tempfile::TempDir, GatewayStore, String) {
    let temp = tempfile::tempdir().unwrap();
    let store = GatewayStore::at(temp.path().join("gateway.json"));
    let (_, id) = create_provider(&store, &input, "custom", None).unwrap();
    (temp, store, id)
}

async fn listen() -> (tokio::net::TcpListener, String) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    (listener, base)
}

fn gateway(store: &GatewayStore) -> GatewaySettings {
    store.load().unwrap()
}

/// Key 池里这家供应商没有任何冷却 / 停用 / 熔断记录。
fn assert_pool_untouched(relay_id: &str) {
    let snapshot = key_pool::snapshot(Instant::now());
    assert!(
        snapshot.keys.iter().all(|key| key.relay_id != relay_id),
        "测试请求不该记 Key 的失败：{:?}",
        snapshot.keys
    );
    assert!(
        snapshot
            .providers
            .iter()
            .all(|item| item.relay_id != relay_id),
        "测试请求不该计入熔断：{:?}",
        snapshot.providers
    );
    assert!(
        speed::snapshot()
            .iter()
            .all(|view| view.relay_id != relay_id)
            && speed::rank(relay_id, "probe-default").is_none(),
        "测试请求不该计入测速"
    );
}

#[tokio::test]
async fn success_reports_reply_and_timings_without_touching_routing_state() {
    let (listener, base) = listen().await;
    let (_temp, store, id) = setup(input(
        "Probe Ok",
        base,
        RelayProtocol::ChatCompletions,
        &[KEY_A, KEY_B],
    ));
    // 每个 Key 每分钟只许 1 次：测试请求不该占掉这个名额。
    set_provider_limits(&store, &id, Some(1), None).unwrap();
    let upstream = tokio::spawn(serve(
        listener,
        vec![reply(200, "text/event-stream", chat_stream("OK"))],
    ));

    let result = probe_provider(&BackendSettings::default(), &gateway(&store), &id, "", None)
        .await
        .unwrap();
    assert!(result.ok, "{result:?}");
    assert_eq!(result.http_status, Some(200));
    assert_eq!(result.wire_api, "chat");
    assert_eq!(result.model, "probe-default", "没选模型时用默认模型");
    assert_eq!(result.reply, "OK");
    assert!(result.error.is_empty() && result.category.is_empty());
    let first = result.first_token_ms.expect("收到了首字");
    assert!(first <= result.total_ms, "{result:?}");
    // 没指定 Key：用当前选中的 Key（第一个），结果里只有标识和末 4 位。
    assert_eq!(result.key_id, "key-1");
    assert_eq!(result.key_tail, "AAAA");
    let json = serde_json::to_string(&result).unwrap();
    assert!(!json.contains(KEY_A) && !json.contains(KEY_B), "{json}");

    let seen = upstream.await.unwrap();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0]
            .request_line
            .starts_with("POST /v1/chat/completions "),
        "按供应商协议转换成 Chat：{}",
        seen[0].request_line
    );
    assert_eq!(
        seen[0].header("authorization").as_deref(),
        Some(format!("Bearer {KEY_A}").as_str())
    );
    assert_eq!(seen[0].body["model"], "probe-default");
    assert_eq!(seen[0].body["stream"], true);
    let max_tokens = seen[0].body["max_tokens"]
        .as_u64()
        .or_else(|| seen[0].body["max_completion_tokens"].as_u64())
        .expect("带了输出上限");
    assert!(max_tokens <= 64, "输出上限要很小：{max_tokens}");

    assert_pool_untouched(&id);
    let key = KeyRef {
        relay_id: id.clone(),
        key_id: "key-1".into(),
        purpose: Default::default(),
        fingerprint: key_pool::fingerprint(KEY_A),
    };
    let limits = gateway(&store).provider(&id).unwrap().key_limits();
    assert_eq!(
        key_pool::limit_state(&key, limits, Instant::now()),
        KeyLimitState::Free,
        "测试请求不占 RPM 名额"
    );
}

#[tokio::test]
async fn successful_probe_reports_only_the_tested_key_and_model_cooldown() {
    let (listener, base) = listen().await;
    let (_temp, store, id) = setup(input(
        "Gemini Probe Cooldown", base, RelayProtocol::ChatCompletions, &[KEY_A, KEY_B],
    ));
    let gateway = gateway(&store);
    let keys = key_pool::expand_keys(&gateway.provider(&id).unwrap().relay);
    let key = &keys.iter().find(|item| item.key.key_id == "key-2").unwrap().key;
    key_pool::record_failure(key, "probe-default",
        &key_pool::FailureClass::RateLimited { retry_after: Some(Duration::from_secs(90)) },
        Instant::now());
    let upstream = tokio::spawn(serve(listener, (0..3)
        .map(|_| reply(200, "text/event-stream", chat_stream("OK"))).collect()));
    for (key_id, model, cooling) in [
        ("key-2", "probe-default", true),
        ("key-1", "probe-default", false),
        ("key-2", "probe-other", false),
    ] {
        let result = probe_provider(&BackendSettings::default(), &gateway, &id, model, Some(key_id))
            .await.unwrap();
        assert!(result.ok);
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["cooldownSeconds"].as_u64().is_some_and(|secs| secs > 0), cooling);
    }
    assert_eq!(upstream.await.unwrap().len(), 3);
    assert!(key_pool::cooling_remaining(key, "probe-default", Instant::now()).is_some());
    key_pool::reset(&id);
}

#[tokio::test]
async fn explicit_gemini_retest_only_recovers_the_tested_rate_limit_after_a_complete_reply() {
    let (listener, base) = listen().await;
    let (_temp, store, id) = setup(input(
        "Gemini Rate Recovery", base, RelayProtocol::Gemini, &[KEY_A, KEY_B],
    ));
    let gateway = gateway(&store);
    let keys = key_pool::expand_keys(&gateway.provider(&id).unwrap().relay);
    let wait = key_pool::FailureClass::RateLimited { retry_after: Some(Duration::from_secs(90)) };
    for candidate in &keys {
        for model in ["probe-default", "probe-other"] {
            key_pool::record_failure(&candidate.key, model, &wait, Instant::now());
        }
    }
    let chunk = |finish: &str| {
        let candidate = json!({"content":{"parts":[{"text":"OK"}]},"finishReason":finish});
        reply(200, "text/event-stream", format!("data: {}\n\n", json!({"candidates":[candidate]})))
    };
    let upstream = tokio::spawn(serve(listener, vec![
        chunk("STOP"), chunk("MAX_TOKENS"), chunk("STOP"),
    ]));
    for (recover, expected) in [(false, false), (true, false), (true, true)] {
        let result = probe_with_options(
            &BackendSettings::default(), &gateway, &id, "probe-default",
            ProbeOptions { key_id: Some("key-2"), recover_rate_limit: recover, ..Default::default() },
            Duration::from_secs(5),
        ).await.unwrap();
        assert!(result.ok, "{}", result.error);
        assert_eq!(result.rate_limit_recovered, expected);
        assert_eq!(result.can_recover_rate_limit, !recover);
        assert_eq!(result.cooldown_seconds.is_none(), expected);
    }
    for candidate in &keys {
        let cooling = |model| key_pool::cooling_remaining(&candidate.key, model, Instant::now()).is_some();
        assert_eq!(cooling("probe-default"), candidate.key.key_id != "key-2");
        assert!(cooling("probe-other"));
    }
    assert_eq!(upstream.await.unwrap().len(), 3);
    key_pool::reset(&id);
}

#[tokio::test]
async fn direct_catalog_uses_the_one_off_key_after_balance_denial() {
    use codex_plus_core::model_catalog::fetch_relay_profile_model_ids;
    let (listener, base) = listen().await;
    let (_temp, store, id) = setup(input(
        "Direct Catalog Key", base, RelayProtocol::Responses, &[KEY_A, KEY_B],
    ));
    let original = gateway(&store).provider(&id).unwrap().relay.clone();
    let upstream = tokio::spawn(serve(listener, vec![
        reply(403, "application/json", r#"{"error":{"message":"Insufficient account balance"}}"#),
        reply(200, "application/json", r#"{"data":[{"id":"direct-model"}]}"#),
    ]));
    let error = fetch_relay_profile_model_ids(&original).await.unwrap_err().to_string();
    assert!(error.contains("403") && error.contains("余额"), "{error}");
    let alternate = original.api_keys[1].clone();
    let mut lookup = original.clone();
    lookup.active_api_key_id = alternate.id.clone();
    lookup.api_key = alternate.api_key.clone();
    lookup.api_keys = vec![alternate];
    let (models, _) = fetch_relay_profile_model_ids(&lookup).await.unwrap();
    assert_eq!(models, ["direct-model"]);
    let requests = upstream.await.unwrap();
    assert_eq!(requests.len(), 2);
    for (req, key) in requests.iter().zip([KEY_A, KEY_B]) {
        assert!(req.request_line.starts_with("GET /v1/models "));
        assert!(req.header("authorization").is_some_and(|h| h == format!("Bearer {key}")));
    }
    assert_eq!(original.api_keys.len(), 2);
    assert_eq!(original.selected_api_key().unwrap().api_key, KEY_A);
}

#[tokio::test]
async fn catalog_can_retry_with_a_saved_key_without_modifying_the_active_key_or_models() {
    use codex_plus_core::gateway::model_sync::{catalog_relay, preview_provider_models_with_key};
    let (listener, base) = listen().await;
    let (_temp, store, id) = setup(input(
        "Catalog Scoped Key", base, RelayProtocol::Responses, &[KEY_A, KEY_B],
    ));
    let before = gateway(&store).provider(&id).unwrap().relay.clone();
    let upstream = tokio::spawn(serve(listener, vec![
        reply(403, "application/json", r#"{"error":{"message":"Insufficient account balance"}}"#),
        reply(200, "application/json", r#"{"data":[{"id":"working-model"}]}"#),
    ]));
    assert!(catalog_relay(&store, &id, Some("removed-key")).is_err());
    let error = preview_provider_models_with_key(&store, &id, None).await.unwrap_err().to_string();
    assert!(error.contains("403") && error.contains("余额"), "{error}");
    assert!(!error.contains(KEY_A) && !error.contains(KEY_B));
    let preview = preview_provider_models_with_key(&store, &id, Some("key-2")).await.unwrap();
    assert_eq!(preview.upstream, ["working-model"]);
    let seen = upstream.await.unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].header("authorization").is_some_and(|h| h == format!("Bearer {KEY_A}")));
    assert!(seen[1].header("authorization").is_some_and(|h| h == format!("Bearer {KEY_B}")));
    let after = gateway(&store).provider(&id).unwrap().relay.clone();
    assert_eq!(before.active_api_key_id, after.active_api_key_id);
    assert_eq!(before.model_list, after.model_list);
}

#[tokio::test]
async fn auth_failure_uses_only_the_chosen_key_and_names_it() {
    let (listener, base) = listen().await;
    let (_temp, store, id) = setup(input(
        "Probe Auth",
        base,
        RelayProtocol::ChatCompletions,
        &[KEY_A, KEY_B],
    ));
    // 有个会话固定在第一个 Key 上：测试第二个 Key 失败后，固定不变、第二个 Key 也不被停用。
    let first_key = KeyRef {
        relay_id: id.clone(),
        key_id: "key-1".into(),
        purpose: Default::default(),
        fingerprint: key_pool::fingerprint(KEY_A),
    };
    key_pool::record_success(&first_key, "", Some("probe-conversation"));
    let upstream = tokio::spawn(serve(
        listener,
        vec![reply(
            401,
            "application/json",
            r#"{"error":{"message":"Incorrect API key provided: sk-bra****BBBB","code":"invalid_api_key"}}"#,
        )],
    ));

    let result = probe_provider(
        &BackendSettings::default(),
        &gateway(&store),
        &id,
        "probe-other",
        Some("key-2"),
    )
    .await
    .unwrap();
    assert!(!result.ok);
    assert_eq!(result.category, "auth");
    assert_eq!(result.http_status, Some(401));
    assert_eq!(result.model, "probe-other");
    assert!(result.error.contains("Incorrect API key"), "{result:?}");
    assert_eq!(result.key_id, "key-2");
    assert_eq!(result.key_tail, "BBBB");
    let saved_name = gateway(&store).provider(&id).unwrap().relay.api_keys[1]
        .name
        .clone();
    assert_eq!(result.key_name, saved_name, "多个 Key 时带上名称");

    let seen = upstream.await.unwrap();
    assert_eq!(seen.len(), 1, "失败不换 Key 重试");
    assert_eq!(
        seen[0].header("authorization").as_deref(),
        Some(format!("Bearer {KEY_B}").as_str()),
        "只用指定的 Key"
    );
    assert_eq!(seen[0].body["model"], "probe-other");

    assert_pool_untouched(&id);
    let relay = gateway(&store).provider(&id).unwrap().relay.clone();
    let (keys, _) = key_pool::order_keys_with(
        &relay,
        KeyRotationMode::Sticky,
        Some("probe-conversation"),
        Instant::now(),
        false,
    );
    assert_eq!(keys.len(), 2, "第二个 Key 没被停用");
    assert_eq!(keys[0].key.key_id, "key-1", "会话固定不变");

    // 不在了的 Key：没法测，直接报错，不发请求。
    let error = probe_provider(
        &BackendSettings::default(),
        &gateway(&store),
        &id,
        "",
        Some("key-9"),
    )
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("不在了"), "{error:#}");
}

#[tokio::test]
async fn not_found_and_rate_limit_are_classified_without_cooling_the_key() {
    let (listener, base) = listen().await;
    let (_temp, store, id) = setup(input(
        "Probe Classify",
        base,
        RelayProtocol::ChatCompletions,
        &[KEY_A],
    ));
    let upstream = tokio::spawn(serve(
        listener,
        vec![
            reply(
                404,
                "application/json",
                r#"{"error":{"message":"not here"}}"#,
            ),
            reply(
                400,
                "application/json",
                r#"{"error":{"message":"The model `nope` does not exist","code":"model_not_found"}}"#,
            ),
            reply(
                429,
                "application/json",
                r#"{"error":{"message":"Rate limit reached, slow down"}}"#,
            ),
            reply(
                429,
                "application/json",
                r#"{"error":{"message":"You exceeded your current quota","code":"insufficient_quota"}}"#,
            ),
        ],
    ));
    let settings = BackendSettings::default();
    let mut categories = Vec::new();
    for _ in 0..4 {
        let result = probe_provider(&settings, &gateway(&store), &id, "nope", None)
            .await
            .unwrap();
        assert!(!result.ok);
        categories.push((result.http_status, result.category));
    }
    assert_eq!(
        categories,
        vec![
            (Some(404), "not_found".to_string()),
            (Some(400), "not_found".to_string()),
            (Some(429), "rate_limited".to_string()),
            (Some(429), "quota".to_string()),
        ]
    );
    assert_eq!(upstream.await.unwrap().len(), 4);
    assert_pool_untouched(&id);
}

#[tokio::test]
async fn anthropic_provider_is_converted_like_gateway_requests() {
    let (listener, base) = listen().await;
    let (_temp, store, id) = setup(input(
        "Probe Anthropic",
        base,
        RelayProtocol::AnthropicMessages,
        &[KEY_A],
    ));
    let events = [
        json!({ "type": "message_start", "message": { "id": "m", "type": "message", "role": "assistant", "content": [], "model": "probe-default", "usage": { "input_tokens": 3, "output_tokens": 0 } } }),
        json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "OK" } }),
        json!({ "type": "content_block_stop", "index": 0 }),
        json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "output_tokens": 1 } }),
        json!({ "type": "message_stop" }),
    ];
    let body: String = events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect();
    let upstream = tokio::spawn(serve(listener, vec![reply(200, "text/event-stream", body)]));
    let result = probe_provider(&BackendSettings::default(), &gateway(&store), &id, "", None)
        .await
        .unwrap();
    assert!(result.ok, "{result:?}");
    assert_eq!(result.wire_api, "anthropic");
    assert_eq!(result.reply, "OK");
    let seen = upstream.await.unwrap();
    assert!(
        seen[0].request_line.starts_with("POST /v1/messages "),
        "{}",
        seen[0].request_line
    );
    assert_eq!(seen[0].header("x-api-key").as_deref(), Some(KEY_A));
    assert!(seen[0].body["max_tokens"].as_u64().unwrap() <= 64);
    assert_pool_untouched(&id);
}

#[tokio::test]
async fn responses_upstream_answering_plain_json_is_read_too() {
    let (listener, base) = listen().await;
    let (_temp, store, id) = setup(input(
        "Probe Responses",
        base,
        RelayProtocol::Responses,
        &[KEY_A],
    ));
    let body = json!({
        "id": "resp_1", "object": "response", "status": "completed", "model": "probe-default",
        "output": [{ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "OK" }] }]
    });
    let upstream = tokio::spawn(serve(
        listener,
        vec![reply(200, "application/json", body.to_string())],
    ));
    let result = probe_provider(&BackendSettings::default(), &gateway(&store), &id, "", None)
        .await
        .unwrap();
    assert!(result.ok, "{result:?}");
    assert_eq!(result.wire_api, "responses");
    assert_eq!(result.reply, "OK");
    assert!(result.first_token_ms.is_some());
    let seen = upstream.await.unwrap();
    assert!(seen[0].request_line.starts_with("POST /v1/responses "));
    assert!(seen[0].body["max_output_tokens"].as_u64().unwrap() <= 64);
}

#[tokio::test]
async fn requests_go_through_the_providers_own_proxy() {
    // 本地「代理」直接扮演上游：收到绝对地址的请求行，说明请求确实交给了供应商代理。
    let (proxy, proxy_base) = listen().await;
    let proxy_url = proxy_base.trim_end_matches("/v1").to_string();
    let mut provider = input(
        "Probe Proxy",
        "http://pooltest-upstream.invalid/v1".into(),
        RelayProtocol::ChatCompletions,
        &[KEY_A],
    );
    provider.proxy = Some(proxy_url);
    let (_temp, store, id) = setup(provider);
    let upstream = tokio::spawn(serve(
        proxy,
        vec![reply(200, "text/event-stream", chat_stream("走代理"))],
    ));
    let result = probe_provider(&BackendSettings::default(), &gateway(&store), &id, "", None)
        .await
        .unwrap();
    assert!(result.ok, "{result:?}");
    assert_eq!(result.reply, "走代理");
    let seen = tokio::time::timeout(Duration::from_secs(5), upstream)
        .await
        .expect("请求没有经过供应商代理")
        .unwrap();
    assert!(
        seen[0]
            .request_line
            .starts_with("POST http://pooltest-upstream.invalid/v1/chat/completions "),
        "{}",
        seen[0].request_line
    );
}

#[tokio::test]
async fn first_official_probe_and_catalog_negotiate_one_version_despite_an_old_native_cache() {
    use base64::Engine;
    use codex_plus_core::gateway::apply;
    use codex_plus_core::settings::{RelayMode, RelayProfile};

    let _isolated = super::common::IsolatedTestState::new();
    struct Environment(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for Environment {
        fn drop(&mut self) {
            for (name, value) in &self.0 {
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }
    for cached_version in ["0.124.0", "0.170.2"] {
        let temp = tempfile::tempdir().unwrap();
        let (listener, base) = listen().await;
        let _environment = Environment(
            ["CODEX_HOME", "CODEX_PLUS_STATE_DIR", "CODEX_PLUS_OFFICIAL_BASE_URL"]
                .into_iter().map(|name| (name, std::env::var_os(name))).collect(),
        );
        unsafe {
            std::env::set_var("CODEX_HOME", temp.path());
            std::env::set_var("CODEX_PLUS_STATE_DIR", temp.path().join(".codex-session-delete"));
            std::env::set_var("CODEX_PLUS_OFFICIAL_BASE_URL", &base);
        }
        let cache = json!({"client_version": cached_version, "models": []}).to_string();
        std::fs::write(temp.path().join("models_cache.json"), &cache).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            json!({"exp": now + 3600, "iss": "https://auth.openai.com", "sub": "probe-version"})
                .to_string(),
        );
        let relay = RelayProfile {
            id: "probe-official-version".into(),
            name: "Official version fixture".into(),
            relay_mode: RelayMode::Official,
            protocol: RelayProtocol::Responses,
            model: "gpt-6.1-sol".into(),
            model_list: "gpt-6.1-sol".into(),
            gateway_proxy: Some("direct".into()),
            auth_contents: json!({"auth_mode": "chatgpt", "codex_plus_gateway": true, "tokens": {
                "access_token": format!("header.{claims}.signature"),
                "id_token": format!("header.{claims}.signature"),
                "refresh_token": "synthetic-refresh", "account_id": "synthetic-workspace"
            }}).to_string(),
            ..RelayProfile::default()
        };
        let store = GatewayStore::default();
        let (mut gateway, id) = apply::add_provider(&store, relay, "login:chatgpt", None).unwrap();
        gateway.providers[0].proxy = "direct".into();
        store.save(&gateway).unwrap();
        let mut relay = gateway.provider(&id).unwrap().relay.clone();
        relay.gateway_proxy = Some("direct".into());
        let upstream = tokio::spawn(serve(listener, vec![
            reply(200, "text/event-stream", "data: {\"type\":\"response.output_text.delta\",\"delta\":\"OK\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"),
            reply(200, "application/json", json!({"models": [{"slug": "gpt-6.1-sol"}]}).to_string()),
            reply(400, "application/json\r\nOpenAI-Model: astra-pro1-exp", json!({
                "error":{"message":"Audio input is not supported by this model."}
            }).to_string()),
            reply(200, "text/event-stream", "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"model\":\"astra-long-suffix\"}}\n\n"),
        ]));
        // The first gateway request must not rely on model discovery to prepare the cache.
        let result = probe_provider(&BackendSettings::default(), &gateway, &relay.id, "gpt-6.1-sol", None).await.unwrap();
        assert!(result.ok, "{result:?}");
        let (models, _) = codex_plus_core::model_catalog::fetch_relay_profile_model_ids(&relay).await.unwrap();
        assert_eq!(models, ["gpt-6.1-sol"]);
        let mut extra = serde_json::from_str::<Value>(&relay.auth_contents).unwrap();
        extra["tokens"]["account_id"] = json!("synthetic-secondary");
        gateway.providers[0].relay.accounts.push(codex_plus_core::settings::RelayAccount {
            id: "additional".into(),
            name: "Additional".into(),
            auth_contents: extra.to_string(),
        });
        store.save(&gateway).unwrap();
        let settings = BackendSettings::default();
        let probe = |account| probe_with_options(
            &settings, &gateway, &relay.id, "gpt-6.3-astra",
            ProbeOptions { audio: true, account_id: Some(account), ..Default::default() },
            Duration::from_secs(10),
        );
        assert!(probe("missing").await.is_err());
        let denied = probe("official").await.unwrap();
        assert_eq!(denied.category, "audio_unsupported");
        assert_eq!(denied.reported_models[0].model, "astra-pro1-exp");
        let accepted = probe("additional").await.unwrap();
        assert!(accepted.ok && accepted.audio);
        assert_eq!(accepted.reported_models[0].model, "astra-long-suffix");
        let seen = tokio::time::timeout(Duration::from_secs(5), upstream).await.unwrap().unwrap();
        assert_eq!(seen.len(), 4);
        for request in &seen[2..] {
            assert_eq!(request.body["input"][0]["content"][1]["type"], "input_audio");
        }
        assert_eq!(seen[3].header("chatgpt-account-id").as_deref(), Some("synthetic-secondary"));
        let version = codex_plus_core::gateway::chatgpt_backend::codex_version(temp.path()).await;
        // 本机安装的 Codex 更新时会取安装版本（#3178），所以缓存版本只是下限。
        if cached_version == "0.124.0" {
            assert_ne!(version, cached_version);
        } else {
            assert_ne!(
                codex_plus_core::codex_cli_version::compare(&version, cached_version),
                Some(std::cmp::Ordering::Less),
                "{version}"
            );
        }
        assert!(seen[1].request_line.contains(&format!("client_version={version}")));
        for request in &seen[..3] {
            assert_eq!(request.header("version").as_deref(), Some(version.as_str()));
            assert!(request.header("user-agent").unwrap().starts_with(&format!("codex_cli_rs/{version} ")));
            assert_eq!(request.header("chatgpt-account-id").as_deref(), Some("synthetic-workspace"));
        }
        assert_eq!(seen[0].body["model"], "gpt-6.1-sol");
        assert_eq!(
            std::fs::read_to_string(temp.path().join("models_cache.json")).unwrap(),
            cache
        );
    }
}

#[tokio::test]
async fn connection_failures_and_timeouts_are_reported() {
    // 连不上：端口上没人监听。
    let (listener, base) = listen().await;
    drop(listener);
    let (_temp, store, id) = setup(input(
        "Probe Refused",
        base,
        RelayProtocol::ChatCompletions,
        &[KEY_A],
    ));
    let result = probe_provider(&BackendSettings::default(), &gateway(&store), &id, "", None)
        .await
        .unwrap();
    assert!(!result.ok);
    assert_eq!(result.category, "connect", "{result:?}");
    assert_eq!(result.http_status, None);
    assert!(!result.error.is_empty());
    assert_pool_untouched(&id);

    // 一直不回：到时间放弃，报超时。
    let (listener, base) = listen().await;
    let (_temp, store, id) = setup(input(
        "Probe Silent",
        base,
        RelayProtocol::ChatCompletions,
        &[KEY_A],
    ));
    let hold = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        drop(stream);
    });
    let started = Instant::now();
    let result = probe_provider_with_timeout(
        &BackendSettings::default(),
        &gateway(&store),
        &id,
        "",
        None,
        Duration::from_millis(400),
    )
    .await
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(!result.ok);
    assert_eq!(result.category, "timeout");
    hold.abort();
    assert_pool_untouched(&id);
}

/// Chat 上游的思考流：可选的思考增量 + 文字 + 带 reasoning_tokens 的 usage。
fn chat_reasoning_stream(reasoning: Option<&str>, text: &str, reasoning_tokens: u64) -> String {
    let mut body = String::new();
    if let Some(reasoning) = reasoning {
        let chunk = json!({ "choices": [{ "index": 0, "delta": { "reasoning_content": reasoning } }] });
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    let chunk = json!({ "choices": [{ "index": 0, "delta": { "content": text } }] });
    body.push_str(&format!("data: {chunk}\n\n"));
    let stop = json!({
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
        "usage": {
            "prompt_tokens": 12,
            "completion_tokens": reasoning_tokens + 2,
            "completion_tokens_details": { "reasoning_tokens": reasoning_tokens }
        }
    });
    body.push_str(&format!("data: {stop}\n\ndata: [DONE]\n\n"));
    body
}

#[tokio::test]
async fn reasoning_levels_are_probed_serially_with_each_levels_effort() {
    let (listener, base) = listen().await;
    let server = tokio::spawn(serve(
        listener,
        vec![
            reply(
                200,
                "text/event-stream",
                chat_reasoning_stream(Some("think"), "OK", 40),
            ),
            reply(
                200,
                "text/event-stream",
                chat_reasoning_stream(Some("think more"), "OK", 90),
            ),
            reply(
                200,
                "text/event-stream",
                chat_reasoning_stream(None, "OK", 0),
            ),
        ],
    ));
    let (_temp, store, id) = setup(input(
        "Probe Reasoning Levels",
        base,
        RelayProtocol::ChatCompletions,
        &[KEY_A],
    ));
    let levels: Vec<String> = ["low", "high", "max"]
        .iter()
        .map(|level| level.to_string())
        .collect();
    let report = probe_reasoning_levels(
        &BackendSettings::default(),
        &gateway(&store),
        &id,
        "deepseek-v4-flash",
        &levels,
        None,
    )
    .await
    .unwrap();
    let seen = server.await.unwrap();
    // 每档一条、按勾选顺序发；实际到上游的 effort 就是该档位（走真实的出站映射）。
    assert_eq!(seen.len(), 3);
    let efforts: Vec<&str> = seen
        .iter()
        .map(|item| item.body["reasoning_effort"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(efforts, ["low", "high", "max"]);
    // 有思考增量 / 有 reasoning token 的算生效，什么都没观察到的算「接受但未生效」。
    let statuses: Vec<&str> = report
        .levels
        .iter()
        .map(|level| level.status.as_str())
        .collect();
    assert_eq!(statuses, ["effective", "effective", "accepted"]);
    assert_eq!(report.levels[1].reasoning_tokens, Some(90));
    assert!(report.levels[0].reasoning_chars > 0, "思考文本长度要记账");
    assert_eq!(report.levels[0].http_status, Some(200));
    assert!(report.stopped.is_empty());
    assert_eq!(report.verdict, "differentiated");
    assert_eq!(report.wire_api, "chat");
    assert_pool_untouched(&id);
}

#[tokio::test]
async fn reasoning_probe_stops_after_auth_failure() {
    let (listener, base) = listen().await;
    let server = tokio::spawn(serve(
        listener,
        vec![
            reply(
                200,
                "text/event-stream",
                chat_reasoning_stream(Some("think"), "OK", 40),
            ),
            reply(
                401,
                "application/json",
                "{\"error\":{\"message\":\"invalid api key\"}}",
            ),
        ],
    ));
    let (_temp, store, id) = setup(input(
        "Probe Reasoning Auth",
        base,
        RelayProtocol::ChatCompletions,
        &[KEY_A],
    ));
    let levels: Vec<String> = ["low", "high", "max"]
        .iter()
        .map(|level| level.to_string())
        .collect();
    let report = probe_reasoning_levels(
        &BackendSettings::default(),
        &gateway(&store),
        &id,
        "deepseek-v4-flash",
        &levels,
        None,
    )
    .await
    .unwrap();
    let seen = server.await.unwrap();
    // 401 之后熔断：剩余档位不再发。
    assert_eq!(seen.len(), 2);
    assert_eq!(report.levels.len(), 2);
    assert_eq!(report.levels[1].status, "rejected");
    assert_eq!(report.levels[1].http_status, Some(401));
    assert!(
        report.stopped.contains("invalid api key"),
        "熔断原因应带上上游原文：{}",
        report.stopped
    );
    assert_pool_untouched(&id);
}

#[tokio::test]
async fn reasoning_probe_stops_after_forbidden() {
    let (listener, base) = listen().await;
    let server = tokio::spawn(serve(
        listener,
        vec![
            reply(
                200,
                "text/event-stream",
                chat_reasoning_stream(Some("think"), "OK", 40),
            ),
            reply(
                403,
                "application/json",
                "{\"error\":{\"message\":\"forbidden by policy\"}}",
            ),
        ],
    ));
    let (_temp, store, id) = setup(input(
        "Probe Reasoning Forbidden",
        base,
        RelayProtocol::ChatCompletions,
        &[KEY_A],
    ));
    let levels: Vec<String> = ["low", "high", "max"]
        .iter()
        .map(|level| level.to_string())
        .collect();
    let report = probe_reasoning_levels(
        &BackendSettings::default(),
        &gateway(&store),
        &id,
        "deepseek-v4-flash",
        &levels,
        None,
    )
    .await
    .unwrap();
    let seen = server.await.unwrap();
    assert_eq!(seen.len(), 2, "403 之后不该再发剩余档位");
    assert_eq!(report.levels.len(), 2);
    assert_eq!(report.levels[1].http_status, Some(403));
    assert!(report.stopped.contains("forbidden by policy"));
    assert_pool_untouched(&id);
}

#[tokio::test]
async fn reasoning_probe_stops_when_the_upstream_becomes_unreachable() {
    // 只回第一档，随后监听关闭：第二档连不上，直接熔断剩余档位。
    let (listener, base) = listen().await;
    let server = tokio::spawn(serve(
        listener,
        vec![reply(
            200,
            "text/event-stream",
            chat_reasoning_stream(Some("think"), "OK", 40),
        )],
    ));
    let (_temp, store, id) = setup(input(
        "Probe Reasoning Down",
        base,
        RelayProtocol::ChatCompletions,
        &[KEY_A],
    ));
    let levels: Vec<String> = ["low", "high", "max"]
        .iter()
        .map(|level| level.to_string())
        .collect();
    let report = probe_reasoning_levels(
        &BackendSettings::default(),
        &gateway(&store),
        &id,
        "deepseek-v4-flash",
        &levels,
        None,
    )
    .await
    .unwrap();
    let _seen = server.await.unwrap();
    assert_eq!(report.levels.len(), 2, "连不上之后不该再试剩余档位");
    assert_eq!(report.levels[1].status, "rejected");
    assert!(report.levels[1].http_status.is_none());
    assert!(!report.stopped.is_empty());
    assert_pool_untouched(&id);
}

#[tokio::test]
async fn reasoning_probe_dedupes_levels_before_probing() {
    let (listener, base) = listen().await;
    let server = tokio::spawn(serve(
        listener,
        vec![
            reply(
                200,
                "text/event-stream",
                chat_reasoning_stream(Some("think"), "OK", 40),
            ),
            reply(
                200,
                "text/event-stream",
                chat_reasoning_stream(None, "OK", 0),
            ),
        ],
    ));
    let (_temp, store, id) = setup(input(
        "Probe Reasoning Dedupe",
        base,
        RelayProtocol::ChatCompletions,
        &[KEY_A],
    ));
    // 空白、大小写重复都要收敛成一次。
    let levels: Vec<String> = vec![
        " low ".to_string(),
        "".to_string(),
        "LOW".to_string(),
        "high".to_string(),
    ];
    let report = probe_reasoning_levels(
        &BackendSettings::default(),
        &gateway(&store),
        &id,
        "deepseek-v4-flash",
        &levels,
        None,
    )
    .await
    .unwrap();
    let seen = server.await.unwrap();
    assert_eq!(seen.len(), 2, "重复档位只发一次");
    assert_eq!(
        report
            .levels
            .iter()
            .map(|level| level.level.as_str())
            .collect::<Vec<_>>(),
        ["low", "high"]
    );
    assert_pool_untouched(&id);
}
