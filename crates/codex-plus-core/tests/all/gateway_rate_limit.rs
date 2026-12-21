//! 网关遇到上游 429 / 5xx 时的冷却与熔断（#2802）。
//!
//! 只有一个 Key、一家供应商时，网关不能比直连更糟：
//! - 429 冷却按上游的 Retry-After / 限流重置头，没给时第一次只冷却 5 秒；
//! - 所有 Key 都在冷却时，最早的那个很快恢复就等一等再试，而不是马上回本地 429；
//! - 熔断只在有别的候选可换时拦请求；
//! - 「请求避震」不对 429 重发同一个 Key，一次请求打到上游的次数有数。
//!
//! 多 Key / 多供应商时 429 仍然立即换下一个。每个用例用自己的供应商 id，进程内的 Key 池状态互不干扰。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use codex_plus_core::gateway::key_pool;
use codex_plus_core::gateway::pipeline::{self, GatewayOutcome, GatewayRequest, GatewayUpstream};
use codex_plus_core::gateway::route::{self, RoutePlan};
use codex_plus_core::gateway::store::{AgentBinding, GatewayProvider, GatewaySettings};
use codex_plus_core::protocol_proxy::ProxySessionHeaders;
use codex_plus_core::settings::{
    BackendSettings, RelayApiKey, RelayMode, RelayProfile, RelayProtocol,
};
use codex_plus_core::tools::ToolId;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// 假上游的一次答复：状态码、额外响应头、响应体。
struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
}

fn ok() -> Reply {
    Reply {
        status: 200,
        headers: Vec::new(),
        body: json!({
            "id": "c", "object": "chat.completion", "model": "m",
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }]
        })
        .to_string(),
    }
}

fn rate_limited(headers: &[(&'static str, &str)]) -> Reply {
    Reply {
        status: 429,
        headers: headers
            .iter()
            .map(|(name, value)| (*name, value.to_string()))
            .collect(),
        body:
            json!({ "error": { "type": "rate_limit_error", "message": "upstream says slow down" } })
                .to_string(),
    }
}

fn server_error() -> Reply {
    Reply {
        status: 500,
        headers: Vec::new(),
        body: json!({ "error": { "message": "boom" } }).to_string(),
    }
}

type Responder = Arc<dyn Fn(&str, usize) -> Reply + Send + Sync>;

/// 假上游：按 (Key, 这个 Key 第几次被打到) 决定怎么答，记下每次用的 Key。
async fn mock_upstream(responder: Responder) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let counts = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let record = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let record = record.clone();
            let counts = counts.clone();
            let responder = responder.clone();
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0; 4096];
                let (end, length, head) = loop {
                    let read = stream.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
                        let length = head
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (end + 4, length, head);
                    }
                };
                while buffer.len() < end + length {
                    let read = stream.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                }
                let key = head
                    .lines()
                    .find_map(|line| line.strip_prefix("authorization:"))
                    .map(|value| value.trim().trim_start_matches("bearer ").to_string())
                    .unwrap_or_default();
                record.lock().unwrap().push(key.clone());
                let hit = {
                    let mut counts = counts.lock().unwrap();
                    let count = counts.entry(key.clone()).or_default();
                    *count += 1;
                    *count
                };
                let reply = responder(&key, hit);
                let mut extra = String::new();
                for (name, value) in &reply.headers {
                    extra.push_str(&format!("{name}: {value}\r\n"));
                }
                let response = format!(
                    "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n{}",
                    reply.status,
                    reply.body.len(),
                    reply.body
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (base, seen)
}

fn provider(id: &str, base_url: &str, keys: &[&str]) -> GatewayProvider {
    GatewayProvider {
        linked_codex_relay: None,
        owner: String::new(),
        enabled: true,
        source: String::new(),
        price: None,
        model_prices: Default::default(),
        model_windows: Default::default(),
        context_window: None,
        proxy: String::new(),
        key_rpm: None,
        key_concurrency: None,
        upstream_new: Vec::new(),
        upstream_gone: Vec::new(),
        models_checked_at_ms: 0,
        newapi_access: None,
            subscription_policy: None,
        upstream_meta: Default::default(),
        upstream_reasoning: None,
        auto_compact: Default::default(),
        relay: RelayProfile {
            id: id.to_string(),
            name: id.to_string(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::ChatCompletions,
            base_url: base_url.to_string(),
            api_key: format!("sk-{id}-{}", keys[0]),
            api_keys: keys
                .iter()
                .map(|key| RelayApiKey {
                    id: key.to_string(),
                    name: key.to_string(),
                    api_key: format!("sk-{id}-{key}"),
                })
                .collect(),
            active_api_key_id: keys[0].to_string(),
            model_list: "rl-model".to_string(),
            ..RelayProfile::default()
        },
        extra: Default::default(),
        credentials: Default::default(),
    }
}

fn gateway(providers: Vec<GatewayProvider>) -> GatewaySettings {
    let mut gateway = GatewaySettings {
        providers,
        auto_models: false,
        ..GatewaySettings::default()
    };
    gateway.bindings.insert(
        "claude".to_string(),
        AgentBinding {
            enabled: true,
            model: "rl-model".to_string(),
            ..AgentBinding::default()
        },
    );
    gateway
}

fn plan(gateway: &GatewaySettings) -> RoutePlan {
    route::resolve_plan(gateway, &ToolId::Claude, "rl-model", None).unwrap()
}

/// 「请求避震」开着、而且勾了 429：用来确认网关模式下它不再对 429 重发同一个 Key。
fn retrying_settings() -> BackendSettings {
    let mut settings = BackendSettings::default();
    settings.protocol_proxy_auto_retry = true;
    settings.protocol_proxy_auto_retry_max_attempts = 5;
    settings.protocol_proxy_auto_retry_interval_seconds = 0;
    settings.protocol_proxy_auto_retry_status_codes = vec![429, 500, 502, 503];
    settings
}

async fn send(settings: &BackendSettings, plan: &RoutePlan) -> GatewayOutcome {
    pipeline::open(
        settings,
        plan,
        GatewayRequest {
            responses_body: json!({
                "model": "rl-model",
                "input": [{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] }]
            }),
            anthropic: None,
            user_agent: None,
            session_headers: ProxySessionHeaders {
                session_id: None,
                thread_id: None,
                opencode_session: None,
                client_identity: &[],
            },
            live_request_id: None,
            auto_retry: true,
            is_stream: false,
            upstream_path: "/responses",
            client: None,
            queue_timeout: Duration::from_secs(5),
        },
    )
    .await
    .unwrap()
}

