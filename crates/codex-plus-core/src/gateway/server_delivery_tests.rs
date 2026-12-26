//! 只用隔离配置、回环 TCP 与合成响应，覆盖从实际入口到最后一条请求记录。
use super::*;
use crate::gateway::store::{
    AgentBinding, CredentialRotation, GatewayGroup, GatewayPathTestScope, GatewayProvider,
    GroupMember, GroupMode,
};
use crate::request_log::{self, RequestLogEntry};
use crate::settings::{RelayApiKey, RelayMode, RelayProfile, RelayProtocol};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

const MESSAGES: &str = "/gw/claude/v1/messages";
const RESPONSES: &str = "/gw/codex/v1/responses";
const IMAGES: &str = "/gw/grok/v1/images/generations";
const EDITS: &str = "/gw/codex/v1/images/edits";

struct Fixture {
    _scope: GatewayPathTestScope,
    dir: tempfile::TempDir,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl Fixture {
    fn new() -> Self {
        let lock = request_log::request_log_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let scope = GatewayPathTestScope::new(dir.path());
        request_log::set_request_log_path_for_tests(Some(dir.path().join("requests.jsonl")));
        Self {
            _scope: scope,
            dir,
            _lock: lock,
        }
    }

    fn last(&self, path: &str) -> RequestLogEntry {
        request_log::read_request_logs_at(&self.dir.path().join("requests.jsonl"), 100)
            .unwrap()
            .into_iter()
            .find(|entry| entry.path == path)
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        request_log::set_request_log_path_for_tests(None);
    }
}

fn provider(id: &str, base: &str, model: &str, protocol: RelayProtocol) -> GatewayProvider {
    let mut provider = GatewayProvider::new(
        RelayProfile {
            id: id.into(),
            name: id.into(),
            relay_mode: RelayMode::PureApi,
            base_url: format!("{base}/v1"),
            protocol,
            model: model.into(),
            model_list: model.into(),
            gateway_proxy: Some("direct".into()),
            api_key: "synthetic-primary".into(),
            ..Default::default()
        },
        "manual",
    );
    crate::relay_config::normalize_relay_profile_for_storage(&mut provider.relay).unwrap();
    provider.proxy = "direct".into();
    provider
}

fn config(providers: Vec<GatewayProvider>, model: &str) -> GatewaySettings {
    let mut gateway = GatewaySettings {
        providers,
        ..Default::default()
    };
    for agent in ["claude", "codex", "grok", "zed"] {
        gateway.bindings.insert(
            agent.into(),
            AgentBinding {
                enabled: true,
                token: "local-fixture".into(),
                model: model.into(),
                ..Default::default()
            },
        );
    }
    gateway
}

fn message(model: &str, stream: bool) -> Value {
    json!({"model":model, "stream":stream, "max_tokens":1024,
        "messages":[{"role":"user","content":"describe blueberries in detail"}]})
}

fn response(text: &str) -> Value {
    json!({"id":"resp_fixture","object":"response","model":"m","status":"completed",
        "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}]})
}

async fn pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();
    (client, server)
}

async fn serve(mut server: TcpStream, path: &str, body: Value) -> anyhow::Result<()> {
    let headers = format!(
        "POST {path} HTTP/1.1\r\nAuthorization: Bearer local-fixture\r\nContent-Type: application/json\r\n\r\n"
    );
    Box::pin(handle(
        &mut server,
        "POST",
        path,
        &headers,
        body.to_string().into_bytes(),
        vec![],
        None,
    ))
    .await
}

async fn call(path: &str, body: Value) -> String {
    let (mut client, server) = pair().await;
    tokio::time::timeout(Duration::from_secs(8), serve(server, path, body))
        .await
        .unwrap()
        .unwrap();
    let mut reply = String::new();
    client.read_to_string(&mut reply).await.unwrap();
    reply
}

async fn receive(listener: &TcpListener) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut raw = Vec::new();
    let mut buf = [0; 4096];
    loop {
        let n = stream.read(&mut buf).await.unwrap();
        assert!(n > 0);
        raw.extend_from_slice(&buf[..n]);
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&raw[..end]).unwrap();
            let size = headers
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
            if raw.len() >= end + 4 + size {
                return stream;
            }
        }
    }
}

async fn expect_upstream_closed(stream: &mut TcpStream) {
    // 取消时若仍有未读的响应正文，系统可能向上游发送 RST，和正常 EOF 一样表示连接已释放。
    match stream.read(&mut [0]).await {
        Ok(0) => {}
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("等待上游连接关闭时得到 {other:?}"),
    }
}

