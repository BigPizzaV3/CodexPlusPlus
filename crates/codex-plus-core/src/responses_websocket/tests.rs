use super::*;

#[tokio::test]
async fn native_upgrade_preserves_auth_and_does_not_generate_during_prepare() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws =
            tokio_tungstenite::accept_hdr_async(stream, |request: &http::Request<()>, response| {
                assert_eq!(request.method(), "GET");
                assert_eq!(request.headers()["authorization"], "Bearer test-only");
                assert!(!request.headers().contains_key("content-length"));
                Ok(response)
            })
            .await
            .unwrap();
        let frame = ws.next().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap()["type"],
            "response.create"
        );
    });
    let context = RequestContext {
        registry: Arc::new(Mutex::new(Registry::default())),
        previous: None,
    };
    REQUEST
        .scope(context, async {
            let builder = reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(url)
                .bearer_auth("test-only")
                .json(&json!({"model":"test"}));
            let PreparedUpstream::Websocket(mut ready) = prepare(
                "test",
                builder,
                json!({"model":"test"}),
                Duration::from_secs(5),
                None,
            )
            .await
            .unwrap() else {
                panic!("upgrade rejected")
            };
            ready
                .socket
                .as_mut()
                .unwrap()
                .send(Message::Text(
                    json!({"type":"response.create","model":"test"})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        })
        .await;
    server.await.unwrap();
}

use crate::gateway::store::{GatewayPathTestScope, GatewaySettings, GatewayStore};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
type Client = WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Fixture {
    previous: Option<std::path::PathBuf>,
    _gateway: GatewayPathTestScope,
    temp: tempfile::TempDir,
    _guard: std::sync::MutexGuard<'static, ()>,
}
impl Fixture {
    fn new(profile: Value) -> Self {
        Self::with_profiles(vec![profile])
    }
    fn with_profiles(profiles: Vec<Value>) -> Self {
        let guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let previous = crate::paths::set_settings_path_for_tests(Some(path.clone()));
        let gateway = GatewayPathTestScope::new(temp.path());
        let active = profiles
            .first()
            .and_then(|profile| profile.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("ws-test")
            .to_string();
        std::fs::write(
            path,
            json!({"relayProfiles":profiles,"activeRelayId":active}).to_string(),
        )
        .unwrap();
        // WS 默认关（`responsesWebsocket`）；这些用例测的是打开之后的行为。
        let enabled: GatewaySettings =
            serde_json::from_value(json!({"version":3,"responsesWebsocket":true,"autoModels":false})).unwrap();
        GatewayStore::default().save(&enabled).unwrap();
        Self {
            previous,
            _gateway: gateway,
            temp,
            _guard: guard,
        }
    }
    fn gateway(&self, relay: Value) {
        self.gateway_profiles(vec![relay]);
    }
    fn gateway_profiles(&self, relays: Vec<Value>) {
        let settings: GatewaySettings = serde_json::from_value(json!({
            "version":3,"responsesWebsocket":true,"bindings":{"codex":{"enabled":true,"model":"ws-model","token":"local-test",
                "autoReviewModel":"review-model","extraModels":["review-model"]}},
            "providers":relays.into_iter().map(|relay| json!({
                "relay":relay,"keyConcurrency":1
            })).collect::<Vec<_>>(),"autoModels":false
        }))
        .unwrap();
        GatewayStore::default().save(&settings).unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        crate::paths::set_settings_path_for_tests(self.previous.take());
    }
}
fn profile(address: std::net::SocketAddr) -> Value {
    json!({"id":"ws-test","name":"WS test","apiKey":"sk-test",
        "apiKeys":[{"id":"ws-test-key","name":"test","apiKey":"sk-test"}],"activeApiKeyId":"ws-test-key","protocol":"responses",
        "relayMode":"pureApi","model":"ws-model","modelList":"ws-model\nreview-model",
        "upstreamBaseUrl":format!("http://{address}/v1"),"useCommonConfig":false,
        "configContents":"model = \"ws-model\"","autoReviewModel":"review-model"})
}
async fn helper(count: usize) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..count {
            let (stream, addr) = listener.accept().await.unwrap();
            tasks.spawn(crate::launcher::handle_helper_connection_on(
                stream,
                Some(addr),
                crate::launcher::HelperListener::Loopback,
            ));
        }
        while tasks.join_next().await.is_some() {}
    });
    (url, task)
}
async fn client(url: &str, headers: &[(&str, String)]) -> Client {
    let mut request = url.into_client_request().unwrap();
    for (name, value) in headers {
        request.headers_mut().insert(
            http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    let (ws, response) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(response.status(), 101);
    ws
}
async fn send<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    event: Value,
) {
    ws.send(Message::Text(event.to_string().into()))
        .await
        .unwrap();
}
async fn next<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
) -> Value {
    tokio::time::timeout(Duration::from_secs(5), next_text(ws))
        .await
        .expect("WS fixture timed out")
}
// 大消息用例有自己的总等待时间，不再让普通消息的 5 秒超时提前截断它。
async fn next_text<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
) -> Value {
    loop {
        let frame = ws.next().await.unwrap().unwrap();
        if let Message::Text(text) = frame {
            return serde_json::from_str(&text).unwrap();
        }
    }
}
fn create(lane: &str) -> Value {
    let mut event =
        json!({"type":"response.create","model":"ws-model","input":"hello","store":false});
    if !lane.is_empty() {
        event["stream_id"] = json!(lane);
    }
    event
}
fn completed(id: &str, lane: &str) -> Value {
    let mut event = json!({"type":"response.completed","response":{"id":id,"status":"completed","output":[],
        "usage":{"input_tokens":3,"output_tokens":1,"total_tokens":4}}});
    if !lane.is_empty() {
        event["stream_id"] = json!(lane);
    }
    event
}
async fn finish(task: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn helper_ws_preserves_warmup_tools_and_rewrites_review_model() {
    if isolated("helper_ws_preserves_warmup_tools_and_rewrites_review_model").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws =
            tokio_tungstenite::accept_hdr_async(socket, |req: &http::Request<()>, response| {
                assert_eq!(req.uri(), "/v1/responses");
                assert_eq!(req.headers()["authorization"], "Bearer sk-test");
                Ok(response)
            })
            .await
            .unwrap();
        let warmup = next(&mut ws).await;
        assert_eq!(warmup["generate"], false);
        assert!(warmup.get("stream").is_none());
        send(&mut ws, completed("warmup", "")).await;
        let continuation = next(&mut ws).await;
        assert_eq!(continuation["previous_response_id"], "warmup");
        assert_eq!(continuation["input"][0]["type"], "function_call_output");
        assert_eq!(continuation["input"][0]["call_id"], "call-test");
        send(&mut ws, completed("followup", "")).await;
        let review = next(&mut ws).await;
        assert_eq!(review["model"], "review-model");
        send(&mut ws, completed("review", "")).await;
        let _ = ws.next().await;
    });
    let (url, task) = helper(1).await;
    let mut ws = client(&format!("{url}/v1/responses"), &[]).await;
    let mut warmup = create("");
    warmup["generate"] = json!(false);
    send(&mut ws, warmup).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "warmup");
    let mut continuation = create("");
    continuation["previous_response_id"] = json!("warmup");
    continuation["input"] =
        json!([{"type":"function_call_output","call_id":"call-test","output":"ok"}]);
    send(&mut ws, continuation).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "followup");
    let mut review = create("");
    review["model"] = json!("codex-auto-review");
    send(&mut ws, review).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "review");
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    finish(upstream).await;
}

fn interrupt(id: &str) -> Value {
    json!({"type":"response.interrupt","response_id":id,"mode":"discard_partial_items"})
}

#[test]
fn ws_interrupt_validates_controls_separately_from_create() {
    let mut named = interrupt("resp");
    named["stream_id"] = json!("a");
    assert!(matches!(parse_client_event(&named.to_string()),
        Ok(ClientEvent::Interrupt(lane, id)) if lane == "a" && id == "resp"));
    for (event, field) in [
        (json!({"type":"response.cancel","stream_id":"a"}), "事件类型"),
        (json!({"type":"response.create","stream_id":""}), "stream_id"),
        (json!({"type":"response.interrupt","stream_id":1}), "stream_id"),
        (interrupt(" "), "response_id"),
        (json!({"type":"response.interrupt","response_id":"r","mode":"bad"}), "mode"),
    ] {
        let error = parse_client_event(&event.to_string()).unwrap_err();
        let value: Value = serde_json::from_str(error.to_text().unwrap()).unwrap();
        assert_eq!(value["status"], 400);
        assert!(value["error"]["message"].as_str().unwrap().contains(field));
        if event["stream_id"] == "a" {
            assert_eq!(value["stream_id"], "a");
        }
    }
}

#[test]
fn ws_interrupt_requires_official_lite_upstream() {
    let url = reqwest::Url::parse("https://chatgpt.com/backend-api/codex/responses").unwrap();
    let relay = reqwest::Url::parse("https://chatgpt.com.example.org/v1/responses").unwrap();
    let lite = json!({"client_metadata":{"ws_request_header_x_openai_internal_codex_responses_lite":"true"}});
    assert!(supports_interrupt(&url, Some("account"), &lite));
    assert!(!supports_interrupt(&relay, Some("account"), &lite));
    assert!(!supports_interrupt(&url, None, &lite));
    assert!(!supports_interrupt(&url, Some("account"), &create("")));
}