fn status(outcome: &GatewayOutcome) -> Option<u16> {
    match &outcome.upstream {
        GatewayUpstream::Pipeline(response) => Some(response.status_code),
        GatewayUpstream::Native(response) => Some(response.status_code),
        GatewayUpstream::Cooling(_) => None,
    }
}

fn cooling_ms(relay_id: &str) -> Option<u64> {
    key_pool::snapshot(Instant::now())
        .keys
        .into_iter()
        .find(|key| key.relay_id == relay_id)
        .and_then(|key| key.remaining_ms)
}

/// 单 Key 429 带 Retry-After：Key 冷却时长照上游说的来；客户端拿到的是上游的 429 原文；
/// 「请求避震」勾了 429 也只打上游一次（以前会对同一个 Key 连发 6 次）。
#[tokio::test]
async fn single_key_429_cools_for_retry_after_and_hits_upstream_once() {
    let (base, seen) = mock_upstream(Arc::new(|_, _| rate_limited(&[("retry-after", "7")]))).await;
    let gateway = gateway(vec![provider("rl-retry-after", &base, &["a"])]);
    let outcome = send(&retrying_settings(), &plan(&gateway)).await;
    assert_eq!(status(&outcome), Some(429), "上游的 429 原样交回");
    let GatewayUpstream::Pipeline(response) = &outcome.upstream else {
        panic!("应是上游响应");
    };
    let body = String::from_utf8_lossy(response.buffered_body.as_deref().unwrap_or_default());
    assert!(body.contains("upstream says slow down"), "{body}");
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "429 不在网关里对同一个 Key 重发"
    );
    let remaining = cooling_ms("rl-retry-after").expect("Key 在冷却");
    assert!(
        (6_000..=7_000).contains(&remaining),
        "按 Retry-After 冷却 7 秒：{remaining}ms"
    );
}

/// 无提示的 429：第一次只冷却 5 秒；限流重置头给了就按它。
#[tokio::test]
async fn first_429_without_retry_after_cools_briefly() {
    let (base, _seen) = mock_upstream(Arc::new(|_, _| rate_limited(&[]))).await;
    let gateway = gateway(vec![provider("rl-no-hint", &base, &["a"])]);
    let outcome = send(&BackendSettings::default(), &plan(&gateway)).await;
    assert_eq!(status(&outcome), Some(429));
    let remaining = cooling_ms("rl-no-hint").expect("Key 在冷却");
    assert!((4_000..=5_000).contains(&remaining), "{remaining}ms");

    let (base, _seen) = mock_upstream(Arc::new(|_, _| {
        rate_limited(&[
            ("x-ratelimit-remaining-requests", "0"),
            ("x-ratelimit-reset-requests", "2s"),
        ])
    }))
    .await;
    let gateway = self::gateway(vec![provider("rl-reset-header", &base, &["a"])]);
    send(&BackendSettings::default(), &plan(&gateway)).await;
    let remaining = cooling_ms("rl-reset-header").expect("Key 在冷却");
    assert!((1_000..=2_000).contains(&remaining), "{remaining}ms");
}

