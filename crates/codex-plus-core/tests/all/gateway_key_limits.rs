//! 网关的主动限速（#1130 / #2726）：按 Key 的 RPM / 并发上限，满了先换 Key、都满了排队。
//!
//! 每个用例用自己的供应商 id，Key 池、限速计数、会话固定这些进程内状态互不干扰。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use codex_plus_core::gateway::key_pool::{self, KeyLimitState, KeyLimits};
use codex_plus_core::gateway::pipeline::{
    self, GatewayOutcome, GatewayRequest, LocalRateLimited, QUEUE_REASON_PREFIX,
};
use codex_plus_core::gateway::route::{self, RoutePlan};
use codex_plus_core::gateway::store::{AgentBinding, GatewayProvider, GatewaySettings};
use codex_plus_core::protocol_proxy::ProxySessionHeaders;
use codex_plus_core::settings::{
    BackendSettings, RelayApiKey, RelayMode, RelayProfile, RelayProtocol,
};
use codex_plus_core::tools::ToolId;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// 假上游：每个请求回一段 Chat Completions 答复，记下用的是哪个 Key。
async fn mock_upstream() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let record = record.clone();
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
                record.lock().unwrap().push(key);
                let body = json!({
                    "id": "c", "object": "chat.completion", "model": "m",
                    "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }]
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (base, seen)
}

fn provider(id: &str, base_url: &str, keys: &[&str], limits: KeyLimits) -> GatewayProvider {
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
        key_rpm: limits.rpm,
        key_concurrency: limits.concurrency,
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
            model_list: "limited-model".to_string(),
            ..RelayProfile::default()
        },
        extra: Default::default(),
        credentials: Default::default(),
    }
}

fn gateway(providers: Vec<GatewayProvider>) -> GatewaySettings {
    let mut gateway = GatewaySettings {
        providers,
        // 多家都有同一个模型时按池顺序依次试，不走自动组（不牵扯组的会话固定）。
        auto_models: false,
        ..GatewaySettings::default()
    };
    gateway.bindings.insert(
        "claude".to_string(),
        AgentBinding {
            enabled: true,
            model: "limited-model".to_string(),
            ..AgentBinding::default()
        },
    );
    gateway
}

fn plan(gateway: &GatewaySettings, conversation: Option<&str>) -> RoutePlan {
    route::resolve_plan(gateway, &ToolId::Claude, "limited-model", conversation).unwrap()
}

async fn send(
    plan: &RoutePlan,
    conversation: Option<&str>,
    queue_timeout: Duration,
) -> anyhow::Result<GatewayOutcome> {
    pipeline::open(
        &BackendSettings::default(),
        plan,
        GatewayRequest {
            responses_body: json!({
                "model": "limited-model",
                "input": [{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] }]
            }),
            anthropic: None,
            user_agent: None,
            session_headers: ProxySessionHeaders {
                session_id: conversation,
                thread_id: None,
                opencode_session: None,
                client_identity: &[],
            },
            live_request_id: None,
            auto_retry: false,
            is_stream: false,
            upstream_path: "/responses",
            client: None,
            queue_timeout,
        },
    )
    .await
}

fn limits(rpm: Option<u32>, concurrency: Option<u32>) -> KeyLimits {
    KeyLimits { rpm, concurrency }
}

fn queued(outcome: &GatewayOutcome) -> bool {
    outcome
        .trace
        .retry_reasons
        .iter()
        .any(|reason| reason.starts_with(QUEUE_REASON_PREFIX))
}

#[tokio::test]
async fn rpm_full_key_switches_to_the_next_key_without_cooling() {
    let (base, seen) = mock_upstream().await;
    let gateway = gateway(vec![provider(
        "kl-rpm",
        &base,
        &["a", "b"],
        limits(Some(1), None),
    )]);
    for _ in 0..2 {
        let outcome = send(&plan(&gateway, None), None, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(outcome.trace.attempts, 1, "跳过满了的 Key 不算一次尝试");
        assert!(!queued(&outcome), "还有别的 Key 可用时不排队");
    }
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["sk-kl-rpm-a".to_string(), "sk-kl-rpm-b".to_string()]
    );
    let health = key_pool::snapshot(Instant::now());
    assert!(
        health.keys.iter().all(|key| key.relay_id != "kl-rpm"),
        "限速满了不冷却：{health:?}"
    );
    assert!(
        health
            .providers
            .iter()
            .all(|item| item.relay_id != "kl-rpm")
    );
}