#[tokio::test]
async fn ws_interrupt_routes_once_by_active_id_and_correlates_late_ack() {
    if isolated("ws_interrupt_routes_once_by_active_id_and_correlates_late_ack").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let mut active = HashMap::new();
    let mut connections = HashMap::new();
    let mut receivers = HashMap::new();
    for lane in ["", "a"] {
        let (opened, _peer) = tokio::join!(
            prepare_request(
                lane.into(), create(lane), ClientHeaders::read(""), "/v1/responses".into(),
                crate::launcher::ProxyOpener::Legacy, Arc::new(Mutex::new(Registry::default())),
            ),
            async { tokio_tungstenite::accept_async(listener.accept().await.unwrap().0).await.unwrap() },
        );
        let mut response = opened.map_err(|error| error.message).unwrap().response;
        // 仅在模拟连接上开启能力，用写队列检查实际发往哪条连接的帧。
        response.ready.can_interrupt = true;
        response.response_id = Some("resp".into());
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        receivers.insert(lane, receiver);
        connections.insert(response.ready.connection.clone(), Connection {
            sender, task: tokio::spawn(async {}), pending_interrupts: HashMap::new(),
        });
        active.insert(lane.to_owned(), response);
    }
    forward_interrupt(&mut active, &mut connections, "", "resp".into()); // ID 有歧义
    active.get_mut("").unwrap().response_id = Some("default".into());
    forward_interrupt(&mut active, &mut connections, "a", "default".into()); // lane 冲突
    forward_interrupt(&mut active, &mut connections, "", "stale".into());
    assert!(receivers.values_mut().all(|rx| rx.try_recv().is_err()));
    forward_interrupt(&mut active, &mut connections, "", "resp".into());
    forward_interrupt(&mut active, &mut connections, "a", "resp".into());
    let sent = receivers.get_mut("a").unwrap().try_recv().unwrap();
    let mut expected = interrupt("resp");
    expected["stream_id"] = json!("a");
    assert_eq!(serde_json::from_str::<Value>(sent.to_text().unwrap()).unwrap(), expected);
    assert!(receivers.values_mut().all(|rx| rx.try_recv().is_err()));
    assert_eq!(active.len(), 2);
    let ack = json!({"type":"response.interrupt.accepted","response_id":"resp"});
    let other = connections.get_mut(&active[""].ready.connection).unwrap();
    assert!(interrupt_ack(other, ack.clone()).is_none());
    let target = connections.get_mut(&active.remove("a").unwrap().ready.connection).unwrap();
    let mut wrong = ack.clone();
    wrong["stream_id"] = json!("b");
    assert!(interrupt_ack(target, wrong).is_none());
    let received = interrupt_ack(target, ack.clone()).unwrap();
    let value: Value = serde_json::from_str(received.to_text().unwrap()).unwrap();
    assert_eq!(value["stream_id"], "a");
    assert_eq!(value["type"], "response.interrupt.accepted");
    assert!(interrupt_ack(target, ack).is_none());

    forward_interrupt(&mut active, &mut connections, "", "default".into());
    let sent = receivers.get_mut("").unwrap().try_recv().unwrap();
    assert_eq!(serde_json::from_str::<Value>(sent.to_text().unwrap()).unwrap(), interrupt("default"));
    let failed = json!({"type":"response.interrupt.failed","response_id":"default"});
    let other = connections.get_mut(&active[""].ready.connection).unwrap();
    let received = interrupt_ack(other, failed.clone()).unwrap();
    assert_eq!(serde_json::from_str::<Value>(received.to_text().unwrap()).unwrap(), failed);
    assert!(active.contains_key(""));
}

#[tokio::test]
async fn helper_ws_interrupt_drains_unknown_upstream_and_preserves_continuation() {
    if isolated("helper_ws_interrupt_drains_unknown_upstream_and_preserves_continuation").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let (url, task) = helper(1).await;
    let mut ws = client(&format!("{url}/v1/responses"), &[]).await;
    let mut request = create("");
    request["client_metadata"] = json!({"ws_request_header_x_openai_internal_codex_responses_lite":"true"});
    send(&mut ws, request).await;
    let (socket, _) = listener.accept().await.unwrap();
    let mut upstream = tokio_tungstenite::accept_async(socket).await.unwrap();
    assert_eq!(next(&mut upstream).await["type"], "response.create");
    send(&mut upstream, json!({"type":"response.created","response":{"id":"main"}})).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "main");
    send(&mut upstream, json!({"type":"response.output_item.done","output_index":0,
        "item":{"type":"reasoning","id":"rs_1","summary":[]}})).await;
    assert_eq!(next(&mut ws).await["type"], "response.output_item.done");
    send(&mut ws, interrupt("main")).await;
    // 并发 lane 的 create 是同一条下游连接的读屏障，中断不能变成上游请求或本地错误。
    send(&mut ws, create("other")).await;
    let other = next(&mut upstream).await;
    assert_eq!(other["type"], "response.create");
    assert_eq!(other["stream_id"], "other");
    send(&mut upstream, completed("other", "other")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "other");
    send(&mut upstream, completed("main", "")).await;
    let terminal = next(&mut ws).await;
    assert_eq!(terminal["type"], "response.completed");
    assert_eq!(terminal["response"]["usage"]["total_tokens"], 4);
    send(&mut ws, interrupt("main")).await;
    let mut continuation = create("");
    continuation["previous_response_id"] = json!("main");
    send(&mut ws, continuation).await;
    let followup = next(&mut upstream).await;
    assert_eq!(followup["type"], "response.create");
    assert_eq!(followup["previous_response_id"], "main");
    send(&mut upstream, completed("followup", "")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "followup");
    assert!(!http_fallback_active());
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
}

#[tokio::test]
async fn helper_ws_pretty_unlabelled_completions_release_the_named_lane() {
    if isolated("helper_ws_pretty_unlabelled_completions_release_the_named_lane").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        for id in ["first", "second"] {
            assert_eq!(next(&mut ws).await["stream_id"], "named");
            let pretty = serde_json::to_string_pretty(&completed(id, "")).unwrap();
            ws.send(Message::Text(pretty.into())).await.unwrap();
        }
        let _ = ws.next().await;
    });
    let (url, task) = helper(1).await;
    let mut ws = client(&format!("{url}/responses"), &[]).await;
    for id in ["first", "second"] {
        send(&mut ws, create("named")).await;
        let event = next(&mut ws).await;
        assert_eq!(event["stream_id"], "named");
        assert_eq!(event["response"]["id"], id);
    }
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    finish(upstream).await;
}

#[tokio::test]
async fn helper_ws_ignores_replayed_terminals_and_reuses_lane_after_done() {
    if isolated("helper_ws_ignores_replayed_terminals_and_reuses_lane_after_done").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let (url, task) = helper(1).await;
    let mut ws = client(&format!("{url}/responses"), &[]).await;
    send(&mut ws, create("named")).await;
    let (socket, _) = listener.accept().await.unwrap();
    let mut upstream = tokio_tungstenite::accept_async(socket).await.unwrap();
    assert_eq!(next(&mut upstream).await["stream_id"], "named");
    send(&mut upstream, completed("first", "named")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "first");

    for (previous, id) in [("first", "second"), ("second", "third")] {
        let mut request = create("named");
        request["previous_response_id"] = json!(previous);
        send(&mut ws, request).await;
        assert_eq!(next(&mut upstream).await["previous_response_id"], previous);
        send(&mut upstream, completed(previous, "")).await;
        send(
            &mut upstream,
            json!({"type":"response.created","stream_id":"named","response":{"id":id}}),
        )
        .await;
        send(&mut upstream, completed(previous, "named")).await;
        send(&mut upstream, completed("unrelated", "named")).await;
        let mut done = completed(id, "named");
        done["type"] = json!("response.done");
        send(&mut upstream, done).await;
        assert_eq!(next(&mut ws).await["type"], "response.created");
        let reply = next(&mut ws).await;
        assert_eq!(reply["type"], "response.completed");
        assert_eq!(reply["response"]["id"], id);
    }
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
}

#[tokio::test]
async fn helper_ws_unlabelled_terminal_uses_response_id_or_fails_ambiguous_lanes() {
    if isolated("helper_ws_unlabelled_terminal_uses_response_id_or_fails_ambiguous_lanes").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        for _ in 0..2 {
            let request = next(&mut ws).await;
            let lane = &request["stream_id"];
            send(
                &mut ws,
                json!({
                    "type":"response.created", "stream_id":lane, "response":{"id":lane}
                }),
            )
            .await;
        }
        send(&mut ws, completed("b", "")).await;
        send(&mut ws, completed("a", "")).await;
        next(&mut ws).await;
        next(&mut ws).await;
        send(&mut ws, completed("unknown", "")).await;
        assert_eq!(next(&mut ws).await["stream_id"], "a");
        send(&mut ws, completed("retry", "a")).await;
        assert_eq!(next(&mut ws).await["stream_id"], "a");
        send(
            &mut ws,
            json!({"type":"response.created", "stream_id":"a", "response":{"id":"current"}}),
        )
        .await;
        // 上一轮迟到的重复完成帧应丢弃，未知冲突 ID 必须释放当前流。
        send(&mut ws, completed("retry", "")).await;
        send(&mut ws, completed("conflicting", "")).await;
        assert_eq!(next(&mut ws).await["stream_id"], "a");
        send(&mut ws, completed("reused", "")).await;
        let _ = ws.next().await;
    });
    let (url, task) = helper(1).await;
    let mut ws = client(&format!("{url}/responses"), &[]).await;
    for lane in ["a", "b"] {
        send(&mut ws, create(lane)).await;
    }
    for _ in 0..2 {
        assert_eq!(next(&mut ws).await["type"], "response.created");
    }
    for lane in ["b", "a"] {
        let event = next(&mut ws).await;
        assert_eq!(event["stream_id"], lane);
        assert_eq!(event["response"]["id"], lane);
    }
    for lane in ["a", "b", "a"] {
        send(&mut ws, create(lane)).await;
    }
    let mut failed = HashSet::new();
    for _ in 0..2 {
        let error = next(&mut ws).await;
        assert_eq!(error["status"], 502);
        failed.insert(error["stream_id"].as_str().unwrap().to_string());
    }
    assert_eq!(failed, HashSet::from(["a".to_string(), "b".to_string()]));
    assert_eq!(next(&mut ws).await["response"]["id"], "retry");
    send(&mut ws, create("a")).await;
    send(&mut ws, create("a")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "current");
    let conflict = next(&mut ws).await;
    assert_eq!(conflict["stream_id"], "a");
    assert_eq!(conflict["status"], 502);
    assert_eq!(next(&mut ws).await["response"]["id"], "reused");
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    finish(upstream).await;
}