fn key_for(provider: &GatewayProvider) -> key_pool::KeyRef {
    key_pool::order_credentials(
        &provider.relay,
        &provider.relay.model,
        &provider.credentials,
        Default::default(),
        None,
        Instant::now(),
        false,
    )
    .available
    .remove(0)
    .key
}

#[tokio::test]
async fn cancel_images_or_disconnect_during_headers_body_or_retry_never_dispatches_a_backup() {
    let fixture = Fixture::new();
    for (id, disconnect, partial_body, retry) in [
        ("image-cancelled", false, false, false),
        ("image-abandoned", true, false, false),
        ("image-body", false, true, false),
        ("image-retry", false, false, true),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let fallback = MockServer::start().await;
        Mock::given(path("/v1/images/generations"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data":[{"b64_json":"AA=="}]})),
            )
            .mount(&fallback)
            .await;
        let attempts = if retry { 2 } else { 1 };
        let mut first = provider(id, &base, "gpt-image-1", RelayProtocol::Responses);
        first.key_concurrency = Some(1);
        let gateway = config(
            vec![
                first,
                provider(
                    "image-backup",
                    &fallback.uri(),
                    "gpt-image-1",
                    RelayProtocol::Responses,
                ),
            ],
            "m",
        );
        GatewayStore::default().save(&gateway).unwrap();
        let saved = GatewayStore::default().load().unwrap();
        let selected = saved.provider(id).unwrap();
        let key = key_for(selected);
        let limits = selected.key_limits();
        let (mut client, server) = pair().await;
        let drive = async {
            let mut connection = receive(&listener).await;
            if retry {
                let error = r#"{"error":{"message":"Unknown parameter: fixture_option"}}"#;
                let reply = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error}",
                    error.len()
                );
                connection.write_all(reply.as_bytes()).await.unwrap();
                drop(connection);
                connection = receive(&listener).await;
            }
            if partial_body {
                connection
                    .write_all(
                        b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 100\r\n\r\n{\"err",
                    )
                    .await
                    .unwrap();
                tokio::task::yield_now().await;
            }
            assert!(matches!(
                key_pool::limit_state(&key, limits, Instant::now()),
                key_pool::KeyLimitState::Full { .. }
            ));
            let active = request_log::running_requests()
                .into_iter()
                .find(|entry| entry.relay_id == id)
                .unwrap();
            assert_eq!(active.attempts, attempts);
            if disconnect {
                drop(client);
            } else {
                assert!(request_log::cancel_live_request(&active.id));
                let mut reply = String::new();
                client.read_to_string(&mut reply).await.unwrap();
                assert!(reply.starts_with("HTTP/1.1 499"));
            }
            // 首家始终没有返回完整答复，取消必须主动关闭连接。
            expect_upstream_closed(&mut connection).await;
        };
        let run = async {
            let body = json!({"prompt":"synthetic", "fixture_option":true});
            let (result, ()) = tokio::join!(serve(server, IMAGES, body), drive);
            if !disconnect {
                result.unwrap();
            }
        };
        tokio::time::timeout(Duration::from_secs(4), run)
            .await
            .unwrap();
        assert_eq!(
            key_pool::limit_state(&key, limits, Instant::now()),
            key_pool::KeyLimitState::Free
        );
        assert!(fallback.received_requests().await.unwrap().is_empty());
        let logged = fixture.last(IMAGES);
        assert_eq!(
            (logged.status_code, logged.success, logged.attempts),
            (499, false, attempts)
        );
        assert_eq!(logged.auto_retries, u32::from(retry));
    }
}