#[tokio::test]
async fn full_provider_falls_through_to_the_next_provider() {
    let (base, seen) = mock_upstream().await;
    let gateway = gateway(vec![
        provider("kl-first", &base, &["a"], limits(None, Some(1))),
        provider("kl-second", &base, &["a"], KeyLimits::default()),
    ]);
    let plan = plan(&gateway, None);
    let held = key_pool::try_acquire(
        &plan.candidates[0].key,
        plan.candidates[0].limits,
        Instant::now(),
    )
    .unwrap();
    let outcome = send(&plan, None, Duration::from_secs(5)).await.unwrap();
    assert_eq!(outcome.trace.relay_id, "kl-second");
    assert_eq!(*seen.lock().unwrap(), vec!["sk-kl-second-a".to_string()]);
    drop(held);
}

#[tokio::test]
async fn concurrency_slot_is_held_until_the_outcome_is_dropped() {
    let (base, _seen) = mock_upstream().await;
    let gateway = gateway(vec![provider(
        "kl-hold",
        &base,
        &["a"],
        limits(None, Some(1)),
    )]);
    let plan = plan(&gateway, None);
    let key = plan.candidates[0].key.clone();
    let outcome = send(&plan, None, Duration::from_secs(5)).await.unwrap();
    assert!(outcome.slot.is_some());
    assert_eq!(
        key_pool::limit_state(&key, plan.candidates[0].limits, Instant::now()),
        KeyLimitState::Full { retry_in: None },
        "响应还没转发完，名额一直占着"
    );
    drop(outcome);
    assert_eq!(
        key_pool::limit_state(&key, plan.candidates[0].limits, Instant::now()),
        KeyLimitState::Free
    );
}

#[tokio::test]
async fn all_full_waits_for_a_released_slot_then_continues() {
    let (base, seen) = mock_upstream().await;
    let gateway = gateway(vec![provider(
        "kl-wait",
        &base,
        &["a"],
        limits(None, Some(1)),
    )]);
    let plan = plan(&gateway, None);
    let held = key_pool::try_acquire(
        &plan.candidates[0].key,
        plan.candidates[0].limits,
        Instant::now(),
    )
    .unwrap();
    let started = Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(held);
    });
    let outcome = send(&plan, None, Duration::from_secs(10)).await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(250));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "释放后马上被唤醒"
    );
    assert!(
        queued(&outcome),
        "请求日志标出限速排队：{:?}",
        outcome.trace.retry_reasons
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn queued_requests_skip_keys_disabled_after_planning() {
    let (base, seen) = mock_upstream().await;
    let gateway = gateway(vec![provider(
        "kl-disabled", &base, &["a", "b"], limits(None, Some(1)),
    )]);
    let plan = plan(&gateway, None);
    let held: Vec<_> = plan.candidates.iter()
        .map(|candidate| key_pool::try_acquire(&candidate.key, candidate.limits, Instant::now()).unwrap())
        .collect();
    let pending = send(&plan, None, Duration::from_secs(5));
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut pending)
            .await
            .is_err()
    );
    assert!(seen.lock().unwrap().is_empty());
    key_pool::set_key_manually_disabled("kl-disabled", "a", true);
    drop(held);
    let outcome = pending.await.unwrap();
    assert!(queued(&outcome));
    assert_eq!(*seen.lock().unwrap(), ["sk-kl-disabled-b"]);
    key_pool::set_key_manually_disabled("kl-disabled", "b", true);
    assert!(send(&plan, None, Duration::from_secs(5)).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 1);
    key_pool::reset("kl-disabled");
}

#[tokio::test]
async fn disabling_the_last_key_wakes_waiters_without_consuming_a_slot() {
    let (base, seen) = mock_upstream().await;
    let id = "kl-disable-last";
    let gateway = gateway(vec![provider(id, &base, &["a"], limits(None, Some(1)))]);
    let plan = plan(&gateway, None);
    let candidate = &plan.candidates[0];
    let held = key_pool::try_acquire(&candidate.key, candidate.limits, Instant::now()).unwrap();
    let pending = send(&plan, None, Duration::from_secs(10));
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut pending)
            .await
            .is_err()
    );
    key_pool::set_key_manually_disabled(id, &candidate.key.key_id, true);
    let result = tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .unwrap();
    assert!(result.is_err());
    assert!(seen.lock().unwrap().is_empty());
    drop(held);
    key_pool::reset(id);
}