#[tokio::test]
async fn helper_ws_named_lanes_share_connection_run_in_parallel_and_keep_fifo() {
    if isolated("helper_ws_named_lanes_share_connection_run_in_parallel_and_keep_fifo").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let first = next(&mut ws).await;
        let second = next(&mut ws).await;
        assert_ne!(first["stream_id"], second["stream_id"]);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), ws.next())
                .await
                .is_err(),
            "same lane must wait for its terminal"
        );
        send(&mut ws, completed("b", "b")).await;
        send(&mut ws, completed("a1", "a")).await;
        let third = next(&mut ws).await;
        assert_eq!(third["stream_id"], "a");
        assert_eq!(third["input"], "second a");
        send(&mut ws, completed("a2", "a")).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "concurrent first requests must deduplicate the upgrade"
        );
        let _ = ws.next().await;
    });
    let (url, task) = helper(1).await;
    let mut ws = client(&format!("{url}/responses"), &[]).await;
    send(&mut ws, create("a")).await;
    let mut second = create("a");
    second["input"] = json!("second a");
    send(&mut ws, second).await;
    send(&mut ws, create("b")).await;
    for lane in ["b", "a", "a"] {
        assert_eq!(next(&mut ws).await["stream_id"], lane);
    }
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    finish(upstream).await;
}

#[tokio::test]
async fn helper_ws_dead_connection_rejects_cached_continuation_without_replay() {
    if isolated("helper_ws_dead_connection_rejects_cached_continuation_without_replay").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        next(&mut ws).await;
        send(&mut ws, completed("cached", "")).await;
        ws.close(None).await.unwrap();
        drop(ws);
        let _ = closed_tx.send(());
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let event = next(&mut ws).await;
        assert!(event.get("previous_response_id").is_none());
        send(&mut ws, completed("fresh", "")).await;
        let _ = ws.next().await;
    });
    let (url, task) = helper(1).await;
    let mut ws = client(&format!("{url}/v1/responses"), &[]).await;
    send(&mut ws, create("")).await;
    next(&mut ws).await;
    closed_rx.await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut continuation = create("");
    continuation["previous_response_id"] = json!("cached");
    send(&mut ws, continuation).await;
    let error = next(&mut ws).await;
    assert_eq!(error["status"], 400);
    // 标准错误码：Codex 收到后重连并发完整上下文，不把它当失败显示（#3169）。
    assert_eq!(error["error"]["code"], "previous_response_not_found", "{error}");
    assert_eq!(error["error"]["param"], "previous_response_id");
    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "fresh");
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    finish(upstream).await;
}

#[tokio::test]
async fn helper_ws_http_200_is_rejected_and_never_posts_a_generation() {
    if isolated("helper_ws_http_200_is_rejected_and_never_posts_a_generation").await {
        return;
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            bytes.push(socket.read_u8().await.unwrap());
        }
        assert!(bytes.starts_with(b"GET /v1/responses HTTP/1.1"));
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    });
    let (url, task) = helper(2).await;
    let mut ws = client(&format!("{url}/v1/responses"), &[]).await;
    send(&mut ws, create("")).await;
    // 上游不接受 WS：不让客户端按 WS 错误重试到预算耗尽（#3154），直接关连接……
    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("上游拒绝 WS 后下游连接应被关闭");
    assert!(
        matches!(frame, Some(Ok(Message::Close(_))) | None | Some(Err(_))),
        "{frame:?}"
    );
    drop(ws);
    // ……客户端重连时在握手阶段拿到 426，立即改走 HTTP。
    assert_eq!(
        upgrade_status(&format!("{url}/v1/responses")).await,
        "HTTP/1.1 426 Upgrade Required"
    );
    finish(task).await;
    finish(upstream).await;
}

#[tokio::test]
async fn gateway_ws_http_fallback_waits_for_other_active_lanes_before_closing() {
    if isolated("gateway_ws_http_fallback_waits_for_other_active_lanes_before_closing").await {
        return;
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let native = profile(listener.local_addr().unwrap());
    // 第二个供应商不接受 WS（握手回 404），按「供应商/模型」路由到它。
    let plain = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut http_only = profile(plain.local_addr().unwrap());
    http_only["id"] = json!("ws-http-only");
    http_only["name"] = json!("HTTP only");
    let fixture = Fixture::new(native.clone());
    fixture.gateway_profiles(vec![native, http_only]);
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let event = next(&mut ws).await;
        assert_eq!(event["stream_id"], "a");
        send(&mut ws, json!({"type":"response.created","stream_id":"a","response":{"id":"a1"}})).await;
        release_rx.await.unwrap();
        send(&mut ws, completed("a1", "a")).await;
        let _ = ws.next().await;
    });
    let plain_upstream = tokio::spawn(async move {
        let (mut socket, _) = plain.accept().await.unwrap();
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            bytes.push(socket.read_u8().await.unwrap());
        }
        socket
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await
            .unwrap();
    });
    let (url, task) = helper(1).await;
    let mut ws = client(
        &format!("{url}/gw/codex/v1/responses"),
        &[("authorization", "Bearer local-test".into())],
    )
    .await;
    let mut first = create("a");
    first["model"] = json!("ws-test/ws-model");
    send(&mut ws, first).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "a1");
    let mut other = create("b");
    other["model"] = json!("ws-http-only/ws-model");
    send(&mut ws, other).await;
    // 还有进行中的响应：失败的流先收到错误，连接不立即关闭。
    let error = next(&mut ws).await;
    assert_eq!(error["stream_id"], "b", "{error}");
    assert_eq!(error["type"], "error");
    // 排空期间只拒绝新请求，进行中响应的控制帧不能收到 503 或导致提前关闭。
    send(&mut ws, interrupt("a1")).await;
    send(&mut ws, create("c")).await;
    let rejected = next(&mut ws).await;
    assert_eq!(rejected["stream_id"], "c", "{rejected}");
    assert_eq!(rejected["status"], 503);
    release_tx.send(()).unwrap();
    assert_eq!(next(&mut ws).await["response"]["id"], "a1");
    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("进行中的响应结束后应关闭连接");
    assert!(
        matches!(frame, Some(Ok(Message::Close(_))) | None | Some(Err(_))),
        "{frame:?}"
    );
    drop(ws);
    finish(task).await;
    finish(upstream).await;
    finish(plain_upstream).await;
}

/// 升级请求直接打在本地 WS 入口上，只看握手状态行：拒绝必须发生在 101 之前。
async fn upgrade_status(url: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // connect 只接受 host:port，URL 里的 /v1/responses 必须先去掉。
    let authority = url
        .trim_start_matches("ws://")
        .split('/')
        .next()
        .unwrap_or_default();
    let mut stream = tokio::net::TcpStream::connect(authority).await.unwrap();
    stream
        .write_all(
            format!(
                "GET /v1/responses HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\n\
                 Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut buffer = [0_u8; 1024];
    let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buffer))
        .await
        .expect("升级拒绝没有在 5 秒内返回")
        .unwrap();
    String::from_utf8_lossy(&buffer[..read])
        .lines()
        .next()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn helper_ws_chat_only_pool_is_rejected_before_upgrade() {
    if isolated("helper_ws_chat_only_pool_is_rejected_before_upgrade").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut relay = profile(listener.local_addr().unwrap());
    relay["protocol"] = json!("chatCompletions");
    let _fixture = Fixture::new(relay);
    let (url, task) = helper(1).await;
    assert_eq!(
        upgrade_status(&format!("{url}/v1/responses")).await,
        "HTTP/1.1 426 Upgrade Required"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    finish(task).await;
}

#[tokio::test]
async fn mixed_protocol_pool_is_rejected_before_upgrade() {
    if isolated("mixed_protocol_pool_is_rejected_before_upgrade").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut chat = profile(listener.local_addr().unwrap());
    chat["id"] = json!("ws-chat");
    chat["protocol"] = json!("chatCompletions");
    let _fixture = Fixture::with_profiles(vec![profile(listener.local_addr().unwrap()), chat]);
    let (url, task) = helper(1).await;
    assert_eq!(
        upgrade_status(&format!("{url}/v1/responses")).await,
        "HTTP/1.1 426 Upgrade Required"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    finish(task).await;
}

#[tokio::test]
async fn mixed_gateway_protocol_pool_is_rejected_before_upgrade() {
    if isolated("mixed_gateway_protocol_pool_is_rejected_before_upgrade").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let native = profile(listener.local_addr().unwrap());
    let mut chat = profile(listener.local_addr().unwrap());
    chat["id"] = json!("ws-gateway-chat");
    chat["protocol"] = json!("chatCompletions");
    let fixture = Fixture::new(native.clone());
    fixture.gateway_profiles(vec![native, chat]);
    let (url, task) = helper(1).await;
    assert_eq!(
        upgrade_status(&format!("{url}/v1/responses")).await,
        "HTTP/1.1 426 Upgrade Required"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    finish(task).await;
}

#[tokio::test]
async fn gateway_ws_authenticates_inherits_child_model_and_releases_key_slots() {
    if isolated("gateway_ws_authenticates_inherits_child_model_and_releases_key_slots").await {
        return;
    }
    use crate::gateway::key_pool::{self, KeyLimitState, KeyLimits};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = profile(listener.local_addr().unwrap());
    let fixture = Fixture::new(relay.clone());
    fixture.gateway(relay);
    let (observed_tx, mut observed_rx) = tokio::sync::mpsc::channel(4);
    let upstream = tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            let observed_tx = observed_tx.clone();
            tasks.spawn(async move {
                let mut ws = tokio_tungstenite::accept_hdr_async(
                    socket,
                    |request: &http::Request<()>, response| {
                        assert_eq!(request.headers()["authorization"], "Bearer sk-test");
                        Ok(response)
                    },
                )
                .await
                .unwrap();
                let event = next(&mut ws).await;
                observed_tx.send(event.clone()).await.unwrap();
                let id = if event["input"] == "parent" {
                    "parent"
                } else {
                    "child"
                };
                send(&mut ws, completed(id, "")).await;
                let _ = ws.next().await;
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
    });
    let (url, task) = helper(3).await;
    let endpoint = format!("{url}/gw/codex/v1/responses");
    let err = tokio_tungstenite::connect_async(&endpoint)
        .await
        .unwrap_err();
    assert!(
        matches!(err, tokio_tungstenite::tungstenite::Error::Http(response) if response.status() == 401)
    );
    let mut parent = client(
        &endpoint,
        &[
            ("authorization", "Bearer local-test".into()),
            ("thread-id", "ws-parent".into()),
        ],
    )
    .await;
    let mut event = create("");
    event["input"] = json!("parent");
    event["model"] = json!("ws-test/ws-model");
    event["client_metadata"] = json!({"x-codex-turn-metadata":json!({"thread_id":"ws-parent","turn_id":"ws-parent-turn"}).to_string()});
    send(&mut parent, event).await;
    let result = next(&mut parent).await;
    assert_eq!(result["type"], "response.completed", "{result}");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), observed_rx.recv())
            .await
            .unwrap()
            .unwrap()["model"],
        "ws-model"
    );
    // 子线程通过同一网关入口；逐请求 metadata 必须覆盖握手时的 thread-id。
    let mut child = client(
        &endpoint,
        &[
            ("authorization", "Bearer local-test".into()),
            ("thread-id", "handshake-thread".into()),
        ],
    )
    .await;
    let mut event = create("");
    event["input"] = json!("child");
    event["model"] = json!("review-model");
    event["client_metadata"] = json!({"x-openai-subagent":"collab_spawn","x-codex-parent-thread-id":"ws-parent",
        "x-codex-turn-metadata":json!({"thread_id":"ws-child","turn_id":"ws-child-turn","parent_thread_id":"ws-parent",
            "parent_turn_id":"ws-parent-turn","subagent_kind":"thread_spawn"}).to_string()});
    send(&mut child, event).await;
    let result = next(&mut child).await;
    assert_eq!(result["type"], "response.completed", "{result}");
    let observed = tokio::time::timeout(Duration::from_secs(5), observed_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed["model"], "ws-model");
    assert_eq!(
        observed["client_metadata"]["x-openai-subagent"],
        "collab_spawn"
    );
    let gateway = GatewayStore::default().load().unwrap();
    let plan = crate::gateway::route::resolve_plan(
        &gateway,
        &crate::tools::ToolId::Codex,
        "ws-model",
        None,
    )
    .unwrap();
    assert_eq!(
        key_pool::limit_state(
            &plan.candidates[0].key,
            KeyLimits {
                concurrency: Some(1),
                rpm: None
            },
            std::time::Instant::now()
        ),
        KeyLimitState::Free
    );
    parent.close(None).await.unwrap();
    child.close(None).await.unwrap();
    drop(parent);
    drop(child);
    finish(task).await;
    finish(upstream).await;
    assert!(fixture.temp.path().join("gateway.json").is_file());
}

#[tokio::test]
async fn gateway_ws_cached_response_keeps_its_key_when_another_key_is_available() {
    if isolated("gateway_ws_cached_response_keeps_its_key_when_another_key_is_available").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut relay = profile(listener.local_addr().unwrap());
    relay["apiKeys"] = json!([{"id":"ws-affinity-a","name":"A","apiKey":"sk-test-a"},{"id":"ws-affinity-b","name":"B","apiKey":"sk-test-b"}]);
    relay["activeApiKeyId"] = json!("ws-affinity-a");
    let fixture = Fixture::new(relay.clone());
    fixture.gateway(relay);
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        next(&mut ws).await;
        send(&mut ws, completed("pinned", "")).await;
        let event = next(&mut ws).await;
        assert_eq!(event["previous_response_id"], "pinned");
        send(&mut ws, completed("pinned-next", "")).await;
        let _ = ws.next().await;
    });
    let (url, task) = helper(1).await;
    let mut ws = client(
        &format!("{url}/gw/codex/v1/responses"),
        &[("authorization", "Bearer local-test".into())],
    )
    .await;
    send(&mut ws, create("")).await;
    next(&mut ws).await;
    let gateway = GatewayStore::default().load().unwrap();
    let plan = crate::gateway::route::resolve_plan(
        &gateway,
        &crate::tools::ToolId::Codex,
        "ws-model",
        None,
    )
    .unwrap();
    let candidate = plan
        .candidates
        .iter()
        .find(|candidate| candidate.key.key_id == "ws-affinity-a")
        .unwrap();
    let (key, upstream_model) = (candidate.key.clone(), candidate.upstream_model.clone());
    let mut response = create("");
    response["previous_response_id"] = json!("pinned");
    // 路由提前保留冷却中的原 Key，不把可用的 B 当成续接候选。
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("retry-after", "1".parse().unwrap());
    let class = crate::gateway::key_pool::classify_failure(429, &headers, b"rate limited");
    crate::gateway::key_pool::record_failure(&key, &upstream_model, &class, std::time::Instant::now());
    send(&mut ws, response).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "pinned-next");
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    finish(upstream).await;
}