/// 唯一的 Key 在冷却、很快就恢复：网关等它恢复再发，而不是马上回本地 429（gateway_keys_cooling）。
#[tokio::test]
async fn all_keys_cooling_waits_for_the_soonest_key_then_retries() {
    let (base, seen) = mock_upstream(Arc::new(|_, hit| {
        if hit == 1 {
            rate_limited(&[("retry-after", "1")])
        } else {
            ok()
        }
    }))
    .await;
    let gateway = gateway(vec![provider("rl-wait", &base, &["a"])]);
    let first = send(&BackendSettings::default(), &plan(&gateway)).await;
    assert_eq!(status(&first), Some(429));

    let plan = plan(&gateway);
    assert!(plan.candidates.is_empty(), "唯一的 Key 在冷却");
    assert_eq!(plan.waiting.len(), 1);
    let started = Instant::now();
    let second = send(&BackendSettings::default(), &plan).await;
    assert_eq!(status(&second), Some(200), "等 Key 恢复后成功");
    assert!(
        started.elapsed() >= Duration::from_millis(800),
        "确实等到了冷却结束：{:?}",
        started.elapsed()
    );
    assert_eq!(seen.lock().unwrap().len(), 2, "冷却期间不打上游");
}

/// 冷却比等待上限还久（上游要求等两分钟）：照旧马上回本地 429，不把请求挂着，也不打上游。
#[tokio::test]
async fn long_cooling_still_answers_locally_without_hitting_upstream() {
    let (base, seen) =
        mock_upstream(Arc::new(|_, _| rate_limited(&[("retry-after", "120")]))).await;
    let gateway = gateway(vec![provider("rl-long", &base, &["a"])]);
    send(&BackendSettings::default(), &plan(&gateway)).await;
    let started = Instant::now();
    let outcome = send(&BackendSettings::default(), &plan(&gateway)).await;
    assert!(
        matches!(outcome.upstream, GatewayUpstream::Cooling(wait) if wait > pipeline::COOLING_WAIT_LIMIT)
    );
    assert!(started.elapsed() < Duration::from_secs(2), "不等");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// 一个模型 429 只冷却这个模型（#3229）：同一个 Key 下其它模型的请求照常发到上游，
/// 不被网关本地回 `gateway_keys_cooling`；被本地拦下的请求也记下本来要发给哪家、哪个模型。
#[tokio::test]
async fn rate_limit_on_one_model_does_not_block_other_models_on_the_same_key() {
    let (base, seen) = mock_upstream(Arc::new(|_, hit| {
        if hit == 1 {
            rate_limited(&[("retry-after", "120")])
        } else {
            ok()
        }
    }))
    .await;
    let mut provider = provider("rl-per-model", &base, &["a"]);
    provider.relay.model_list = "rl-model\nrl-other".to_string();
    let gateway = gateway(vec![provider]);
    let first = send(&BackendSettings::default(), &plan(&gateway)).await;
    assert_eq!(status(&first), Some(429));
    assert!(cooling_ms("rl-per-model").is_some(), "界面上照旧显示 Key 冷却中");

    // 同一个模型：仍在冷却，本地回 429、不打上游，但请求日志里有供应商和上游模型。
    let cooled = plan(&gateway);
    assert!(cooled.candidates.is_empty());
    let local = send(&BackendSettings::default(), &cooled).await;
    assert!(matches!(local.upstream, GatewayUpstream::Cooling(_)));
    assert_eq!(local.trace.attempts, 0, "请求没发出去");
    assert_eq!(local.trace.relay_id, "rl-per-model");
    assert_eq!(local.trace.relay_name, "rl-per-model");
    assert_eq!(local.trace.upstream_model, "rl-model");
    assert_eq!(seen.lock().unwrap().len(), 1);

    // 同一个 Key 的另一个模型：照常是候选，发到上游并成功。
    let other = route::resolve_plan(&gateway, &ToolId::Claude, "rl-other", None).unwrap();
    assert_eq!(other.candidates.len(), 1, "别的模型不受冷却影响");
    assert_eq!(other.candidates[0].upstream_model, "rl-other");
    assert_eq!(other.cooling, None);
    let answered = send(&BackendSettings::default(), &other).await;
    assert_eq!(status(&answered), Some(200));
    assert_eq!(seen.lock().unwrap().len(), 2);
    // 另一个模型成功不解除被限流模型的冷却。
    assert!(plan(&gateway).candidates.is_empty());
    key_pool::reset("rl-per-model");
    assert_eq!(plan(&gateway).candidates.len(), 1, "重置后恢复");
}

/// 只有一家供应商时熔断不拦请求：连续 5xx 后下一次照样发给它（半开），成功即恢复。
#[tokio::test]
async fn breaker_does_not_block_the_only_provider() {
    let (base, seen) = mock_upstream(Arc::new(
        |_, hit| {
            if hit <= 3 { server_error() } else { ok() }
        },
    ))
    .await;
    let gateway = gateway(vec![provider("rl-breaker-only", &base, &["a"])]);
    let settings = BackendSettings::default();
    for _ in 0..3 {
        assert_eq!(status(&send(&settings, &plan(&gateway)).await), Some(500));
    }
    let breaker_open = key_pool::snapshot(Instant::now())
        .providers
        .into_iter()
        .any(|item| item.relay_id == "rl-breaker-only" && item.breaker_open);
    assert!(breaker_open, "连续 3 次 5xx 熔断");
    let plan = plan(&gateway);
    assert_eq!(
        plan.candidates.len(),
        1,
        "没有别的候选：熔断中的供应商照常放行"
    );
    assert_eq!(status(&send(&settings, &plan).await), Some(200));
    assert_eq!(seen.lock().unwrap().len(), 4);
    let still_open = key_pool::snapshot(Instant::now())
        .providers
        .into_iter()
        .any(|item| item.relay_id == "rl-breaker-only" && item.breaker_open);
    assert!(!still_open, "成功一次关闭熔断");
}

/// 有别家可换时熔断照旧生效：请求直接去第二家，不再打熔断中的第一家。
#[tokio::test]
async fn breaker_still_routes_around_when_another_provider_exists() {
    let (bad, bad_seen) = mock_upstream(Arc::new(|_, _| server_error())).await;
    let (good, good_seen) = mock_upstream(Arc::new(|_, _| ok())).await;
    let gateway = gateway(vec![
        provider("rl-breaker-a", &bad, &["a"]),
        provider("rl-breaker-b", &good, &["a"]),
    ]);
    let settings = BackendSettings::default();
    for _ in 0..3 {
        assert_eq!(status(&send(&settings, &plan(&gateway)).await), Some(200));
    }
    assert_eq!(bad_seen.lock().unwrap().len(), 3);
    let plan = plan(&gateway);
    assert_eq!(
        plan.candidates
            .iter()
            .map(|candidate| candidate.relay.id.as_str())
            .collect::<Vec<_>>(),
        vec!["rl-breaker-b"],
        "第一家熔断后不在候选里"
    );
    assert_eq!(status(&send(&settings, &plan).await), Some(200));
    assert_eq!(bad_seen.lock().unwrap().len(), 3, "熔断中的第一家不再被打");
    assert_eq!(good_seen.lock().unwrap().len(), 4);
}

/// 多 Key：第一个 Key 429 立即换第二个，同一个 Key 不重发；一次请求只打上游两次。
#[tokio::test]
async fn multi_key_429_still_switches_to_the_next_key() {
    let (base, seen) = mock_upstream(Arc::new(|key, _| {
        if key.ends_with("-a") {
            rate_limited(&[("retry-after", "30")])
        } else {
            ok()
        }
    }))
    .await;
    let gateway = gateway(vec![provider("rl-multi", &base, &["a", "b"])]);
    let started = Instant::now();
    let outcome = send(&retrying_settings(), &plan(&gateway)).await;
    assert_eq!(status(&outcome), Some(200));
    assert!(started.elapsed() < Duration::from_secs(5), "换 Key 不等待");
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["sk-rl-multi-a".to_string(), "sk-rl-multi-b".to_string()]
    );
    // 第二次请求：a 还在冷却，直接用 b。
    let outcome = send(&retrying_settings(), &plan(&gateway)).await;
    assert_eq!(status(&outcome), Some(200));
    assert_eq!(seen.lock().unwrap().last().unwrap(), "sk-rl-multi-b");
    assert_eq!(seen.lock().unwrap().len(), 3);
}