#[tokio::test]
async fn queued_request_rechecks_auth_and_cooldown_after_an_inflight_failure() {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    for (id, status, reason) in [
        ("kl-auth", 401, "key_disabled"),
        ("kl-rate", 429, "cooling"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("retry-after", "60")
                    .set_body_json(json!({"error":{"message":"request denied"}}))
                    .set_delay(Duration::from_millis(100)),
            )
            .mount(&server)
            .await;
        let source = provider(
            id,
            &format!("{}/v1", server.uri()),
            &["a"],
            limits(None, Some(1)),
        );
        let plan = plan(&gateway(vec![source]), None);
        let timeout = Duration::from_secs(3);
        let (first, second) =
            tokio::join!(biased; send(&plan, None, timeout), send(&plan, None, timeout));
        assert!(first.is_ok());
        assert!(second.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert_eq!(
            key_pool::retry_blocked(&plan.candidates[0].key, "limited-model", Instant::now()),
            Some(reason),
        );
        key_pool::reset(id);
    }
}

#[tokio::test]
async fn replacing_a_queued_key_wakes_the_waiter_and_never_sends_old_credentials() {
    use codex_plus_core::gateway::{apply::replace_provider_key, store::GatewayStore};

    let (base, seen) = mock_upstream().await;
    let id = "kl-replace-queued";
    let temp = tempfile::tempdir().unwrap();
    let store = GatewayStore::at(temp.path().join("gateway.json"));
    let mut source = provider(id, &base, &["a"], limits(None, Some(1)));
    source.relay.upstream_base_url = base;
    store.save(&gateway(vec![source])).unwrap();
    let old = plan(&store.load().unwrap(), None);
    let candidate = &old.candidates[0];
    let held = key_pool::try_acquire(&candidate.key, candidate.limits, Instant::now()).unwrap();
    let pending = send(&old, None, Duration::from_secs(10));
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut pending)
            .await
            .is_err()
    );
    replace_provider_key(&store, id, "a", "fixture-new").unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), pending)
        .await
        .expect("变更应直接唤醒旧候选");
    assert!(result.is_err());
    assert!(seen.lock().unwrap().is_empty());
    let current = plan(&store.load().unwrap(), None);
    let _outcome = send(&current, None, Duration::from_secs(1)).await.unwrap();
    assert_eq!(*seen.lock().unwrap(), ["fixture-new"]);
    drop(held);
}