#[tokio::test]
async fn images_observe_auth_and_rate_limits_and_reject_successful_error_envelopes() {
    let fixture = Fixture::new();
    for status in [401, 429] {
        let mock = MockServer::start().await;
        Mock::given(path("/v1/images/generations"))
            .respond_with(move |request: &wiremock::Request| {
                if request
                    .headers
                    .get("authorization")
                    .is_some_and(|value| value == "Bearer synthetic-primary")
                {
                    ResponseTemplate::new(status)
                        .insert_header("Retry-After", "90")
                        .set_body_json(json!({"error":{"message":"fixture denied"}}))
                } else {
                    ResponseTemplate::new(200).set_body_json(json!({"data":[{"b64_json":"AA=="}]}))
                }
            })
            .mount(&mock)
            .await;
        let id = format!("image-health-{status}");
        let mut selected = provider(&id, &mock.uri(), "gpt-image-1", RelayProtocol::Responses);
        selected.relay.api_keys = ["primary", "second"]
            .map(|name| RelayApiKey {
                id: name.into(),
                name: name.into(),
                api_key: format!("synthetic-{name}"),
            })
            .to_vec();
        selected.relay.active_api_key_id = "primary".into();
        selected.credentials.rotation = Some(CredentialRotation::InOrder);
        GatewayStore::default()
            .save(&config(vec![selected], "m"))
            .unwrap();
        let body = json!({"model":"gpt-image-1","prompt":"mock"});
        assert!(
            call(IMAGES, body.clone())
                .await
                .starts_with(&format!("HTTP/1.1 {status}"))
        );
        assert!(call(IMAGES, body).await.starts_with("HTTP/1.1 200"));
        assert_eq!(mock.received_requests().await.unwrap().len(), 2);
    }
    for (endpoint, route, result) in [
        (
            IMAGES,
            "/v1/images/generations",
            json!({"error":{"message":"mock busy"}}),
        ),
        (EDITS, "/v1/images/edits", json!({"data":[]})),
    ] {
        let mock = MockServer::start().await;
        Mock::given(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(result.clone()))
            .mount(&mock)
            .await;
        let selected = provider(
            "image-envelope",
            &mock.uri(),
            "gpt-image-1",
            RelayProtocol::Responses,
        );
        GatewayStore::default()
            .save(&config(vec![selected], "m"))
            .unwrap();
        let reply = call(
            endpoint,
            json!({"prompt":"mock","images":[{"file_id":"mock"}]}),
        )
        .await;
        assert!(reply.starts_with("HTTP/1.1 502"));
        let body = reply.split_once("\r\n\r\n").unwrap().1;
        assert_eq!(serde_json::from_str::<Value>(body).unwrap(), result);
        let log = fixture.last(endpoint);
        assert!(!log.success && log.error.is_some() && log.usage.is_none());
    }
}

#[tokio::test]
async fn native_body_cancellation_and_truncation_fail_before_success_is_recorded() {
    let fixture = Fixture::new();
    for cancel in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let id = if cancel {
            "native-body-cancel"
        } else {
            "native-body-cut"
        };
        let mut selected = provider(id, &base, "m", RelayProtocol::AnthropicMessages);
        selected.key_concurrency = Some(1);
        GatewayStore::default()
            .save(&config(vec![selected], "m"))
            .unwrap();
        let saved = GatewayStore::default().load().unwrap();
        let selected = saved.provider(id).unwrap();
        let key = key_for(selected);
        let limits = selected.key_limits();
        let drive = async {
            let mut stream = receive(&listener).await;
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"typ").await.unwrap();
            if cancel {
                loop {
                    let active = request_log::running_requests()
                        .into_iter()
                        .find(|entry| entry.relay_id == id && entry.status_code == 200);
                    if let Some(entry) = active {
                        assert!(!entry.success);
                        assert!(request_log::cancel_live_request(&entry.id));
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                expect_upstream_closed(&mut stream).await;
            }
        };
        let run = async { tokio::join!(call(MESSAGES, message("m", false)), drive) };
        let (reply, ()) = tokio::time::timeout(Duration::from_secs(4), run)
            .await
            .unwrap();
        let status = if cancel { 499 } else { 502 };
        assert!(reply.starts_with(&format!("HTTP/1.1 {status}")));
        let log = fixture.last(MESSAGES);
        assert_eq!(
            (log.status_code, log.success, log.attempts),
            (status, false, 1)
        );
        assert!(
            log.error
                .unwrap()
                .contains(if cancel { "取消" } else { "正文" })
        );
        assert_eq!(
            key_pool::limit_state(&key, limits, Instant::now()),
            key_pool::KeyLimitState::Free
        );
    }
}