// ---------------------------------------------------------------------------------------------
// 拓展用 gateway.replaces 关掉内置环节（builtin:key-cooldown / key-breaker / auto-retry）。
// 用 with_replaced_segments 把「被关掉的环节」固定在这个 future 里，不读本机的拓展目录。
// ---------------------------------------------------------------------------------------------

use codex_plus_core::extension_gateway::{with_replaced_segments, with_replaced_segments_sync};

/// 关掉 builtin:key-cooldown：429 不再让 Key 冷却，已经在冷却的 Key 也照常当候选、请求照发上游。
#[tokio::test]
async fn replaced_key_cooldown_keeps_rate_limited_keys_in_play() {
    let segments = ["builtin:key-cooldown"];
    let (base, seen) = mock_upstream(Arc::new(|_, hit| {
        if hit == 1 {
            rate_limited(&[("retry-after", "60")])
        } else {
            ok()
        }
    }))
    .await;
    let gateway = gateway(vec![provider("rl-replaced-cooldown", &base, &["a"])]);
    // 关掉前：429 让唯一的 Key 冷却 60 秒，路由计划里没有候选（之后会本地回 429，不打上游）。
    let first = send(&BackendSettings::default(), &plan(&gateway)).await;
    assert_eq!(status(&first), Some(429));
    assert!(cooling_ms("rl-replaced-cooldown").is_some(), "关掉前 429 让 Key 冷却");
    assert!(plan(&gateway).candidates.is_empty());
    // 关掉后：冷却中的 Key 照常是候选，请求打到上游。
    let plan_off = with_replaced_segments_sync(&segments, || plan(&gateway));
    assert_eq!(plan_off.candidates.len(), 1, "冷却中的 Key 照常当候选");
    let second = with_replaced_segments(&segments, send(&BackendSettings::default(), &plan_off)).await;
    assert_eq!(status(&second), Some(200));
    assert_eq!(seen.lock().unwrap().len(), 2);

    // 关掉后再遇到 429：Key 不冷却，下一次（即使不再关掉）照样是候选。
    let (base, seen) = mock_upstream(Arc::new(|_, _| rate_limited(&[("retry-after", "60")]))).await;
    let gateway = self::gateway(vec![provider("rl-replaced-cooldown-b", &base, &["a"])]);
    let plan_off = with_replaced_segments_sync(&segments, || plan(&gateway));
    let outcome = with_replaced_segments(&segments, send(&BackendSettings::default(), &plan_off)).await;
    assert_eq!(status(&outcome), Some(429), "上游的 429 原样交回");
    assert_eq!(cooling_ms("rl-replaced-cooldown-b"), None, "关掉后 429 不让 Key 冷却");
    assert_eq!(plan(&gateway).candidates.len(), 1);
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// 关掉 builtin:key-breaker：连续 5xx 不计入熔断，出错的供应商一直排在候选里；
/// 已经熔断的供应商在关掉后也照常放行。
#[tokio::test]
async fn replaced_key_breaker_keeps_failing_provider_in_play() {
    let segments = ["builtin:key-breaker"];
    let (bad, bad_seen) = mock_upstream(Arc::new(|_, _| server_error())).await;
    let (good, good_seen) = mock_upstream(Arc::new(|_, _| ok())).await;
    let gateway = gateway(vec![
        provider("rl-replaced-breaker-a", &bad, &["a"]),
        provider("rl-replaced-breaker-b", &good, &["a"]),
    ]);
    let settings = BackendSettings::default();
    // 关掉后：3 次 5xx 都先打第一家、再换第二家，第一家不熔断。
    for _ in 0..3 {
        let plan = with_replaced_segments_sync(&segments, || plan(&gateway));
        let outcome = with_replaced_segments(&segments, send(&settings, &plan)).await;
        assert_eq!(status(&outcome), Some(200));
    }
    assert_eq!(bad_seen.lock().unwrap().len(), 3);
    assert!(
        !key_pool::breaker_open("rl-replaced-breaker-a", Instant::now()),
        "关掉后连续 5xx 不熔断"
    );
    // 关掉前：同样 3 次 5xx 就熔断，之后路由计划里只剩第二家。
    for _ in 0..3 {
        assert_eq!(status(&send(&settings, &plan(&gateway)).await), Some(200));
    }
    assert!(key_pool::breaker_open("rl-replaced-breaker-a", Instant::now()));
    let ids = |plan: &RoutePlan| {
        plan.candidates
            .iter()
            .map(|candidate| candidate.relay.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&plan(&gateway)), vec!["rl-replaced-breaker-b"]);
    // 熔断已打开时再关掉：熔断中的第一家照常排在前面。
    let plan_off = with_replaced_segments_sync(&segments, || plan(&gateway));
    assert_eq!(ids(&plan_off), vec!["rl-replaced-breaker-a", "rl-replaced-breaker-b"]);
    assert_eq!(good_seen.lock().unwrap().len(), 6);
}

/// 关掉 builtin:auto-retry：「请求避震」勾了 500 也不再重发，上游的错误原样交回（重试交给拓展的 gateway.error）。
#[tokio::test]
async fn replaced_auto_retry_returns_the_upstream_error_without_retrying() {
    let flaky = || -> Responder { Arc::new(|_, hit| if hit == 1 { server_error() } else { ok() }) };
    // 关掉前：500 后退避重发一次就成功。
    let (base, seen) = mock_upstream(flaky()).await;
    let gateway = gateway(vec![provider("rl-replaced-retry-on", &base, &["a"])]);
    assert_eq!(status(&send(&retrying_settings(), &plan(&gateway)).await), Some(200));
    assert_eq!(seen.lock().unwrap().len(), 2, "请求避震重发了一次");
    // 关掉后：只打上游一次，500 原样交回。
    let (base, seen) = mock_upstream(flaky()).await;
    let gateway = self::gateway(vec![provider("rl-replaced-retry-off", &base, &["a"])]);
    let outcome = with_replaced_segments(&["builtin:auto-retry"], send(&retrying_settings(), &plan(&gateway))).await;
    assert_eq!(status(&outcome), Some(500));
    assert_eq!(seen.lock().unwrap().len(), 1, "关掉后不重发");
}

// ---------------------------------------------------------------------------------------------
// 「请求避震」（#3336）与单模型冷却（#3229）配合：默认关闭；开着时只对这一个候选（这个 Key、
// 这个模型）退避，这个模型 / Key 进了冷却或上游明说额度耗尽就不再重试，还有别的候选时交回网关换。
// ---------------------------------------------------------------------------------------------

/// 默认关闭：状态码列表里有 500 也不重试，交回网关（单 Key 时原样回给客户端）。
#[tokio::test]
async fn auto_retry_is_off_by_default_in_gateway() {
    let (base, seen) = mock_upstream(Arc::new(|_, hit| if hit == 1 { server_error() } else { ok() })).await;
    let gateway = gateway(vec![provider("rl-auto-retry-default", &base, &["a"])]);
    let mut settings = BackendSettings::default();
    settings.protocol_proxy_auto_retry_status_codes = vec![500];
    let outcome = send(&settings, &plan(&gateway)).await;
    assert_eq!(status(&outcome), Some(500));
    assert_eq!(seen.lock().unwrap().len(), 1, "默认关闭不重发");
    key_pool::reset("rl-auto-retry-default");
}

/// 开着：5xx 退避后对同一个 Key、同一个模型重发，请求日志记下重试次数。
#[tokio::test]
async fn auto_retry_backs_off_on_the_same_key_and_counts_retries() {
    let (base, seen) = mock_upstream(Arc::new(|_, hit| if hit <= 2 { server_error() } else { ok() })).await;
    let gateway = gateway(vec![provider("rl-auto-retry-same", &base, &["a"])]);
    let outcome = send(&retrying_settings(), &plan(&gateway)).await;
    assert_eq!(status(&outcome), Some(200));
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["sk-rl-auto-retry-same-a".to_string(); 3],
        "三次都打同一个 Key"
    );
    assert_eq!(outcome.trace.auto_retries, 2);
    assert_eq!(
        outcome.trace.retry_reasons,
        vec!["upstream_http_status:500".to_string(); 2]
    );
    key_pool::reset("rl-auto-retry-same");
}