#[tokio::test]
async fn helper_ws_connection_error_reaches_all_named_lanes_and_releases_them() {
    if isolated("helper_ws_connection_error_reaches_all_named_lanes_and_releases_them").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        next(&mut ws).await;
        next(&mut ws).await;
        send(&mut ws, json!({"type":"error","status":429,"error":{"code":"rate_limit_exceeded","message":"limited"}})).await;
        let event = next(&mut ws).await;
        let lane = event["stream_id"].as_str().unwrap();
        send(&mut ws, completed("after-error", lane)).await;
        let _ = ws.next().await;
    });
    let (url, task) = helper(1).await;
    let mut ws = client(&format!("{url}/v1/responses"), &[]).await;
    send(&mut ws, create("a")).await;
    send(&mut ws, create("b")).await;
    let a = next(&mut ws).await;
    let b = next(&mut ws).await;
    assert_eq!(a["type"], "error");
    assert_eq!(b["type"], "error");
    assert_ne!(a["stream_id"], b["stream_id"]);
    send(&mut ws, create("a")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "after-error");
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    finish(upstream).await;
}

// 每个端到端用例在独立测试子进程中覆盖状态目录和 CODEX_HOME。
// 不改父进程环境，单独 cargo test 也不会把 fixture 写入用户日志或子代理 registry。
async fn isolated(name: &str) -> bool {
    if std::env::var_os("CODEX_PLUS_WS_TEST_CHILD").is_some() {
        return false;
    }
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("home")).unwrap();
    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            &format!("responses_websocket::tests::{name}"),
            "--nocapture",
            "--test-threads=1",
        ])
        .env("CODEX_PLUS_WS_TEST_CHILD", "1")
        .env(crate::paths::STATE_DIR_ENV, temp.path().join("state"))
        .env("CODEX_HOME", temp.path().join("home"))
        .kill_on_drop(true);
    // 未优化的网关任务在 Windows/Linux 的默认测试栈上会溢出。仅测试子进程
    // 对齐常驻 helper 的 8 MiB 线程栈，release 测试仍使用原有栈预算。
    if cfg!(debug_assertions) {
        command.env("RUST_MIN_STACK", "8388608");
    }
    let output = tokio::time::timeout(Duration::from_secs(25), command.output())
        .await
        .expect("isolated WS test timed out")
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

#[tokio::test]
async fn helper_ws_preserves_first_frame_arriving_with_upgrade_headers() {
    if isolated("helper_ws_preserves_first_frame_arriving_with_upgrade_headers").await {
        return;
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        assert_eq!(next(&mut ws).await["input"], "hello");
        send(&mut ws, completed("early", "")).await;
        let _ = ws.next().await;
    });
    let (url, task) = helper(1).await;
    let address = url.strip_prefix("ws://").unwrap();
    let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
    let payload = create("").to_string().into_bytes();
    assert!(payload.len() < 126);
    let mut wire = format!("GET /v1/responses HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").into_bytes();
    let mask = [1u8, 2, 3, 4];
    wire.extend([0x81, 0x80 | payload.len() as u8]);
    wire.extend(mask);
    wire.extend(
        payload
            .iter()
            .enumerate()
            .map(|(i, byte)| byte ^ mask[i % 4]),
    );
    socket.write_all(&wire).await.unwrap();
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        headers.push(socket.read_u8().await.unwrap());
    }
    assert!(headers.starts_with(b"HTTP/1.1 101"));
    let mut ws = WebSocketStream::from_raw_socket(socket, Role::Client, None).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "early");
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    finish(upstream).await;
}

#[tokio::test]
async fn gateway_ws_cancelled_handshake_refunds_rpm_and_never_records_success() {
    if isolated("gateway_ws_cancelled_handshake_refunds_rpm_and_never_records_success").await {
        return;
    }
    use crate::gateway::key_pool::{self, KeyLimitState, KeyLimits};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = profile(listener.local_addr().unwrap());
    let fixture = Fixture::new(relay.clone());
    fixture.gateway(relay);
    GatewayStore::default()
        .update(|settings| {
            settings.providers[0].key_rpm = Some(1);
            Ok(())
        })
        .unwrap();
    crate::gateway::activity::reset();
    let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        use tokio::io::AsyncReadExt;
        // accept 只表示 TCP 已连接。等握手请求真正到达再通知客户端取消，
        // 否则客户端可能在网关写入 GET 前就断开，测到的是连接阶段取消。
        let mut method = [0; 4];
        socket.read_exact(&mut method).await.unwrap();
        assert_eq!(&method, b"GET ");
        let _ = accepted_tx.send(());
        let mut bytes = Vec::new();
        let _ = socket.read_to_end(&mut bytes).await;
        assert!(!bytes.windows(15).any(|slice| slice == b"response.create"));
    });
    let (url, task) = helper(1).await;
    let mut ws = client(
        &format!("{url}/gw/codex/v1/responses"),
        &[("authorization", "Bearer local-test".into())],
    )
    .await;
    send(&mut ws, create("")).await;
    tokio::time::timeout(Duration::from_secs(5), accepted_rx)
        .await
        .unwrap()
        .unwrap();
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    finish(upstream).await;
    let gateway = GatewayStore::default().load().unwrap();
    let plan = crate::gateway::route::resolve_plan(
        &gateway,
        &crate::tools::ToolId::Codex,
        "ws-model",
        None,
    )
    .unwrap();
    assert_eq!(
        key_pool::limit_state(
            &plan.candidates[0].key,
            KeyLimits {
                concurrency: Some(1),
                rpm: Some(1)
            },
            std::time::Instant::now()
        ),
        KeyLimitState::Free
    );
    assert!(
        crate::gateway::activity::snapshot()
            .agents
            .iter()
            .all(|agent| agent
                .last
                .as_ref()
                .is_none_or(|record| record.result != "answered"))
    );
}

#[tokio::test]
async fn helper_ws_upstream_invalid_accept_is_rejected_before_generation() {
    if isolated("helper_ws_upstream_invalid_accept_is_rejected_before_generation").await {
        return;
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            bytes.push(socket.read_u8().await.unwrap());
        }
        socket.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: invalid\r\n\r\n").await.unwrap();
        let mut rest = Vec::new();
        let _ = socket.read_to_end(&mut rest).await;
        assert!(rest.is_empty());
    });
    let (url, task) = helper(1).await;
    let mut ws = client(&format!("{url}/v1/responses"), &[]).await;
    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["status"], 502);
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    finish(upstream).await;
}