#[tokio::test]
async fn missing_message_stop_settles_route_and_agent_activity_once() {
    // 独立观察同一 Messages 入口的计数，避开其他测试共用的 Claude 诊断行。
    let endpoint = "/gw/zed/v1/messages";
    let fixture = Fixture::new();
    let mock = MockServer::start().await;
    let stream = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_mock\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\n";
    Mock::given(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream"))
        .mount(&mock)
        .await;
    let selected = provider(
        "missing-terminal",
        &mock.uri(),
        "m",
        RelayProtocol::AnthropicMessages,
    );
    GatewayStore::default()
        .save(&config(vec![selected], "m"))
        .unwrap();
    let activity = || {
        crate::gateway::activity::snapshot()
            .agents
            .into_iter()
            .find(|item| item.agent == "zed")
            .unwrap_or_default()
    };
    let before = activity();
    let answer = call(endpoint, message("m", true)).await;
    assert!(answer.contains("message_start"));
    let log = fixture.last(endpoint);
    assert!(!log.success && log.error.unwrap().contains("message_stop"));
    let record = log.route.unwrap();
    assert_eq!(record.result, "failed");
    let last = record.steps.last().unwrap();
    assert_eq!(last.outcome, "failed");
    assert_eq!(last.failure.as_deref(), Some("stream_interrupted"));
    let after = activity();
    assert_eq!(
        (after.requests, after.errors),
        (before.requests + 1, before.errors + 1)
    );
    assert_eq!(after.last.unwrap().result, "failed");
}

#[tokio::test]
async fn uncompressed_native_retry_counts_as_two_attempts_on_one_route() {
    let fixture = Fixture::new();
    let upstream = MockServer::start().await;
    Mock::given(path("/v1/messages"))
        .respond_with(|request: &wiremock::Request| {
            if request.headers.contains_key("content-encoding") {
                ResponseTemplate::new(415)
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "type":"message","role":"assistant","content":[{"type":"text","text":"ok"}]
                }))
            }
        })
        .mount(&upstream)
        .await;
    let mut selected = provider(
        "native-retry",
        &upstream.uri(),
        "m",
        RelayProtocol::AnthropicMessages,
    );
    selected.relay.zstd_request_compression = true;
    GatewayStore::default()
        .save(&config(vec![selected], "m"))
        .unwrap();
    let reply = call(MESSAGES, message("m", false)).await;
    assert!(reply.starts_with("HTTP/1.1 200"));
    assert_eq!(upstream.received_requests().await.unwrap().len(), 2);
    let record = fixture.last(MESSAGES);
    assert_eq!((record.attempts, record.auto_retries), (2, 1));
    assert_eq!(record.retry_reasons, ["zstd_fallback"]);
    assert_eq!(record.route.unwrap().steps.len(), 1);
}

#[tokio::test]
async fn responses_stream_masks_regex_matches_and_restores_both_deltas_and_terminal() {
    let fixture = Fixture::new();
    let upstream = MockServer::start().await;
    let masked = "回声 {{redact-0001}}";
    let delta = json!({"type":"response.output_text.delta","delta":masked});
    let done = json!({"type":"response.completed","response":response(masked)});
    Mock::given(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("event: response.output_text.delta\ndata: {delta}\n\nevent: response.completed\ndata: {done}\n\n"),
            "text/event-stream"
        )).mount(&upstream).await;
    let mut gateway = config(
        vec![provider(
            "masked-sse",
            &upstream.uri(),
            "m",
            RelayProtocol::Responses,
        )],
        "m",
    );
    gateway.redaction = serde_json::from_value(json!({
        "enabled":true, "builtinPatterns":false,
        "rules":[{"id":"pattern", "pattern":"blue[0-9]+", "isRegex":true}]
    }))
    .unwrap();
    GatewayStore::default().save(&gateway).unwrap();
    let reply = call(
        RESPONSES,
        json!({"model":"m","stream":true,"input":"echo blue123"}),
    )
    .await;
    assert!(reply.starts_with("HTTP/1.1 200"));
    assert!(reply.matches("回声 blue123").count() >= 2);
    assert!(!reply.contains("{{redact-"));
    let sent = upstream.received_requests().await.unwrap();
    let body = std::str::from_utf8(&sent[0].body).unwrap();
    assert!(body.contains("{{redact-0001}}") && !body.contains("blue123"));
    assert!(fixture.last(RESPONSES).success);
}