/// 还有别的 Key 可换：5xx 不在本地等，交回网关立即换下一个。
#[tokio::test]
async fn auto_retry_hands_5xx_back_to_gateway_when_another_key_is_left() {
    let (base, seen) = mock_upstream(Arc::new(|key, _| if key.ends_with("-a") { server_error() } else { ok() })).await;
    let gateway = gateway(vec![provider("rl-auto-retry-more", &base, &["a", "b"])]);
    let outcome = send(&retrying_settings(), &plan(&gateway)).await;
    assert_eq!(status(&outcome), Some(200));
    // a 只打一次：没有在本地对 a 退避重发，直接换到 b。
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["sk-rl-auto-retry-more-a".to_string(), "sk-rl-auto-retry-more-b".to_string()]
    );
    assert_eq!(outcome.trace.auto_retries, 0);
    key_pool::reset("rl-auto-retry-more");
}

/// #3871：ChatGPT 普通模型额度耗尽后，切到健康 DeepSeek 供应商和调用 codex-auto-review 均不被连带拦截。
#[tokio::test]
async fn quota_exhausted_on_chatgpt_does_not_block_deepseek_or_codex_auto_review() {
    let (chatgpt_base, chatgpt_seen) = mock_upstream(Arc::new(|_, hit| {
        if hit == 1 {
            Reply {
                status: 429,
                headers: Vec::new(),
                body: json!({
                    "error": {
                        "type": "usage_limit_reached",
                        "message": "The usage limit has been reached",
                        "resets_in_seconds": 3600
                    }
                })
                .to_string(),
            }
        } else {
            ok()
        }
    }))
    .await;
    let (deepseek_base, deepseek_seen) = mock_upstream(Arc::new(|_, _| ok())).await;

    let mut chatgpt = provider("rl-3871-chatgpt", &chatgpt_base, &["k1"]);
    chatgpt.relay.model_list = "gpt-6.3-astra\ncodex-auto-review".to_string();
    let mut deepseek = provider("rl-3871-deepseek", &deepseek_base, &["k2"]);
    deepseek.relay.model_list = "deepseek-v4.1-flash".to_string();

    let mut gw = gateway(vec![chatgpt, deepseek]);
    gw.bindings.insert(
        "codex".to_string(),
        AgentBinding {
            enabled: true,
            model: "gpt-6.3-astra".to_string(),
            auto_review_model: "codex-auto-review".to_string(),
            ..AgentBinding::default()
        },
    );

    let settings = BackendSettings::default();
    let first_plan = route::resolve_plan(&gw, &ToolId::Codex, "gpt-6.3-astra", None).unwrap();
    let first = send(&settings, &first_plan).await;
    assert_eq!(status(&first), Some(429));

    // 普通 ChatGPT 模型应进入冷却。
    let normal_again = route::resolve_plan(&gw, &ToolId::Codex, "gpt-6.3-astra", None).unwrap();
    assert!(normal_again.candidates.is_empty());
    let cooled = send(&settings, &normal_again).await;
    assert!(matches!(cooled.upstream, GatewayUpstream::Cooling(_)));

    // 切换到健康 DeepSeek 供应商应正常路由并成功。
    let ds_plan = route::resolve_plan(&gw, &ToolId::Codex, "deepseek-v4.1-flash", None).unwrap();
    assert_eq!(ds_plan.candidates.len(), 1);
    let ds_outcome = send(&settings, &ds_plan).await;
    assert_eq!(status(&ds_outcome), Some(200));
    assert_eq!(deepseek_seen.lock().unwrap().len(), 1);

    // 同一 ChatGPT 供应商上的 codex-auto-review 不应被普通模型的冷却连带拦截。
    let review_plan = route::resolve_plan(&gw, &ToolId::Codex, "codex-auto-review", None).unwrap();
    assert_eq!(
        review_plan.candidates.len(),
        1,
        "codex-auto-review 不应因普通模型额度耗尽而失去候选"
    );
    let review_outcome = send(&settings, &review_plan).await;
    assert_eq!(status(&review_outcome), Some(200));
    assert_eq!(chatgpt_seen.lock().unwrap().len(), 2);

    key_pool::reset("rl-3871-chatgpt");
    key_pool::reset("rl-3871-deepseek");
}