#[tokio::test]
async fn helper_ws_default_lane_error_does_not_end_a_named_response() {
    if isolated("helper_ws_default_lane_error_does_not_end_a_named_response").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        next(&mut ws).await;
        next(&mut ws).await;
        send(&mut ws, json!({"type":"error","status":400,"error":{"code":"invalid_request","message":"default request error"}})).await;
        send(&mut ws, completed("named-still-running", "named")).await;
        let _ = ws.next().await;
    });
    let (url, task) = helper(1).await;
    let mut ws = client(&format!("{url}/v1/responses"), &[]).await;
    send(&mut ws, create("")).await;
    send(&mut ws, create("named")).await;
    let error = next(&mut ws).await;
    assert_eq!(error["type"], "error");
    assert!(error.get("stream_id").is_none());
    let event = next(&mut ws).await;
    assert_eq!(event["type"], "response.completed");
    assert_eq!(event["stream_id"], "named");
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    finish(upstream).await;
}

#[tokio::test]
async fn gateway_ws_incomplete_output_does_not_punish_a_healthy_provider() {
    if isolated("gateway_ws_incomplete_output_does_not_punish_a_healthy_provider").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = profile(listener.local_addr().unwrap());
    let fixture = Fixture::new(relay.clone());
    fixture.gateway(relay);
    crate::gateway::activity::reset();
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        for _ in 0..4 {
            next(&mut ws).await;
            send(&mut ws,json!({"type":"response.incomplete","response":{"id":"incomplete","status":"incomplete","error":null,
                "incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":3,"output_tokens":1}}})).await;
        }
        next(&mut ws).await;
        send(&mut ws, completed("healthy", "")).await;
        let _ = ws.next().await;
    });
    let (url, task) = helper(1).await;
    let mut ws = client(
        &format!("{url}/gw/codex/v1/responses"),
        &[("authorization", "Bearer local-test".into())],
    )
    .await;
    for _ in 0..4 {
        send(&mut ws, create("")).await;
        assert_eq!(next(&mut ws).await["type"], "response.incomplete");
    }
    assert!(!crate::gateway::key_pool::breaker_open(
        "ws-test",
        std::time::Instant::now()
    ));
    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "healthy");
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    finish(upstream).await;
    let activity = crate::gateway::activity::snapshot();
    let agent = activity
        .agents
        .iter()
        .find(|agent| agent.agent == "codex")
        .unwrap();
    assert_eq!(agent.requests, 5);
    assert_eq!(agent.errors, 4);
    assert_eq!(agent.last.as_ref().unwrap().result, "answered");
    assert!(agent.in_flight.is_empty());
}

#[test]
fn websocket_error_without_http_status_preserves_failure_classification() {
    use crate::gateway::key_pool::{FailureClass, classify_failure};
    for (error, expected) in [
        (
            json!({"type":"invalid_request_error","code":"invalid_previous_response_id"}),
            FailureClass::ClientError,
        ),
        (
            json!({"type":"authentication_error","code":"invalid_api_key"}),
            FailureClass::AuthInvalid,
        ),
        (
            json!({"code":"rate_limit_exceeded"}),
            FailureClass::RateLimited { retry_after: None },
        ),
        (json!({"code":"server_error"}), FailureClass::ServerError),
    ] {
        let event = json!({"type":"error","error":error});
        assert_eq!(
            classify_failure(
                error_status(&event),
                &reqwest::header::HeaderMap::new(),
                event.to_string().as_bytes()
            ),
            expected
        );
    }
}

#[tokio::test]
async fn helper_ws_is_off_by_default_and_upgrade_gets_426() {
    if isolated("helper_ws_is_off_by_default_and_upgrade_gets_426").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    // 没打开 `responsesWebsocket`（旧配置、新装）：握手阶段回 426，Codex 走 HTTP，与 2.6 一致。
    let gateway: GatewaySettings =
        serde_json::from_value(json!({"version":3,"autoModels":false})).unwrap();
    assert!(!gateway.responses_websocket);
    GatewayStore::default().save(&gateway).unwrap();
    let (url, task) = helper(1).await;
    assert_eq!(
        upgrade_status(&format!("{url}/v1/responses")).await,
        "HTTP/1.1 426 Upgrade Required"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "关着时不应连上游"
    );
    finish(task).await;
}

#[tokio::test]
async fn helper_ws_unknown_previous_response_asks_for_full_context_without_upstream() {
    if isolated("helper_ws_unknown_previous_response_asks_for_full_context_without_upstream").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let (url, task) = helper(1).await;
    let mut ws = client(&format!("{url}/v1/responses"), &[]).await;
    let mut continuation = create("");
    continuation["previous_response_id"] = json!("resp_from_another_connection");
    continuation["input"] = json!([{"type":"function_call_output","call_id":"call_1","output":"ok"}]);
    send(&mut ws, continuation).await;
    let error = next(&mut ws).await;
    assert_eq!(error["error"]["code"], "previous_response_not_found", "{error}");
    // 没见过的续接不发给任何上游：那边没有前文，只带增量会丢上下文。
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
}

#[tokio::test]
async fn helper_ws_accepts_large_long_session_message_above_legacy_limits() {
    if isolated("helper_ws_accepts_large_long_session_message_above_legacy_limits").await {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let large_payload = "a".repeat(33 * 1024 * 1024);
    let expected_len = large_payload.len();
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(64 * 1024 * 1024))
            .max_frame_size(Some(64 * 1024 * 1024));
        let mut ws = tokio_tungstenite::accept_async_with_config(socket, Some(config))
            .await
            .unwrap();
        let request = tokio::time::timeout(Duration::from_secs(10), next_text(&mut ws))
            .await
            .expect("upstream timed out waiting for large request");
        assert_eq!(request["type"], "response.create");
        assert_eq!(request["input"].as_str().map(str::len), Some(expected_len));
        send(&mut ws, completed("resp_large_ok", "")).await;
        let _ = ws.next().await;
    });
    let (url, task) = helper(1).await;
    let request = format!("{url}/v1/responses").into_client_request().unwrap();
    let client_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(64 * 1024 * 1024))
        .max_frame_size(Some(64 * 1024 * 1024));
    let (mut ws, response) =
        tokio_tungstenite::connect_async_with_config(request, Some(client_config), false)
            .await
            .unwrap();
    assert_eq!(response.status(), 101);
    let event = json!({
        "type": "response.create",
        "model": "ws-model",
        "input": large_payload,
        "store": false
    });
    send(&mut ws, event).await;
    let reply = tokio::time::timeout(Duration::from_secs(10), next_text(&mut ws))
        .await
        .expect("client timed out waiting for large response");
    assert_eq!(reply["type"], "response.completed", "{reply}");
    assert_eq!(reply["response"]["id"], "resp_large_ok");
    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    finish(upstream).await;
}

#[tokio::test]
async fn ws_config_follows_configured_http_body_limit() {
    if isolated("ws_config_follows_configured_http_body_limit").await {
        return;
    }
    let mib = 1024 * 1024;
    let default_cfg = ws_config();
    assert_eq!(default_cfg.max_message_size, Some(128 * mib));
    assert_eq!(default_cfg.max_frame_size, Some(128 * mib));

    crate::launcher::set_http_body_limit_bytes(256 * mib);
    let raised_cfg = ws_config();
    assert_eq!(raised_cfg.max_message_size, Some(256 * mib));
    assert_eq!(raised_cfg.max_frame_size, Some(256 * mib));

    crate::launcher::set_http_body_limit_bytes(16 * mib);
    let clamped_low = ws_config();
    assert_eq!(clamped_low.max_message_size, Some(32 * mib));
    assert_eq!(clamped_low.max_frame_size, Some(32 * mib));
}

#[tokio::test]
async fn helper_ws_logs_sanitized_message_too_long_and_sends_size_close_frame() {
    if isolated("helper_ws_logs_sanitized_message_too_long_and_sends_size_close_frame").await {
        return;
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));
    let log_path = _fixture.temp.path().join("ws-diag.log");
    let previous_log = crate::diagnostic_log::swap_diagnostic_log_path_for_tests(Some(log_path.clone()));

    let server_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_listener.local_addr().unwrap();
    let limit = 64 * 1024;
    let server = tokio::spawn(async move {
        let (mut stream, _) = server_listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let read_ahead = buf[header_end..].to_vec();
        let result = handle_with_limit(
            &mut stream,
            &headers,
            read_ahead,
            "/v1/responses",
            crate::launcher::ProxyOpener::Legacy,
            limit,
        )
        .await;
        let _ = stream.shutdown().await;
        result
    });

    // 用真实双分片帧（每帧 40 KiB ≤ 64 KiB 单帧上限，累计 80 KiB > 64 KiB 总消息上限）
    // 验证分帧累计超限时同样触发 MessageTooLong、发送 1009 关闭帧并记录脱敏诊断日志。
    use tokio_tungstenite::tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    };
    let request = format!("ws://{server_addr}/v1/responses")
        .into_client_request()
        .unwrap();
    let (mut client_ws, response) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(response.status(), 101);

    let secret_marker = "SECRET_PAYLOAD_SHOULD_NOT_BE_LOGGED";
    let mut part1 = format!(
        "{{\"type\":\"response.create\",\"model\":\"ws-model\",\"input\":\"{secret_marker}"
    );
    part1.push_str(&"x".repeat(40 * 1024 - part1.len()));
    let part2 = format!("{}\"}}", "y".repeat(40 * 1024));
    let _ = client_ws
        .send(Message::Frame(Frame::message(
            part1.into_bytes(),
            OpCode::Data(Data::Text),
            false,
        )))
        .await;
    let _ = client_ws
        .send(Message::Frame(Frame::message(
            part2.into_bytes(),
            OpCode::Data(Data::Continue),
            true,
        )))
        .await;

    let close_code = loop {
        match tokio::time::timeout(Duration::from_secs(5), client_ws.next()).await {
            Ok(Some(Ok(Message::Close(Some(frame))))) => break Some(frame.code),
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(_))) | Ok(None) | Err(_) => break None,
        }
    };
    let server_result = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server task timed out")
        .unwrap();
    assert!(server_result.is_err(), "exceeding limit must fail server read");
    assert_eq!(close_code, Some(CloseCode::Size), "client should receive 1009 CloseCode::Size");

    let _ = crate::diagnostic_log::flush_diagnostic_log();
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(previous_log);
    let logs = std::fs::read_to_string(&log_path).expect("read diagnostic log");
    assert!(
        logs.contains("helper.responses_websocket_read_error"),
        "expected structured ws read error log, got: {logs}"
    );
    assert!(logs.contains("\"errorKind\":\"message_too_long\""), "{logs}");
    assert!(logs.contains("\"direction\":\"client\""), "{logs}");
    assert!(logs.contains("\"messageBytes\":"), "{logs}");
    assert!(logs.contains("\"limitBytes\":65536"), "{logs}");
    assert!(
        !logs.contains(secret_marker),
        "diagnostic log must never include payload content: {logs}"
    );
}