#[tokio::test]
async fn final_relay_and_attempts_survive_success_and_disconnect_for_both_protocols() {
    let fixture = Fixture::new();
    for (endpoint, success) in [
        (MESSAGES, false),
        (RESPONSES, false),
        (MESSAGES, true),
        (RESPONSES, true),
    ] {
        let native = endpoint == MESSAGES;
        let protocol = if native {
            RelayProtocol::AnthropicMessages
        } else {
            RelayProtocol::Responses
        };
        let first = MockServer::start().await;
        Mock::given(path(if native {
            "/v1/messages"
        } else {
            "/v1/responses"
        }))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({"error":{"message":"mock denied"}})),
        )
        .mount(&first)
        .await;
        let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", second.local_addr().unwrap());
        let name = if native {
            "dispatch-native"
        } else {
            "dispatch-responses"
        };
        let denied = format!("{name}-denied-{success}");
        let backup = format!("{name}-backup-{success}");
        let mut gateway = config(
            vec![
                provider(&denied, &first.uri(), "m", protocol),
                provider(&backup, &base, "m", protocol),
            ],
            "group/ordered",
        );
        gateway.groups.push(GatewayGroup {
            id: "ordered".into(),
            name: "ordered".into(),
            mode: GroupMode::InOrder,
            members: [&denied, &backup]
                .map(|id| GroupMember {
                    model: format!("{id}/m"),
                    weight: 1,
                })
                .into(),
            ..Default::default()
        });
        GatewayStore::default().save(&gateway).unwrap();
        let body = if native {
            message("group/ordered", false)
        } else {
            json!({"model":"group/ordered","input":"mock","stream":false})
        };
        let drive = async {
            let mut stream = receive(&second).await;
            let active = request_log::running_requests()
                .into_iter()
                .find(|entry| entry.relay_id == backup)
                .unwrap();
            assert_eq!((active.attempts, active.auto_retries), (2, 0));
            if success {
                let body = if native {
                    json!({"type":"message","role":"assistant","content":[{"type":"text","text":"ok"}]})
                } else {
                    response("ok")
                }.to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            } else {
                // 越过复用连接刚断开时的底层重连窗口。
                tokio::time::sleep(Duration::from_millis(1100)).await;
            }
        };
        let run = async { tokio::join!(call(endpoint, body), drive) };
        let (reply, ()) = tokio::time::timeout(Duration::from_secs(6), run)
            .await
            .unwrap();
        let status = if success { 200 } else { 502 };
        assert!(reply.starts_with(&format!("HTTP/1.1 {status}")));
        assert_eq!(first.received_requests().await.unwrap().len(), 1);
        let log = fixture.last(endpoint);
        assert_eq!((log.status_code, log.success), (status, success));
        assert_eq!((log.attempts, log.auto_retries), (2, 0));
        assert_eq!(log.relay_id, backup);
        assert!(log.upstream_started_at_ms.is_some());
        assert_eq!(log.route.unwrap().steps.len(), 2);
    }
}

fn intent_config() -> crate::gateway::dynamic_route::DynamicRoutingSettings {
    serde_json::from_value(json!({
        "enabled":true, "intent":{
            "enabled":true, "classifierModel":"intent-judge/judge",
            "routes":[{"intent":"describe","description":"describe a concept","targetModel":"intent-target/target-m"}]
        }
    })).unwrap()
}

fn dynamic_body(endpoint: &str) -> Value {
    if endpoint == MESSAGES {
        message("m", false)
    } else {
        json!({"model":"m", "input":"describe blueberries in detail", "stream":false})
    }
}

#[tokio::test]
async fn dynamic_dispatch_obeys_credential_models_redacts_both_hops_and_records_reasons() {
    let fixture = Fixture::new();
    let upstream = MockServer::start().await;
    Mock::given(path("/v1/responses"))
        .respond_with(|request: &wiremock::Request| {
            let payload: Value = request.body_json().unwrap();
            let text = if payload["model"] == "judge" {
                "describe"
            } else {
                "answer {{redact-0001}}"
            };
            ResponseTemplate::new(200).set_body_json(response(text))
        })
        .mount(&upstream)
        .await;
    let mut target = provider(
        "intent-target",
        &upstream.uri(),
        "target-m",
        RelayProtocol::Responses,
    );
    target.relay.model_list = "target-m\nalternate".into();
    let mut gateway = config(
        vec![
            provider(
                "intent-source",
                &upstream.uri(),
                "m",
                RelayProtocol::Responses,
            ),
            provider(
                "intent-judge",
                &upstream.uri(),
                "judge",
                RelayProtocol::Responses,
            ),
            target,
        ],
        "m",
    );
    gateway.redaction = serde_json::from_value(json!({
        "enabled":true,"builtinPatterns":false,"rules":[{"id":"berry","pattern":"blueberries"}]
    }))
    .unwrap();
    for rule in [false, true] {
        gateway.dynamic_routing = intent_config();
        if rule {
            gateway.dynamic_routing.rules.push(
                serde_json::from_value(json!({
                    "id":"berry", "name":"berry", "targetModel":"intent-target/target-m",
                    "condition":{"type":"keywordMatch","keywords":["blueberries"]}
                }))
                .unwrap(),
            );
        }
        for blocked in [true, false] {
            let credentials = &mut gateway.providers[2].credentials;
            credentials.settings.clear();
            if blocked {
                credentials
                    .settings
                    .entry(key_pool::PRIMARY_KEY_ID.into())
                    .or_default()
                    .models = vec!["alternate".into()];
            }
            GatewayStore::default().save(&gateway).unwrap();
            for endpoint in [MESSAGES, RESPONSES] {
                let before = upstream.received_requests().await.unwrap().len();
                let reply = call(endpoint, dynamic_body(endpoint)).await;
                assert!(reply.starts_with("HTTP/1.1 200"));
                assert!(reply.contains("answer blueberries"));
                let requests = upstream.received_requests().await.unwrap();
                let calls = &requests[before..];
                assert_eq!(calls.len(), if rule { 1 } else { 2 });
                for call in calls {
                    let body = std::str::from_utf8(&call.body).unwrap();
                    assert!(!body.contains("blueberries"));
                    assert!(body.contains("{{redact-0001}}"));
                }
                let last: Value = calls.last().unwrap().body_json().unwrap();
                assert_eq!(last["model"], if blocked { "m" } else { "target-m" });
                let log = fixture.last(endpoint);
                let reason = if rule {
                    "dynamic_rule:berry"
                } else {
                    "dynamic_intent:describe"
                };
                assert_eq!(
                    log.retry_reasons.iter().any(|note| note == reason),
                    !blocked
                );
                assert_eq!((log.attempts, log.auto_retries), (1, 0));
            }
        }
    }
}