/// #3871：配置 autoReviewModel 重写后仍保留自动审批通道身份，不被普通模型冷却连带拦截。
#[tokio::test]
async fn rewritten_auto_review_model_stays_isolated_from_normal_quota_cooling() {
    let (base, seen) = mock_upstream(Arc::new(|_, hit| {
        if hit == 1 {
            Reply {
                status: 429,
                headers: Vec::new(),
                body: json!({
                    "error": {
                        "type": "usage_limit_reached",
                        "message": "The usage limit has been reached",
                        "resets_in_seconds": 3600
                    }
                })
                .to_string(),
            }
        } else {
            ok()
        }
    }))
    .await;

    let mut p = provider("rl-3871-rewrite", &base, &["k1"]);
    p.relay.model_list = "gpt-6.3-astra\ngpt-5.4-mini".to_string();
    let mut gw = gateway(vec![p]);
    gw.bindings.insert(
        "codex".to_string(),
        AgentBinding {
            enabled: true,
            model: "gpt-6.3-astra".to_string(),
            auto_review_model: "gpt-5.4-mini".to_string(),
            ..AgentBinding::default()
        },
    );

    let settings = BackendSettings::default();
    let normal_plan = route::resolve_plan(&gw, &ToolId::Codex, "gpt-6.3-astra", None).unwrap();
    let first = send(&settings, &normal_plan).await;
    assert_eq!(status(&first), Some(429));

    // 自动审批重写为 gpt-5.4-mini，仍应识别为自动审批通道并正常路由成功。
    let review_plan = route::resolve_plan(&gw, &ToolId::Codex, "codex-auto-review", None).unwrap();
    assert_eq!(review_plan.candidates.len(), 1);
    assert_eq!(review_plan.candidates[0].upstream_model, "gpt-5.4-mini");
    let review_outcome = send(&settings, &review_plan).await;
    assert_eq!(status(&review_outcome), Some(200));
    assert_eq!(seen.lock().unwrap().len(), 2);

    key_pool::reset("rl-3871-rewrite");
}