#[tokio::test]
async fn late_http_success_keeps_a_newer_rate_limit_or_auth_failure() {
    use codex_plus_core::gateway::pipeline::GatewayUpstream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    for (status, expected) in [(429, "cooling"), (401, "key_disabled")] {
        let upstream = MockServer::start().await;
        let first = AtomicBool::new(true);
        let received = Arc::new(tokio::sync::Notify::new());
        let signal = received.clone();
        Mock::given(method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                if first.swap(false, Ordering::SeqCst) {
                    signal.notify_one();
                    ResponseTemplate::new(200)
                        .set_delay(Duration::from_millis(50))
                        .set_body_json(json!({
                            "id":"late","object":"chat.completion","model":"limited-model",
                            "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
                        }))
                } else {
                    ResponseTemplate::new(status)
                        .insert_header("retry-after", "120")
                        .set_body_json(json!({"error":{"message":"rejected"}}))
                }
            })
            .mount(&upstream)
            .await;
        let id = format!("kl-late-{status}");
        let mut gateway = gateway(vec![provider(&id, &upstream.uri(), &["a"], KeyLimits::default())]);
        gateway.key_policy.disable_on_auth_error = true;
        let route = plan(&gateway, None);
        let key = &route.candidates[0].key;
        let slow = send(&route, None, Duration::from_secs(1));
        tokio::pin!(slow);
        // 第一条收到响应前暂停轮询，保证另一条请求先结算失败。
        tokio::select! {
            biased;
            _ = received.notified() => {}
            _ = &mut slow => panic!("第一条请求应先抵达上游"),
        }
        let failed = send(&route, None, Duration::from_secs(1)).await.unwrap();
        assert!(matches!(failed.upstream, GatewayUpstream::Pipeline(r) if r.status_code == status));
        let blocked = || key_pool::retry_blocked(key, "limited-model", Instant::now());
        assert_eq!(blocked(), Some(expected));
        let late = slow.await.unwrap();
        assert!(matches!(late.upstream, GatewayUpstream::Pipeline(r) if r.status_code == 200));
        assert_eq!(blocked(), Some(expected));
        assert!(plan(&gateway, None).candidates.is_empty());
        assert_eq!(upstream.received_requests().await.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn in_flight_auth_failures_follow_the_sent_login_and_the_latest_policy() {
    use codex_plus_core::gateway::store::GatewayStore;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    // 上游收到请求后再编辑，确保旧计划和已发送的凭据确实早于这次配置变更。
    for (id, relogin, disable, expected) in [
        ("kl-auth-valid", false, true, Some("key_disabled")),
        ("kl-auth-policy", false, false, Some("cooling")),
        ("kl-auth-relogin", true, true, None),
    ] {
        let upstream = MockServer::start().await;
        let base_url = upstream.uri();
        let mut source = provider(id, &base_url, &["a"], KeyLimits::default());
        source.relay.upstream_base_url = base_url.clone();
        source.proxy = "direct".into();
        if relogin {
            source.source = "login:copilot".into();
            source.relay.api_keys.clear();
            source.relay.active_api_key_id.clear();
            source.relay.api_key.clear();
            source.relay.auth_contents = json!({
                "codex_plus_account": "copilot", "login": "fixture",
                "copilot_token": "fixture-old", "expires_at_ms": u64::MAX / 2,
                "api_base": base_url,
            }).to_string();
        }
        let mut settings = gateway(vec![source]);
        settings.key_policy.disable_on_auth_error = true;
        let dir = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(dir.path().join("gateway.json"));
        store.save(&settings).unwrap();
        let edit = store.clone();
        Mock::given(method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                edit.update(|settings| {
                    if relogin {
                        let mut auth: serde_json::Value =
                            serde_json::from_str(&settings.providers[0].relay.auth_contents)?;
                        auth["copilot_token"] = json!("fixture-new");
                        assert!(settings.set_credential_auth(id, auth.to_string()));
                    }
                    settings.key_policy.disable_on_auth_error = disable;
                    Ok(())
                }).unwrap();
                ResponseTemplate::new(401).set_body_json(json!({"error":{"code":"invalid_api_key"}}))
            })
            .mount(&upstream)
            .await;
        let before = plan(&store.load().unwrap(), None);
        let outcome = send(&before, None, Duration::from_secs(1)).await.unwrap();
        assert_eq!(outcome.trace.attempts, 1);
        assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
        let current = store.load().unwrap();
        let key = &key_pool::expand_keys(&current.providers[0].relay)[0].key;
        assert_eq!(key_pool::retry_blocked(key, "limited-model", Instant::now()), expected, "{id}");
        if relogin {
            assert_eq!(plan(&current, None).candidates.len(), 1);
        }
    }
}

#[tokio::test]
async fn a_waiting_request_cannot_use_a_disconnected_agent_or_an_excluded_provider() {
    use codex_plus_core::gateway::store::GatewayStore;

    for disconnect in [true, false] {
        let (base, seen) = mock_upstream().await;
        let id = format!("kl-agent-edit-{disconnect}");
        let mut source = provider(&id, &base, &["a"], limits(None, Some(1)));
        source.relay.upstream_base_url = base;
        let dir = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(dir.path().join("gateway.json"));
        store.save(&gateway(vec![source])).unwrap();
        let old = plan(&store.load().unwrap(), None);
        let first = &old.candidates[0];
        let held = key_pool::try_acquire(&first.key, first.limits, Instant::now()).unwrap();
        let pending = send(&old, None, Duration::from_secs(10));
        tokio::pin!(pending);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut pending).await.is_err());
        store.update(|gateway| {
            let binding = gateway.bindings.get_mut("claude").unwrap();
            if disconnect {
                binding.enabled = false;
            } else {
                binding.pool_exclude.push(id.clone());
            }
            Ok(())
        }).unwrap();
        drop(held);
        assert!(tokio::time::timeout(Duration::from_secs(2), pending).await.unwrap().is_err());
        assert!(seen.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn sticky_waiter_rechecks_preceding_subscription_policy_and_readings_before_using_api() {
    use crate::common::OfficialLoopback;
    use codex_plus_core::gateway::quota::{ProviderQuota, QuotaWindow, SubscriptionBlocked, record_for_relay};
    use codex_plus_core::gateway::store::{GatewayGroup, GatewayStore, GroupMember, GroupMode, SubscriptionLimitAction as Action};
    use std::time::{SystemTime, UNIX_EPOCH};

    let official = wiremock::MockServer::start().await;
    let fixture = OfficialLoopback::new(&official.uri());
    for change_quota in [false, true] {
        for action in [Action::Stop, Action::NextPermitted, Action::ApiFallback] {
            let id = format!("kl-queue-{change_quota}-{action:?}").to_lowercase();
            let sub_id = format!("{id}-sub");
            let api_id = format!("{id}-api");
            let (base, seen) = mock_upstream().await;
            let mut sub = fixture.provider(&sub_id, "gpt-6.1-sol", action);
            sub.key_concurrency = Some(1);
            sub.subscription_policy.as_mut().unwrap().default_used_percent_limit = Some(75);
            let mut api = provider(&api_id, &base, &["a"], limits(None, Some(1)));
            api.relay.upstream_base_url = base;
            let mut settings = gateway(vec![sub, api]);
            settings.groups.push(GatewayGroup {
                id: id.clone(),
                name: id.clone(),
                mode: GroupMode::InOrder,
                members: vec![
                    GroupMember { model: format!("{sub_id}/gpt-6.1-sol"), weight: 1 },
                    GroupMember { model: format!("{api_id}/limited-model"), weight: 1 },
                ],
                ..Default::default()
            });
            let model = format!("group/{id}");
            settings.bindings.get_mut("claude").unwrap().model.clone_from(&model);
            let dir = tempfile::tempdir().unwrap();
            let store = GatewayStore::at(dir.path().join("gateway.json"));
            store.save(&settings).unwrap();
            let settings = store.load().unwrap();
            let resolve = || route::resolve_plan(&settings, &ToolId::Claude, &model, Some(&id)).unwrap();
            let first = resolve();
            assert_eq!(first.candidates[0].relay.id, sub_id);
            route::remember_answer(&first, &first.candidates[1]);
            let sticky = resolve();
            assert_eq!(sticky.candidates[0].relay.id, api_id);
            let hold = |index: usize| {
                let candidate = &sticky.candidates[index];
                key_pool::try_acquire(&candidate.key, candidate.limits, Instant::now()).unwrap()
            };
            let api_slot = hold(0);
            let sub_slot = hold(1);
            let pending = send(&sticky, Some(&id), Duration::from_secs(10));
            tokio::pin!(pending);
            assert!(tokio::time::timeout(Duration::from_millis(50), &mut pending).await.is_err());
            if change_quota {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
                record_for_relay(&settings.provider(&sub_id).unwrap().relay, ProviderQuota {
                    updated_at_ms: now,
                    windows_complete: true,
                    official_allowed: Some(true),
                    windows: vec![QuotaWindow {
                        window_minutes: Some(300),
                        used_percent: 90.0,
                        resets_at_ms: Some(now + 600_000),
                        ..Default::default()
                    }],
                    ..Default::default()
                });
            } else {
                store.update(|gateway| {
                    gateway.providers[0].subscription_policy.as_mut().unwrap()
                        .default_used_percent_limit = Some(0);
                    Ok(())
                }).unwrap();
            }
            drop(api_slot);
            let result = tokio::time::timeout(Duration::from_secs(2), pending).await.unwrap();
            drop(sub_slot);
            let allowed = action == Action::ApiFallback;
            assert_eq!(seen.lock().unwrap().len(), usize::from(allowed), "{id}");
            assert!(official.received_requests().await.unwrap().is_empty());
            if allowed {
                assert_eq!(result.unwrap().trace.relay_id, api_id);
            } else {
                let error = result.err().expect("应在发送前拦截");
                assert_eq!(error.downcast_ref::<SubscriptionBlocked>().unwrap().action, action);
            }
        }
    }
}

#[tokio::test]
async fn saving_a_model_restriction_wakes_the_queue_and_blocks_the_old_plan() {
    use codex_plus_core::gateway::credentials::set_credential_settings;
    use codex_plus_core::gateway::store::{CredentialSettings, GatewayStore};

    let (base, seen) = mock_upstream().await;
    let id = "kl-persisted-model-filter";
    let temp = tempfile::tempdir().unwrap();
    let store = GatewayStore::at(temp.path().join("gateway.json"));
    let mut source = provider(id, &base, &["a"], limits(None, Some(1)));
    source.relay.upstream_base_url = base;
    store.save(&gateway(vec![source])).unwrap();
    let original = plan(&store.load().unwrap(), None);
    let candidate = &original.candidates[0];
    let held = key_pool::try_acquire(&candidate.key, candidate.limits, Instant::now()).unwrap();
    let pending = send(&original, None, Duration::from_secs(10));
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut pending)
            .await
            .is_err()
    );
    let policy = CredentialSettings {
        models: vec!["other-model".into()],
        ..Default::default()
    };
    set_credential_settings(&store, id, &candidate.key.key_id, policy).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .unwrap()
            .is_err()
    );
    drop(held);
    assert!(send(&original, None, Duration::from_secs(1)).await.is_err());
    assert!(seen.lock().unwrap().is_empty());
    assert!(key_pool::retry_blocked(&candidate.key, "other-model", Instant::now()).is_none());
}