/// 按固定节拍限速读取字节的模拟流，用于快速回归慢速上行（持续写入但总耗时超过单次停滞阈值）。
struct ThrottledReadStream {
    inner: tokio::io::DuplexStream,
    max_chunk: usize,
    delay: Duration,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl ThrottledReadStream {
    fn new(inner: tokio::io::DuplexStream, max_chunk: usize, delay: Duration) -> Self {
        Self {
            inner,
            max_chunk,
            delay,
            sleep: None,
        }
    }
}

impl AsyncRead for ThrottledReadStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if let Some(sleep) = self.sleep.as_mut() {
            match sleep.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(()) => self.sleep = None,
            }
        }
        let max_len = buf.remaining().min(self.max_chunk);
        let mut temp = vec![0u8; max_len];
        let mut sub = ReadBuf::new(&mut temp);
        match Pin::new(&mut self.inner).poll_read(cx, &mut sub) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => {
                let filled = sub.filled();
                buf.put_slice(filled);
                if !filled.is_empty() && !self.delay.is_zero() {
                    self.sleep = Some(Box::pin(tokio::time::sleep(self.delay)));
                }
                Poll::Ready(Ok(()))
            }
        }
    }
}

impl AsyncWrite for ThrottledReadStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 写入立即返回 BrokenPipe 的模拟流，用于确定性验证 write_error 分类与诊断详情。
struct FailingWriteStream {
    inner: tokio::io::DuplexStream,
}

impl AsyncRead for FailingWriteStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for FailingWriteStream {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
        _buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Ready(Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "simulated upstream write broken pipe",
        )))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn upstream_slow_uplink_making_progress_completes_past_stall_timeout() {
    // 4 KiB 缓冲 + 上游每 35ms 仅读 4 KiB，发送 64 KiB 总耗时 > 500ms（约 3 倍于 180ms 停滞阈值），
    // 且上传中途上游发 Ping，验证按写入进度续期不会误判超时，且能正常收到响应。
    let (client_io, server_io) = tokio::io::duplex(4 * 1024);
    let client_ws = WebSocketStream::from_raw_socket(
        ProgressStream::new(client_io),
        Role::Client,
        Some(ws_config()),
    )
    .await;
    let server_ws = WebSocketStream::from_raw_socket(
        ThrottledReadStream::new(server_io, 4 * 1024, Duration::from_millis(35)),
        Role::Server,
        Some(ws_config()),
    )
    .await;

    let payload_text = format!(
        r#"{{"type":"response.create","input":"{}"}}"#,
        "a".repeat(64 * 1024)
    );
    let expected = payload_text.clone();
    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(8);
    let conn = start_connection_with_stall_timeout(
        "slow-progress".into(),
        client_ws,
        events_tx,
        Duration::from_millis(180),
    );

    let server_task = tokio::spawn(async move {
        let mut server_ws = server_ws;
        server_ws
            .send(Message::Ping(b"keepalive".to_vec().into()))
            .await
            .unwrap();
        let mut got_text = None;
        while let Some(frame) = server_ws.next().await {
            match frame.unwrap() {
                Message::Text(text) => {
                    got_text = Some(text.to_string());
                    break;
                }
                Message::Pong(_) => {}
                other => panic!("unexpected server frame: {other:?}"),
            }
        }
        assert_eq!(got_text.as_deref(), Some(expected.as_str()));
        server_ws
            .send(Message::Text(completed("slow-ok", "").to_string().into()))
            .await
            .unwrap();
    });

    let started = Instant::now();
    conn.sender
        .send(Message::Text(payload_text.into()))
        .await
        .unwrap();

    match tokio::time::timeout(Duration::from_secs(5), events_rx.recv())
        .await
        .unwrap()
        .unwrap()
    {
        UpstreamEvent::Frame(id, Message::Text(text)) => {
            assert_eq!(id, "slow-progress");
            let value: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(value["type"], "response.completed");
            assert_eq!(value["response"]["id"], "slow-ok");
        }
        other => panic!(
            "slow uplink with active write progress should not close, got {:?}",
            match other {
                UpstreamEvent::Closed(id, reason) => format!("Closed({id}, {reason:?})"),
                UpstreamEvent::Frame(id, _) => format!("Frame({id})"),
            }
        ),
    }
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "test should actually span past the 180ms stall timeout (elapsed={:?})",
        started.elapsed()
    );
    server_task.await.unwrap();
    drop(conn);
}

#[tokio::test]
async fn upstream_send_stall_times_out_with_structured_diagnostic_and_no_body() {
    let (client_io, _server_io_stalled) = tokio::io::duplex(4 * 1024);
    let client_ws = WebSocketStream::from_raw_socket(
        ProgressStream::new(client_io),
        Role::Client,
        Some(ws_config()),
    )
    .await;
    let secret = "SENSITIVE_BASE64_IMAGE_PAYLOAD_NEVER_LOG";
    let payload_text = format!(
        r#"{{"type":"response.create","input":"{}{}"}}"#,
        secret,
        "z".repeat(64 * 1024)
    );
    let expected_bytes = payload_text.len();

    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(8);
    let conn = start_connection_with_stall_timeout(
        "stalled-1".into(),
        client_ws,
        events_tx,
        Duration::from_millis(160),
    );
    conn.sender
        .send(Message::Text(payload_text.into()))
        .await
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(3), events_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let UpstreamEvent::Closed(id, reason) = event else {
        panic!("expected stalled send to emit Closed(SendTimeout)");
    };
    assert_eq!(id, "stalled-1");
    match &reason {
        UpstreamCloseReason::SendTimeout {
            message_bytes,
            bytes_written,
            elapsed_ms,
            stall_timeout_ms,
        } => {
            assert_eq!(*message_bytes, expected_bytes);
            assert!(*bytes_written > 0 && (*bytes_written as usize) < expected_bytes);
            assert!(*elapsed_ms >= 140, "elapsed_ms={elapsed_ms}");
            assert_eq!(*stall_timeout_ms, 160);
        }
        other => panic!("expected SendTimeout, got {other:?}"),
    }
    let detail = reason.diagnostic_detail().unwrap();
    assert_eq!(detail["reason"], "send_timeout");
    assert_eq!(detail["duringSend"], true);
    assert_eq!(detail["messageBytes"], expected_bytes);
    assert_eq!(detail["stallTimeoutMs"], 160);
    assert!(!detail.to_string().contains(secret));
    assert!(!reason.request_log_detail().contains(secret));
    assert!(reason.request_log_detail().contains("send_timeout"));
    assert!(reason.client_message().contains("发送超时"));
    drop(conn);
}

#[tokio::test]
async fn upstream_write_error_reports_distinct_reason_and_io_kind() {
    let (client_io, _server_io) = tokio::io::duplex(4 * 1024);
    let client_ws = WebSocketStream::from_raw_socket(
        ProgressStream::new(FailingWriteStream { inner: client_io }),
        Role::Client,
        Some(ws_config()),
    )
    .await;
    let payload_text = r#"{"type":"response.create","input":"write-fail-body"}"#;
    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(8);
    let conn = start_connection_with_stall_timeout(
        "write-err-1".into(),
        client_ws,
        events_tx,
        Duration::from_millis(500),
    );
    conn.sender
        .send(Message::Text(payload_text.into()))
        .await
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(3), events_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let UpstreamEvent::Closed(id, reason) = event else {
        panic!("expected write error to emit Closed(WriteError)");
    };
    assert_eq!(id, "write-err-1");
    match &reason {
        UpstreamCloseReason::WriteError {
            error_kind,
            io_kind,
            message_bytes,
            stall_timeout_ms,
            ..
        } => {
            assert_eq!(*error_kind, "io");
            assert_eq!(io_kind.as_deref(), Some("BrokenPipe"));
            assert_eq!(*message_bytes, payload_text.len());
            assert_eq!(*stall_timeout_ms, 500);
        }
        other => panic!("expected WriteError, got {other:?}"),
    }
    let detail = reason.diagnostic_detail().unwrap();
    assert_eq!(detail["reason"], "write_error");
    assert_eq!(detail["ioKind"], "BrokenPipe");
    assert!(!detail.to_string().contains("write-fail-body"));
    assert!(reason.client_message().contains("写入失败"));
    drop(conn);
}

#[tokio::test]
async fn upstream_remote_close_reports_close_code_distinct_from_timeout() {
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    let (client_io, server_io) = tokio::io::duplex(4 * 1024);
    let client_ws = WebSocketStream::from_raw_socket(
        ProgressStream::new(client_io),
        Role::Client,
        Some(ws_config()),
    )
    .await;
    let mut server_ws =
        WebSocketStream::from_raw_socket(server_io, Role::Server, Some(ws_config())).await;
    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(8);
    let conn = start_connection_with_stall_timeout(
        "remote-close-1".into(),
        client_ws,
        events_tx,
        Duration::from_millis(500),
    );

    server_ws
        .send(Message::Close(Some(CloseFrame {
            code: CloseCode::Away,
            reason: "upstream restarting".into(),
        })))
        .await
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(3), events_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let UpstreamEvent::Closed(id, reason) = event else {
        panic!("expected remote close to emit Closed(RemoteClose)");
    };
    assert_eq!(id, "remote-close-1");
    assert_eq!(
        reason,
        UpstreamCloseReason::RemoteClose {
            close_code: Some(1001),
            eof: false,
            during_send: false,
            message_bytes: None,
            bytes_written: None,
            elapsed_ms: None,
        }
    );
    let detail = reason.diagnostic_detail().unwrap();
    assert_eq!(detail["reason"], "remote_close");
    assert_eq!(detail["closeCode"], 1001);
    assert_eq!(detail["eof"], false);
    assert!(reason.client_message().contains("连接已关闭"));
    drop(conn);
}