/// #3871：自动审批通道失败不连带冷却普通模型，且两通道冷却时间互不覆盖。
#[tokio::test]
async fn auto_review_failure_does_not_cool_normal_channel_and_cooling_states_stay_independent() {
    let (base, _) = mock_upstream(Arc::new(|_, hit| match hit {
        1 => Reply {
            status: 429,
            headers: Vec::new(),
            body: json!({
                "error": {
                    "type": "usage_limit_reached",
                    "message": "review limit reached",
                    "resets_in_seconds": 1800
                }
            })
            .to_string(),
        },
        2 => ok(),
        _ => Reply {
            status: 429,
            headers: Vec::new(),
            body: json!({
                "error": {
                    "type": "usage_limit_reached",
                    "message": "normal limit reached",
                    "resets_in_seconds": 3600
                }
            })
            .to_string(),
        },
    }))
    .await;

    let mut p = provider("rl-3871-indep", &base, &["k1"]);
    p.relay.model_list = "gpt-6.3-astra\ncodex-auto-review".to_string();
    let mut gw = gateway(vec![p]);
    gw.bindings.insert(
        "codex".to_string(),
        AgentBinding {
            enabled: true,
            model: "gpt-6.3-astra".to_string(),
            ..AgentBinding::default()
        },
    );

    let settings = BackendSettings::default();
    // 1. 自动审批失败并冷却 1800s。
    let r1 = route::resolve_plan(&gw, &ToolId::Codex, "codex-auto-review", None).unwrap();
    assert_eq!(status(&send(&settings, &r1).await), Some(429));

    // 2. 普通模型通道不应被自动审批失败连带冷却。
    let n1 = route::resolve_plan(&gw, &ToolId::Codex, "gpt-6.3-astra", None).unwrap();
    assert_eq!(n1.candidates.len(), 1, "自动审批失败不能冷却普通模型通道");
    assert_eq!(status(&send(&settings, &n1).await), Some(200));

    // 3. 让普通模型也冷却 3600s，两通道返回各自独立的冷却剩余时间。
    let n2 = route::resolve_plan(&gw, &ToolId::Codex, "gpt-6.3-astra", None).unwrap();
    assert_eq!(status(&send(&settings, &n2).await), Some(429));

    let n_cooled = route::resolve_plan(&gw, &ToolId::Codex, "gpt-6.3-astra", None).unwrap();
    let r_cooled = route::resolve_plan(&gw, &ToolId::Codex, "codex-auto-review", None).unwrap();
    let n_wait = n_cooled.cooling.expect("普通通道应处于冷却");
    let r_wait = r_cooled.cooling.expect("自动审批通道应处于冷却");
    assert!(n_wait > Duration::from_secs(2500), "普通通道应保留 3600s 冷却: {n_wait:?}");
    assert!(r_wait < Duration::from_secs(2500), "自动审批通道应保留 1800s 冷却: {r_wait:?}");

    key_pool::reset("rl-3871-indep");
}