#[tokio::test]
async fn queued_login_rechecks_account_removal_disable_and_usage_before_sending() {
    use codex_plus_core::gateway::{credentials, quota};
    use codex_plus_core::gateway::store::{CredentialSettings, GatewayStore};
    use codex_plus_core::settings::RelayAccount;

    let (base, seen) = mock_upstream().await;
    let auth = |login: &str| json!({
        "codex_plus_account": "copilot",
        "login": login,
        "github_token": "fixture",
        "copilot_token": format!("fixture-{login}"),
        "api_base": base,
        "expires_at_ms": u64::MAX / 2,
    }).to_string();
    for change in ["remove", "disable", "usage", "cap", "cooling"] {
        let id = format!("kl-copilot-{change}");
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut source = provider(&id, &base, &["a"], limits(None, Some(1)));
        source.relay.api_key.clear();
        source.relay.api_keys.clear();
        source.relay.active_api_key_id.clear();
        source.relay.auth_contents = auth("alice");
        source.relay.accounts.push(RelayAccount {
            id: "second".into(),
            name: "Bob".into(),
            auth_contents: auth("bob"),
        });
        source.credentials.settings.insert("primary".into(), CredentialSettings {
            models: vec!["other-model".into()],
            ..Default::default()
        });
        source.credentials.settings.insert("second".into(), CredentialSettings {
            used_percent_limit: Some(80),
            ..Default::default()
        });
        store.save(&gateway(vec![source])).unwrap();
        let original = plan(&store.load().unwrap(), None);
        assert_eq!(original.candidates.len(), 1);
        let candidate = &original.candidates[0];
        assert_eq!(candidate.key.key_id, "second");
        let reading = |used_percent| quota::ProviderQuota {
            windows: vec![quota::QuotaWindow {
                window_minutes: Some(300),
                used_percent,
                resets_at_ms: None,
                observed_at_ms: None,
            }],
            windows_complete: true,
            updated_at_ms: 1,
            ..Default::default()
        };
        quota::record_for_relay(&candidate.relay, reading(50.0));
        let held = key_pool::try_acquire(&candidate.key, candidate.limits, Instant::now()).unwrap();
        if change == "cooling" {
            key_pool::record_failure(
                &candidate.key,
                &candidate.upstream_model,
                &key_pool::FailureClass::RateLimited { retry_after: Some(Duration::from_secs(8)) },
                Instant::now(),
            );
        }
        let waiting = plan(&store.load().unwrap(), None);
        assert_eq!(waiting.candidates.is_empty(), change == "cooling");
        let pending = send(&waiting, None, Duration::from_secs(10));
        tokio::pin!(pending);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut pending).await.is_err());
        match change {
            "remove" => {
                credentials::remove_account(&store, &id, "second").unwrap();
            }
            "disable" | "cap" => {
                credentials::set_credential_settings(&store, &id, "second", CredentialSettings {
                    disabled: change == "disable",
                    used_percent_limit: Some(40),
                    ..Default::default()
                }).unwrap();
            }
            "usage" | "cooling" => quota::record_for_relay(&candidate.relay, reading(95.0)),
            _ => unreachable!(),
        }
        assert!(plan(&store.load().unwrap(), None).candidates.is_empty());
        let result = tokio::time::timeout(Duration::from_secs(1), pending)
            .await.expect("账号状态或用量变化应主动唤醒队列");
        drop(held);
        let error = result.err().expect("旧候选恢复时必须再次验证");
        if matches!(change, "usage" | "cap" | "cooling") {
            assert!(error.is::<LocalRateLimited>());
            assert!(error.to_string().contains("额度上限"));
        }
        assert!(seen.lock().unwrap().is_empty(), "{change} 后仍然向上游发出了请求");
    }
}