#[tokio::test]
async fn classifier_is_limited_and_cancellable_while_waiting_for_headers() {
    let _fixture = Fixture::new();
    let main = MockServer::start().await;
    Mock::given(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response("ok")))
        .mount(&main)
        .await;
    let judge = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let judge_base = format!("http://{}", judge.local_addr().unwrap());
    let mut classifier = provider(
        "intent-judge",
        &judge_base,
        "judge",
        RelayProtocol::Responses,
    );
    classifier.key_concurrency = Some(1);
    classifier.key_rpm = Some(1);
    let mut gateway = config(
        vec![
            provider("intent-primary", &main.uri(), "m", RelayProtocol::Responses),
            classifier,
        ],
        "m",
    );
    gateway.dynamic_routing = intent_config();
    gateway.dynamic_routing.intent.timeout_ms = 10_000;
    GatewayStore::default().save(&gateway).unwrap();
    let saved = GatewayStore::default().load().unwrap();
    let selected = saved.provider("intent-judge").unwrap();
    let key = key_for(selected);
    let concurrency = key_pool::KeyLimits {
        rpm: None,
        concurrency: Some(1),
    };
    let check = async {
        let mut first = receive(&judge).await;
        assert!(matches!(
            key_pool::limit_state(&key, concurrency, Instant::now()),
            key_pool::KeyLimitState::Full { .. }
        ));
        let active = request_log::running_requests()
            .into_iter()
            .find(|entry| entry.path == MESSAGES)
            .unwrap();
        let reply = call(RESPONSES, dynamic_body(RESPONSES)).await;
        assert!(reply.starts_with("HTTP/1.1 200"));
        assert!(request_log::cancel_live_request(&active.id));
        expect_upstream_closed(&mut first).await;
    };
    let run = async { tokio::join!(call(MESSAGES, dynamic_body(MESSAGES)), check) };
    let (reply, ()) = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap();
    assert!(reply.starts_with("HTTP/1.1 499"));
    assert_eq!(
        key_pool::limit_state(&key, concurrency, Instant::now()),
        key_pool::KeyLimitState::Free
    );
    assert!(matches!(
        key_pool::limit_state(&key, selected.key_limits(), Instant::now()),
        key_pool::KeyLimitState::Full { retry_in: Some(_) }
    ));
    assert_eq!(main.received_requests().await.unwrap().len(), 1);
}

#[test]
fn disabled_dynamic_routing_keeps_classifier_preferences_after_reload() {
    let dir = tempfile::tempdir().unwrap();
    let store = GatewayStore::at(dir.path().join("gateway.json"));
    let mut gateway = GatewaySettings::default();
    let intent = &mut gateway.dynamic_routing.intent;
    intent.timeout_ms = 6000;
    intent.max_prompt_chars = 250;
    intent.agents = vec!["claude".into()];
    store.save(&gateway).unwrap();
    assert_eq!(
        store.load().unwrap().dynamic_routing,
        gateway.dynamic_routing
    );
}