/// #3871：官方订阅配额门禁被普通模型触发后，codex-auto-review 仍可正常路由，不被订阅配额门禁阻断。
#[test]
fn official_subscription_quota_exhaustion_does_not_block_codex_auto_review() {
    use base64::Engine as _;
    use codex_plus_core::gateway::quota::{ProviderQuota, record_for_relay};
    use codex_plus_core::gateway::store::{SubscriptionLimitAction, SubscriptionPolicy};

    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        json!({"iss": "https://auth.openai.com", "sub": "sub-3871-review"}).to_string(),
    );
    let mut official = provider("rl-3871-official", "", &["k1"]);
    official.relay.relay_mode = RelayMode::Official;
    official.relay.protocol = RelayProtocol::Responses;
    official.relay.base_url.clear();
    official.relay.api_key.clear();
    official.relay.api_keys.clear();
    official.relay.active_api_key_id.clear();
    official.relay.model_list = "gpt-6.3-astra\ncodex-auto-review".to_string();
    official.relay.auth_contents = json!({
        "tokens": {
            "id_token": format!("h.{payload}.s"),
            "access_token": "tok-3871",
            "account_id": "acct-3871"
        }
    })
    .to_string();
    official.subscription_policy = Some(SubscriptionPolicy {
        on_limit: SubscriptionLimitAction::Stop,
        ..SubscriptionPolicy::default()
    });

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    record_for_relay(
        &official.relay,
        ProviderQuota {
            updated_at_ms: now_ms,
            windows_complete: true,
            official_allowed: Some(false),
            official_limit_reached: Some(true),
            official_limit_resets_at_ms: Some(now_ms + 3_600_000),
            ..ProviderQuota::default()
        },
    );

    let mut gw = gateway(vec![official]);
    gw.bindings.insert(
        "codex".to_string(),
        AgentBinding {
            enabled: true,
            model: "gpt-6.3-astra".to_string(),
            auto_review_model: "codex-auto-review".to_string(),
            ..AgentBinding::default()
        },
    );

    // 普通模型应被订阅配额门禁拦下。
    assert!(
        route::resolve_plan(&gw, &ToolId::Codex, "gpt-6.3-astra", None).is_err(),
        "普通模型应受官方订阅配额门禁约束"
    );
    // 自动审批不应被普通订阅配额门禁阻断。
    let review = route::resolve_plan(&gw, &ToolId::Codex, "codex-auto-review", None)
        .expect("codex-auto-review 不应被普通订阅额度门禁阻断");
    assert_eq!(review.candidates.len(), 1);

    key_pool::reset("rl-3871-official");
}

/// 退避期间这个模型被（别的并发请求）打进冷却：等完不再重发，把手上的错误交回。
#[tokio::test]
async fn auto_retry_stops_when_the_model_starts_cooling_during_backoff() {
    let cell: Arc<Mutex<Option<(key_pool::KeyRef, String)>>> = Arc::new(Mutex::new(None));
    let target = cell.clone();
    let (base, seen) = mock_upstream(Arc::new(move |_, _| {
        // 模拟另一个请求在这次退避的 250ms 里拿到 429，把同一个模型打进冷却。
        let target = target.lock().unwrap().clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let Some((key, model)) = target {
                key_pool::record_failure(
                    &key,
                    &model,
                    &key_pool::FailureClass::RateLimited { retry_after: Some(Duration::from_secs(60)) },
                    Instant::now(),
                );
            }
        });
        server_error()
    }))
    .await;
    let gateway = gateway(vec![provider("rl-auto-retry-cooling", &base, &["a"])]);
    let plan = plan(&gateway);
    let candidate = &plan.candidates[0];
    *cell.lock().unwrap() = Some((candidate.key.clone(), candidate.upstream_model.clone()));
    let outcome = send(&retrying_settings(), &plan).await;
    assert_eq!(status(&outcome), Some(500), "错误原样交回");
    assert_eq!(seen.lock().unwrap().len(), 1, "模型已冷却，不再重发");
    assert_eq!(outcome.trace.auto_retries, 0, "没发出去的重试不计数");
    key_pool::reset("rl-auto-retry-cooling");
}

/// 上游明说额度耗尽（403 + insufficient_quota）：勾了 403 也不重试，交给网关冷却整个 Key。
#[tokio::test]
async fn auto_retry_never_retries_quota_exhaustion_in_gateway() {
    let (base, seen) = mock_upstream(Arc::new(|_, _| Reply {
        status: 403,
        headers: Vec::new(),
        body: json!({ "error": { "code": "insufficient_quota", "message": "You exceeded your current quota" } }).to_string(),
    }))
    .await;
    let gateway = gateway(vec![provider("rl-auto-retry-quota", &base, &["a"])]);
    let mut settings = retrying_settings();
    settings.protocol_proxy_auto_retry_status_codes = vec![403, 500];
    let outcome = send(&settings, &plan(&gateway)).await;
    assert_eq!(status(&outcome), Some(403));
    assert_eq!(seen.lock().unwrap().len(), 1, "额度耗尽不重发");
    assert!(cooling_ms("rl-auto-retry-quota").is_some(), "交给网关冷却整个 Key");
    key_pool::reset("rl-auto-retry-quota");
}