#[tokio::test]
async fn queued_request_uses_new_concurrency_and_wakes_when_limits_relax() {
    use codex_plus_core::gateway::{apply::set_provider_limits, store::GatewayStore};

    let (base, seen) = mock_upstream().await;
    for (index, (initial, relaxed)) in [
        (limits(None, Some(2)), limits(None, Some(2))),
        (limits(None, Some(1)), limits(None, Some(2))),
        (limits(Some(1), None), limits(Some(2), None)),
        (limits(Some(1), Some(1)), limits(None, None)),
    ].into_iter().enumerate() {
        let id = format!("kl-live-limits-{index}");
        let temp = tempfile::tempdir().unwrap();
        let store = GatewayStore::at(temp.path().join("gateway.json"));
        let mut source = provider(&id, &base, &["a"], initial);
        source.relay.upstream_base_url = base.clone();
        store.save(&gateway(vec![source])).unwrap();
        let original = plan(&store.load().unwrap(), None);
        let key = &original.candidates[0].key;
        let first = key_pool::try_acquire(key, initial, Instant::now()).unwrap();
        let second = key_pool::try_acquire(key, initial, Instant::now());
        let pending = send(&original, None, Duration::from_secs(10));
        tokio::pin!(pending);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut pending).await.is_err());
        if let Some(second) = second {
            set_provider_limits(&store, &id, None, Some(1)).unwrap();
            drop(second);
            assert!(tokio::time::timeout(Duration::from_millis(50), &mut pending).await.is_err());
        }
        assert_eq!(seen.lock().unwrap().len(), index);
        set_provider_limits(&store, &id, relaxed.rpm, relaxed.concurrency).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(2), pending)
            .await.expect("放宽限额应主动唤醒队列").unwrap();
        assert!(queued(&outcome));
        assert_eq!(seen.lock().unwrap().len(), index + 1);
        drop(first);
    }
}