#[test]
fn upstream_send_stall_timeout_env_override_parses_and_clamps() {
    assert_eq!(
        resolve_upstream_send_stall_timeout(None),
        Duration::from_secs(30)
    );
    assert_eq!(
        resolve_upstream_send_stall_timeout(Some("90")),
        Duration::from_secs(90)
    );
    assert_eq!(
        resolve_upstream_send_stall_timeout(Some(" 120 ")),
        Duration::from_secs(120)
    );
    assert_eq!(
        resolve_upstream_send_stall_timeout(Some("1")),
        Duration::from_secs(5)
    );
    assert_eq!(
        resolve_upstream_send_stall_timeout(Some("99999")),
        Duration::from_secs(3_600)
    );
    assert_eq!(
        resolve_upstream_send_stall_timeout(Some("0")),
        Duration::from_secs(30)
    );
    assert_eq!(
        resolve_upstream_send_stall_timeout(Some("not-a-number")),
        Duration::from_secs(30)
    );
}

#[test]
fn websocket_usage_limit_errors_map_to_429_quota_exhausted_without_misclassifying_502() {
    use crate::gateway::key_pool::{FailureClass, classify_failure};

    let quota_cases = [
        (
            json!({
                "type": "response.failed",
                "response": {
                    "status": "failed",
                    "error": {
                        "type": "usage_limit_reached",
                        "resets_in_seconds": 3600
                    }
                }
            }),
            FailureClass::QuotaExhausted {
                reset_after: Some(Duration::from_secs(3600)),
            },
        ),
        (
            json!({
                "type": "response.failed",
                "response": {
                    "status": "failed",
                    "error": {
                        "code": "usage_limit_reached",
                        "message": "The usage limit has been reached"
                    }
                }
            }),
            FailureClass::QuotaExhausted { reset_after: None },
        ),
        (
            json!({
                "type": "response.failed",
                "response": {
                    "status": "failed",
                    "error": {
                        "type": "usage_limit_exceeded"
                    }
                }
            }),
            FailureClass::QuotaExhausted { reset_after: None },
        ),
        (
            json!({
                "type": "error",
                "error": {
                    "type": "subscription_sharing_usage_limit_exceeded"
                }
            }),
            FailureClass::QuotaExhausted { reset_after: None },
        ),
        (
            json!({
                "type": "error",
                "status": 429,
                "error": {
                    "type": "usage_limit_reached",
                    "resets_in_seconds": 1800
                }
            }),
            FailureClass::QuotaExhausted {
                reset_after: Some(Duration::from_secs(1800)),
            },
        ),
    ];

    for (event, expected) in quota_cases {
        let status = error_status(&event);
        assert_eq!(status, 429, "expected 429 for {event}");
        let error = event.pointer("/response/error").unwrap_or(&event["error"]);
        let class = classify_failure(
            status,
            &reqwest::header::HeaderMap::new(),
            json!({"error": error}).to_string().as_bytes(),
        );
        assert_eq!(class, expected, "unexpected classification for {event}");
    }

    // 普通上游 502 / server_error 不得误判为 429 或长时间额度冷却。
    let server_err = json!({
        "type": "response.failed",
        "response": {
            "status": "failed",
            "error": {
                "type": "server_error",
                "code": "server_error",
                "message": "Bad gateway"
            }
        }
    });
    assert_eq!(error_status(&server_err), 502);
    assert_eq!(
        classify_failure(
            error_status(&server_err),
            &reqwest::header::HeaderMap::new(),
            json!({"error": server_err.pointer("/response/error").unwrap()})
                .to_string()
                .as_bytes(),
        ),
        FailureClass::ServerError
    );
}

#[tokio::test]
async fn gateway_ws_usage_limit_exhausted_fails_over_and_avoids_account_across_sessions() {
    if isolated("gateway_ws_usage_limit_exhausted_fails_over_and_avoids_account_across_sessions")
        .await
    {
        return;
    }
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_c = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-sub-a");
    relay_a["name"] = json!("Sub A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-sub-b");
    relay_b["name"] = json!("Sub B");
    let mut relay_c = profile(listener_c.local_addr().unwrap());
    relay_c["id"] = json!("ws-sub-c");
    relay_c["name"] = json!("Sub C");

    let fixture = Fixture::with_profiles(vec![relay_a.clone(), relay_b.clone(), relay_c.clone()]);
    let log_path = fixture.temp.path().join("diag-ws-quota.log");
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(Some(log_path.clone()));

    let settings: GatewaySettings = serde_json::from_value(json!({
        "version": 3,
        "responsesWebsocket": true,
        "autoModels": true,
        "autoGroups": {
            "ws-model": {
                "mode": "weighted",
                "sticky": "cache",
                "memberOrder": ["ws-sub-a", "ws-sub-b", "ws-sub-c"],
                "memberWeights": { "ws-sub-a": 100, "ws-sub-b": 1, "ws-sub-c": 1 }
            }
        },
        "bindings": {
            "codex": {
                "enabled": true,
                "model": "ws-model",
                "token": "local-test"
            }
        },
        "providers": [
            { "relay": relay_a, "enabled": true, "keyConcurrency": 2 },
            { "relay": relay_b, "enabled": true, "keyConcurrency": 2 },
            { "relay": relay_c, "enabled": true, "keyConcurrency": 2 }
        ]
    }))
    .unwrap();
    GatewayStore::default().save(&settings).unwrap();

    let hits_a = Arc::new(AtomicUsize::new(0));
    let hits_bc = Arc::new(AtomicUsize::new(0));

    let hits_a_srv = hits_a.clone();
    let upstream_a = tokio::spawn(async move {
        let (socket, _) = listener_a.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        // 首次成功，建立正常基线。
        let _ = next(&mut ws).await;
        hits_a_srv.fetch_add(1, Ordering::SeqCst);
        send(&mut ws, completed("resp-a-ok", "")).await;

        // 第二次立即返回不带顶层 status 的 usage_limit_reached。
        let _ = next(&mut ws).await;
        hits_a_srv.fetch_add(1, Ordering::SeqCst);
        send(
            &mut ws,
            json!({
                "type": "response.failed",
                "response": {
                    "status": "failed",
                    "error": {
                        "type": "usage_limit_reached",
                        "resets_in_seconds": 3600
                    }
                }
            }),
        )
        .await;

        // 若有错误重试再次命中 A，继续计次并返回失败，供测试断言暴露。
        while let Ok(Some(Ok(Message::Text(_)))) =
            tokio::time::timeout(Duration::from_millis(500), ws.next()).await
        {
            hits_a_srv.fetch_add(1, Ordering::SeqCst);
            send(
                &mut ws,
                json!({
                    "type": "response.failed",
                    "response": {
                        "status": "failed",
                        "error": {
                            "type": "usage_limit_reached",
                            "resets_in_seconds": 3600
                        }
                    }
                }),
            )
            .await;
        }
    });

    let spawn_healthy = |listener: tokio::net::TcpListener, tag: &'static str, counter: Arc<AtomicUsize>| {
        tokio::spawn(async move {
            loop {
                let Ok(Ok((socket, _))) =
                    tokio::time::timeout(Duration::from_secs(3), listener.accept()).await
                else {
                    break;
                };
                let counter = counter.clone();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                    while let Some(Ok(Message::Text(_))) = ws.next().await {
                        let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                        send(&mut ws, completed(&format!("resp-{tag}-{n}"), "")).await;
                    }
                });
            }
        })
    };
    let upstream_b = spawn_healthy(listener_b, "b", hits_bc.clone());
    let upstream_c = spawn_healthy(listener_c, "c", hits_bc.clone());

    let (url, task) = helper(3).await;
    let auth = [("authorization", "Bearer local-test".into())];

    // 会话 1：先在 A 成功，再发独立请求触发 A 额度耗尽并在本轮安全切到 B/C。
    let mut ws1 = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;
    let mut req1 = create("");
    req1["prompt_cache_key"] = json!("session-1");
    send(&mut ws1, req1.clone()).await;
    assert_eq!(next(&mut ws1).await["response"]["id"], "resp-a-ok");

    send(&mut ws1, req1).await;
    let failover_reply = next(&mut ws1).await;
    assert_eq!(
        failover_reply["type"], "response.completed",
        "当前独立请求遇到未输出前的 usage_limit_reached 应安全切到下一候选，实际收到: {failover_reply}"
    );
    ws1.close(None).await.unwrap();
    drop(ws1);

    // 会话 2 和会话 3：独立请求，均不得再命中 A。
    for session in ["session-2", "session-3"] {
        let mut ws = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;
        let mut req = create("");
        req["prompt_cache_key"] = json!(session);
        send(&mut ws, req).await;
        let reply = next(&mut ws).await;
        assert_eq!(
            reply["type"], "response.completed",
            "{session} 应直接避开已耗尽的 A 并成功，实际收到: {reply}"
        );
        ws.close(None).await.unwrap();
        drop(ws);
    }

    finish(task).await;
    upstream_a.abort();
    upstream_b.abort();
    upstream_c.abort();

    assert_eq!(
        hits_a.load(Ordering::SeqCst),
        2,
        "A 只应被命中 1 次成功 + 1 次额度耗尽，后续会话不应再命中 A"
    );
    assert_eq!(
        hits_bc.load(Ordering::SeqCst),
        3,
        "故障转移 + 2 个后续独立会话共 3 次请求应由 B/C 完成"
    );

    let key_a = crate::gateway::key_pool::expand_keys(
        &GatewayStore::default().load().unwrap().providers[0].relay,
    )[0]
    .key
    .clone();
    let remaining =
        crate::gateway::key_pool::cooling_remaining(&key_a, "ws-model", Instant::now());
    assert!(
        remaining.is_some_and(|dur| dur > Duration::from_secs(3500)),
        "A 应按 resets_in_seconds=3600 进入额度冷却，实际: {remaining:?}"
    );

    let _ = crate::diagnostic_log::flush_diagnostic_log();
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(None);
    let logs = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        logs.contains("gateway.ws_upstream_failed")
            && logs.contains("\"failureClass\":\"quota_exhausted\"")
            && logs.contains("\"errorType\":\"usage_limit_reached\""),
        "诊断日志应记录脱敏后的错误类型、失败分类与冷却信息，实际: {logs}"
    );
}