#[tokio::test]
async fn a_breaker_opened_after_planning_blocks_the_queued_request() {
    let (base, seen) = mock_upstream().await;
    let id = "kl-new-breaker";
    let gw = gateway(vec![provider(id, &base, &["a"], limits(None, Some(1)))]);
    let previous = plan(&gw, None);
    let key = &previous.candidates[0].key;
    for _ in 0..3 {
        key_pool::record_failure(
            key,
            "limited-model",
            &key_pool::FailureClass::ServerError,
            Instant::now(),
        );
    }
    assert!(send(&previous, None, Duration::from_secs(1)).await.is_err());
    assert!(seen.lock().unwrap().is_empty());
    // 重新规划时只剩这一家，沿用半开探测规则。
    let _result = send(&plan(&gw, None), None, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn rpm_queue_wakes_when_the_window_slides() {
    let (base, seen) = mock_upstream().await;
    let gateway = gateway(vec![provider(
        "kl-rpm-wait",
        &base,
        &["a"],
        limits(Some(1), None),
    )]);
    let plan = plan(&gateway, None);
    // 59.5 秒前发过一次：再过约半秒滑出窗口。
    let past = Instant::now() - Duration::from_millis(59_500);
    drop(key_pool::try_acquire(&plan.candidates[0].key, plan.candidates[0].limits, past).unwrap());
    let started = Instant::now();
    let outcome = send(&plan, None, Duration::from_secs(10)).await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(queued(&outcome));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn queue_times_out_with_a_local_rate_limit_error() {
    let (base, seen) = mock_upstream().await;
    let gateway = gateway(vec![provider(
        "kl-timeout",
        &base,
        &["a", "b"],
        limits(Some(5), Some(1)),
    )]);
    let plan = plan(&gateway, None);
    let held: Vec<_> = plan
        .candidates
        .iter()
        .map(|candidate| {
            key_pool::try_acquire(&candidate.key, candidate.limits, Instant::now()).unwrap()
        })
        .collect();
    let started = Instant::now();
    let error = match send(&plan, None, Duration::from_millis(200)).await {
        Ok(_) => panic!("名额一直不释放，应该超时"),
        Err(error) => error,
    };
    assert!(started.elapsed() >= Duration::from_millis(150));
    let limited = error
        .downcast_ref::<LocalRateLimited>()
        .expect("超时返回本地限速错误");
    assert!(
        limited.message.contains("Codex++ 本地限速"),
        "{}",
        limited.message
    );
    assert!(
        limited.message.contains("「kl-timeout」"),
        "{}",
        limited.message
    );
    assert!(
        limited.message.contains("每分钟 5 次"),
        "{}",
        limited.message
    );
    assert!(limited.message.contains("调高"), "{}", limited.message);
    assert!(seen.lock().unwrap().is_empty(), "一个请求都没发出去");
    let health = key_pool::snapshot(Instant::now());
    assert!(health.keys.iter().all(|key| key.relay_id != "kl-timeout"));
    drop(held);
}

#[tokio::test]
async fn full_sticky_key_is_replaced_temporarily_without_changing_the_pin() {
    let (base, seen) = mock_upstream().await;
    let gateway = gateway(vec![provider(
        "kl-sticky",
        &base,
        &["a", "b"],
        limits(None, Some(1)),
    )]);
    let conversation = Some("kl-sticky-conv");
    // 先让会话固定到 Key b：a 满着时 b 回答不算固定，所以手动记一次成功。
    let key_b = key_pool::expand_keys(&gateway.providers[0].relay)[1]
        .key
        .clone();
    key_pool::record_success(&key_b, "", conversation);
    let plan_b = plan(&gateway, conversation);
    assert_eq!(plan_b.candidates[0].key.key_id, "b", "会话固定在 b");
    let held = key_pool::try_acquire(
        &plan_b.candidates[0].key,
        plan_b.candidates[0].limits,
        Instant::now(),
    )
    .unwrap();
    // b 满了：临时用 a。
    let outcome = send(&plan_b, conversation, Duration::from_secs(5))
        .await
        .unwrap();
    drop(outcome);
    drop(held);
    // 记住的还是 b。
    let again = plan(&gateway, conversation);
    assert_eq!(
        again.candidates[0].key.key_id, "b",
        "临时顶替不改记住的 Key"
    );
    let outcome = send(&again, conversation, Duration::from_secs(5))
        .await
        .unwrap();
    drop(outcome);
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["sk-kl-sticky-a".to_string(), "sk-kl-sticky-b".to_string()]
    );
}

#[tokio::test]
async fn unlimited_providers_behave_as_before() {
    let (base, seen) = mock_upstream().await;
    let gateway = gateway(vec![provider(
        "kl-free",
        &base,
        &["a", "b"],
        KeyLimits::default(),
    )]);
    let mut outcomes = Vec::new();
    for _ in 0..5 {
        let outcome = send(&plan(&gateway, None), None, Duration::ZERO)
            .await
            .unwrap();
        assert!(!queued(&outcome));
        // 同时持有多个响应也不会被拦：没设上限就不计数。
        outcomes.push(outcome);
    }
    assert_eq!(seen.lock().unwrap().len(), 5);
    assert!(
        seen.lock().unwrap().iter().all(|key| key == "sk-kl-free-a"),
        "默认会话粘性：一直用第一个 Key"
    );
}