#[tokio::test]
async fn gateway_ws_usage_limit_after_partial_output_does_not_duplicate_and_cools_down_next_session() {
    if isolated(
        "gateway_ws_usage_limit_after_partial_output_does_not_duplicate_and_cools_down_next_session",
    )
    .await
    {
        return;
    }
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-partial-a");
    relay_a["name"] = json!("Partial A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-partial-b");
    relay_b["name"] = json!("Partial B");

    let fixture = Fixture::with_profiles(vec![relay_a.clone(), relay_b.clone()]);
    fixture.gateway_profiles(vec![relay_a, relay_b]);

    let hits_a = Arc::new(AtomicUsize::new(0));
    let hits_b = Arc::new(AtomicUsize::new(0));

    let hits_a_srv = hits_a.clone();
    let upstream_a = tokio::spawn(async move {
        let (socket, _) = listener_a.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let _ = next(&mut ws).await;
        hits_a_srv.fetch_add(1, Ordering::SeqCst);
        send(
            &mut ws,
            json!({"type":"response.created","response":{"id":"resp-partial-1","status":"in_progress"}}),
        )
        .await;
        send(
            &mut ws,
            json!({"type":"response.output_text.delta","delta":"partial output"}),
        )
        .await;
        send(
            &mut ws,
            json!({
                "type": "response.failed",
                "response": {
                    "id": "resp-partial-1",
                    "status": "failed",
                    "error": {
                        "code": "usage_limit_reached",
                        "message": "The usage limit has been reached"
                    }
                }
            }),
        )
        .await;
        // 保持监听存活：若后续会话仍误命中 A，则会收到第二次 usage_limit_reached 并暴露问题。
        while let Ok(Ok((socket, _))) =
            tokio::time::timeout(Duration::from_secs(3), listener_a.accept()).await
        {
            let hits_a_conn = hits_a_srv.clone();
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                while let Some(Ok(Message::Text(_))) = ws.next().await {
                    hits_a_conn.fetch_add(1, Ordering::SeqCst);
                    send(
                        &mut ws,
                        json!({
                            "type": "response.failed",
                            "response": {
                                "status": "failed",
                                "error": {
                                    "code": "usage_limit_reached",
                                    "message": "The usage limit has been reached"
                                }
                            }
                        }),
                    )
                    .await;
                }
            });
        }
    });

    let hits_b_srv = hits_b.clone();
    let upstream_b = tokio::spawn(async move {
        let (socket, _) = listener_b.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let _ = next(&mut ws).await;
        hits_b_srv.fetch_add(1, Ordering::SeqCst);
        send(&mut ws, completed("resp-b-next", "")).await;
        let _ = ws.next().await;
    });

    let (url, task) = helper(2).await;
    let auth = [("authorization", "Bearer local-test".into())];

    // 会话 1 已转发部分输出后收到 usage_limit_reached：必须原样透传失败，绝不重复切到 B 执行。
    let mut ws1 = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;
    send(&mut ws1, create("")).await;
    assert_eq!(next(&mut ws1).await["type"], "response.created");
    assert_eq!(next(&mut ws1).await["type"], "response.output_text.delta");
    let failed = next(&mut ws1).await;
    assert_eq!(failed["type"], "response.failed");
    assert_eq!(
        hits_b.load(Ordering::SeqCst),
        0,
        "已有输出后不得重复在 B 执行本次请求"
    );
    ws1.close(None).await.unwrap();
    drop(ws1);

    // 会话 2 独立请求：必须避开已耗尽的 A，直接命中 B。
    let mut ws2 = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;
    send(&mut ws2, create("")).await;
    let reply = next(&mut ws2).await;
    assert_eq!(reply["response"]["id"], "resp-b-next");
    ws2.close(None).await.unwrap();
    drop(ws2);

    finish(task).await;
    upstream_a.abort();
    finish(upstream_b).await;
    assert_eq!(hits_a.load(Ordering::SeqCst), 1);
    assert_eq!(hits_b.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn gateway_ws_continuation_on_exhausted_account_returns_previous_response_not_found_and_recovers() {
    if isolated(
        "gateway_ws_continuation_on_exhausted_account_returns_previous_response_not_found_and_recovers",
    )
    .await
    {
        return;
    }
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-cont-a");
    relay_a["name"] = json!("Cont A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-cont-b");
    relay_b["name"] = json!("Cont B");

    let fixture = Fixture::with_profiles(vec![relay_a.clone(), relay_b.clone()]);
    fixture.gateway_profiles(vec![relay_a, relay_b]);

    let upstream_a = tokio::spawn(async move {
        let (socket, _) = listener_a.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let first = next(&mut ws).await;
        assert!(first.get("previous_response_id").is_none());
        send(&mut ws, completed("resp-a-base", "")).await;

        let second = next(&mut ws).await;
        assert_eq!(second["previous_response_id"], "resp-a-base");
        send(
            &mut ws,
            json!({
                "type": "response.failed",
                "response": {
                    "status": "failed",
                    "error": {
                        "type": "usage_limit_reached",
                        "resets_in_seconds": 3600
                    }
                }
            }),
        )
        .await;
        // 保持与 A 的 WS 连接存活：验证即使底层连接未断，续接已耗尽账号仍返回 previous_response_not_found。
        while let Ok(Some(Ok(Message::Text(_)))) =
            tokio::time::timeout(Duration::from_secs(3), ws.next()).await
        {
            send(
                &mut ws,
                json!({
                    "type": "response.failed",
                    "response": {
                        "status": "failed",
                        "error": {
                            "type": "usage_limit_reached",
                            "resets_in_seconds": 3600
                        }
                    }
                }),
            )
            .await;
        }
    });

    let upstream_b = tokio::spawn(async move {
        let (socket, _) = listener_b.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let req = next(&mut ws).await;
        assert!(
            req.get("previous_response_id").is_none(),
            "B 绝不能收到属于 A 的 previous_response_id: {req}"
        );
        send(&mut ws, completed("resp-b-recovered", "")).await;
        let _ = ws.next().await;
    });

    let (url, task) = helper(1).await;
    let auth = [("authorization", "Bearer local-test".into())];
    let mut ws = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;

    // 第 1 轮在 A 成功。
    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "resp-a-base");

    // 第 2 轮带 previous_response_id 在 A 首次触发额度耗尽：组内仍有可用候选 B，
    // 不得跨账号直接复用旧响应 ID，直接回 previous_response_not_found 引导客户端重发完整上下文，且不触发 HTTP 回退。
    let mut cont = create("");
    cont["previous_response_id"] = json!("resp-a-base");
    send(&mut ws, cont.clone()).await;
    let first_lost = next(&mut ws).await;
    assert_eq!(first_lost["status"], 400, "{first_lost}");
    assert_eq!(first_lost["error"]["code"], "previous_response_not_found", "{first_lost}");
    assert_eq!(first_lost["error"]["param"], "previous_response_id", "{first_lost}");
    assert!(!http_fallback_active(), "额度冷却不得误触发全局 WS HTTP 回退");

    // 第 3 轮若客户端仍携带旧的 previous_response_id：依然返回 previous_response_not_found，不重复命中已冷却的 A。
    send(&mut ws, cont).await;
    let lost = next(&mut ws).await;
    assert_eq!(lost["status"], 400, "{lost}");
    assert_eq!(lost["error"]["code"], "previous_response_not_found", "{lost}");
    assert!(!http_fallback_active(), "额度冷却不得误触发全局 WS HTTP 回退");

    // 第 4 轮客户端按约定重发完整上下文（不带 previous_response_id）：自动切到 B 成功。
    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "resp-b-recovered");

    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    upstream_a.abort();
    finish(upstream_b).await;
}

#[tokio::test]
async fn gateway_ws_all_candidates_exhausted_returns_429_without_http_fallback() {
    if isolated("gateway_ws_all_candidates_exhausted_returns_429_without_http_fallback").await {
        return;
    }
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-all-a");
    relay_a["name"] = json!("All A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-all-b");
    relay_b["name"] = json!("All B");

    // 仅将两个供应商注册到网关，避免 settings.json 中的直连配置同步出额外重复副本。
    let fixture = Fixture::with_profiles(vec![]);
    fixture.gateway_profiles(vec![relay_a, relay_b]);

    let spawn_exhausted = |listener: tokio::net::TcpListener| {
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let _ = next(&mut ws).await;
            send(
                &mut ws,
                json!({
                    "type": "response.failed",
                    "response": {
                        "status": "failed",
                        "error": {
                            "type": "usage_limit_reached",
                            "resets_in_seconds": 3600
                        }
                    }
                }),
            )
            .await;
            let _ = tokio::time::timeout(Duration::from_secs(3), ws.next()).await;
        })
    };
    let upstream_a = spawn_exhausted(listener_a);
    let upstream_b = spawn_exhausted(listener_b);

    let (url, task) = helper(2).await;
    let auth = [("authorization", "Bearer local-test".into())];

    // 会话 1：A 耗尽 → 切到 B 也耗尽 → 客户端拿到最终的 response.failed。
    let mut ws1 = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;
    send(&mut ws1, create("")).await;
    let fail = next(&mut ws1).await;
    assert_eq!(fail["type"], "response.failed", "{fail}");
    ws1.close(None).await.unwrap();
    drop(ws1);

    // 会话 2：全部候选都在长冷却，必须返回明确 429 gateway_keys_cooling，绝不误触发全局 HTTP 回退。
    let mut ws2 = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;
    send(&mut ws2, create("")).await;
    let cooling = next(&mut ws2).await;
    assert_eq!(cooling["type"], "error", "{cooling}");
    assert_eq!(cooling["status"], 429, "{cooling}");
    assert_eq!(cooling["error"]["code"], "gateway_keys_cooling", "{cooling}");
    assert!(!http_fallback_active(), "全部冷却不得误触发全局 HTTP 回退");
    ws2.close(None).await.unwrap();
    drop(ws2);

    finish(task).await;
    upstream_a.abort();
    upstream_b.abort();
}

mod continuation_quota;
mod lifecycle;
mod origin;
