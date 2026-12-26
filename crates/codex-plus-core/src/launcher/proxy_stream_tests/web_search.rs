use super::common::{
    assert_no_summary_fallback_marker, assert_summary_fallback_marker, completed_response_from_sse,
};
use super::helpers::{
    assert_transient_followup_diagnostic, sse_chat_answer, sse_chat_search_call,
    web_search_diagnostic_events,
};
use crate::launcher::web_search_stream::WebSearchTestRetryDelayGuard;
use crate::launcher::{ProxyRequestLog, proxy_stream::deliver_http_stream, read_http_request};
use crate::protocol_proxy::response_compatibility_tests::{
    non_stream_search_call_response, non_stream_text_response,
};
use crate::protocol_proxy::{
    ProxySessionHeaders, UpstreamProxyResponse, UpstreamWireApi, WebSearchExecutionContext,
    chat_completions_url, execute_web_search_round,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

static WEB_SEARCH_DIAGNOSTIC_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

async fn deliver_search_fixture(
    writer: &mut tokio::net::TcpStream,
    upstream: &mut UpstreamProxyResponse,
    context: WebSearchExecutionContext,
    session_headers: ProxySessionHeaders<'_>,
) -> anyhow::Result<Option<String>> {
    let request = context.original_request.clone();
    upstream.web_search_context = Some(Box::new(context));
    let mut log = ProxyRequestLog::begin_with("POST", "/responses", Some(&request), None, true);
    log.record_upstream(upstream);
    crate::launcher::write_http_stream_headers(writer, "200 OK", "text/event-stream").await?;
    let (failure, _) = deliver_http_stream(
        writer, upstream, "/responses", Some(&request), session_headers, false, &mut log,
    ).await?;
    assert_eq!(log.entry.success, failure.is_none());
    Ok(failure)
}

fn live_fixture(response: reqwest::Response, base: &str) -> UpstreamProxyResponse {
    use crate::settings::{BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider};
    let mut upstream = crate::launcher::final_response_gateway_tests::final_upstream();
    upstream.wire_api = UpstreamWireApi::ChatCompletions;
    upstream.response = Some(response);
    let mut settings = BackendSettings::default();
    settings.web_search.enabled = true;
    settings.web_search.provider = WebSearchProvider::Exa;
    settings.web_search.exa_api_key = "fixture".into();
    upstream.web_search_context = Some(Box::new(WebSearchExecutionContext {
        rotation: Default::default(),
        relay: RelayProfile {
            base_url: format!("{base}/v1"),
            api_key: "fixture".into(),
            protocol: RelayProtocol::ChatCompletions,
            ..RelayProfile::default()
        },
        endpoint: format!("{base}/v1/chat/completions"),
        chat_request: serde_json::json!({
            "model":"fixture-model","stream":true,"messages":[{"role":"user","content":"hi"}],
            "tools":[{"type":"function","function":{"name":"web_search","parameters":{"type":"object"}}}]
        }),
        original_request: serde_json::json!({
            "model":"fixture-model","input":"hi","stream":true,"tools":[{"type":"web_search"}]
        }),
        settings,
        original_user_agent: None,
        beta_features: None,
        search_endpoint: Some(format!("{base}/search")),
    }));
    upstream
}

// 由调用方持有上游连接，可以在只收到响应头或部分正文时让流一直停住。
async fn open_sse(body: &str) -> (reqwest::Response, tokio::net::TcpStream) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/stream", listener.local_addr().unwrap());
    let send = reqwest::Client::builder().no_proxy().build().unwrap().get(url).send();
    let (response, socket) = tokio::join!(send, serve_open_sse(&listener, body));
    (response.unwrap(), socket)
}

async fn serve_open_sse(listener: &tokio::net::TcpListener, body: &str) -> tokio::net::TcpStream {
    let (mut socket, _) = listener.accept().await.unwrap();
    read_http_request(&mut socket).await.unwrap();
    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await.unwrap();
    socket.write_all(body.as_bytes()).await.unwrap();
    socket
}

async fn delivered(mut upstream: UpstreamProxyResponse) -> (String, ProxyRequestLog) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (mut writer, _) = listener.accept().await.unwrap();
    let request = upstream.web_search_context.as_ref().map(|ctx|ctx.original_request.clone());
    let mut log = ProxyRequestLog::begin_with("POST", "/responses", request.as_ref(), None, true);
    log.record_upstream(&upstream);
    let (failure, _) = deliver_http_stream(&mut writer, &mut upstream, "/responses", request.as_ref(),
        ProxySessionHeaders::default(), false, &mut log).await.unwrap();
    assert_eq!(failure, None);
    let mut body = String::new();
    client.read_to_string(&mut body).await.unwrap();
    (body, log)
}

const ANSWER: &str = concat!(
    "data: {\"id\":\"chatcmpl-answer\",\"choices\":[{\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":3,\"prompt_tokens_details\":{\"cached_tokens\":0}}}\n\n",
    "data: [DONE]\n\n"
);

#[tokio::test]
async fn http_stream_retains_usage_and_terminal_receipt_with_and_without_search() {
    crate::extension_gateway::with_codex_response_plan_for_tests(Some(vec![]), async {
        for search in [false, true] {
            let (response, _socket) = open_sse(ANSWER).await;
            let mut upstream = live_fixture(response, "http://127.0.0.1:1");
            if !search { upstream.web_search_context = None; }
            let (body, log) = tokio::time::timeout(std::time::Duration::from_secs(3), delivered(upstream))
                .await.expect("收到 [DONE] 后不应等待上游 EOF");
            assert_eq!(body.matches("event: response.completed").count(), 1);
            let usage = log.entry.usage.as_ref().unwrap();
            assert_eq!((usage.input_tokens, usage.output_tokens), (12, 3));
            assert!(usage.cached_tokens_known);
            assert_eq!(log.entry.stream_outcome.as_deref(), Some("ok"));
            assert_eq!(log.entry.final_response_evidence.as_deref(), Some(crate::request_log::FINAL_RESPONSE_EVIDENCE_V1));
            assert_eq!(log.entry.final_response_id.as_deref(), completed_response_from_sse(&body)["response"]["id"].as_str());
        }
    }).await;
}

#[tokio::test]
async fn search_accepts_unframed_done_after_stop_and_usage_at_clean_eof() {
    crate::extension_gateway::with_codex_response_plan_for_tests(Some(vec![]), async {
        let answer = ANSWER.trim_end().replace('\n', "\r\n");
        let (response, mut socket) = open_sse(&answer).await;
        socket.shutdown().await.unwrap();
        let (body, log) = delivered(live_fixture(response, "http://127.0.0.1:1")).await;
        assert_eq!(body.matches("event: response.completed").count(), 1);
        assert_eq!(log.entry.usage.as_ref().unwrap().input_tokens, 12);
    }).await;
}

#[tokio::test]
async fn done_without_chunked_trailer_preserves_usage_but_not_receipt() {
    crate::extension_gateway::with_codex_response_plan_for_tests(Some(vec![]), async {
        for search in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/stream", listener.local_addr().unwrap());
            let send = reqwest::Client::builder().no_proxy().build().unwrap().get(url).send();
            let serve = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                read_http_request(&mut socket).await.unwrap();
                let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
                socket.write_all(format!("{headers}{:x}\r\n{ANSWER}\r\n", ANSWER.len()).as_bytes()).await.unwrap();
                // 故意不发结束块，也不关闭连接。
                socket
            };
            let (response, _held) = tokio::join!(send, serve);
            let mut upstream = live_fixture(response.unwrap(), "http://127.0.0.1:1");
            if !search {
                upstream.web_search_context = None;
            }
            let (body, log) = tokio::time::timeout(std::time::Duration::from_secs(3), delivered(upstream))
                .await.expect("缺 HTTP 尾块时也应有界收尾");
            assert_eq!(body.matches("event: response.completed").count(), 1);
            assert!(!body.contains("response.failed"));
            assert_eq!(log.entry.usage.as_ref().unwrap().input_tokens, 12);
            assert!(log.entry.final_response_id.is_none());
            assert!(log.entry.final_response_evidence.is_none());
        }
    }).await;
}

async fn mock_search() -> wiremock::MockServer {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let server = MockServer::start().await;
    Mock::given(path("/search")).respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "results":[{"title":"result","url":"https://example.org","content":"result"}]
    }))).expect(1).mount(&server).await;
    server
}

async fn search_with_usage(
    search: &wiremock::MockServer,
    followup: &tokio::net::TcpListener,
) -> (UpstreamProxyResponse, tokio::net::TcpStream) {
    let call = sse_chat_search_call("chatcmpl-first", "call_first", "rust").replace(
        "data: [DONE]",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\ndata: [DONE]",
    );
    let (response, socket) = open_sse(&call).await;
    let mut upstream = live_fixture(response, &format!("http://{}", followup.local_addr().unwrap()));
    upstream.web_search_context.as_mut().unwrap().search_endpoint = Some(format!("{}/search", search.uri()));
    (upstream, socket)
}

#[tokio::test]
async fn web_search_retains_followup_usage_and_receipt_without_waiting_for_eof() {
    crate::extension_gateway::with_codex_response_plan_for_tests(Some(vec![]), async {
        let search = mock_search().await;
        let followup = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (upstream, _first) = search_with_usage(&search, &followup).await;
        // 两轮的连接都保持打开，确认 [DONE] 足以启动下一轮并完成最终交付。
        let ((body, log), _second) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(delivered(upstream), serve_open_sse(&followup, ANSWER))
        }).await.expect("搜索两轮都不应等待上游 EOF");
        assert!(body.contains("web_search_call"));
        assert!(body.contains("\"delta\":\"answer\""));
        assert_eq!(body.matches("event: response.completed").count(), 1);
        let usage = log.entry.usage.as_ref().unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (12, 3));
        assert_eq!(log.entry.stream_outcome.as_deref(), Some("ok"));
        assert_eq!(log.entry.final_response_evidence.as_deref(), Some(crate::request_log::FINAL_RESPONSE_EVIDENCE_V1));
        assert_eq!(log.entry.final_response_id.as_deref(), completed_response_from_sse(&body)["response"]["id"].as_str());
    }).await;
}

#[tokio::test]
async fn web_search_stream_filters_direct_search_and_buffered_events_and_finishes_once() {
    use wiremock::{Mock, ResponseTemplate, matchers::path};
    if crate::dsh_plugins::locate_node().is_none() { return; }
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("filter.mjs");
    std::fs::write(&script, r#"
export default async function* (context, next) {
    for await (const event of next()) {
        if (event.type === 'response.output_text.delta') event.delta = 'rewritten';
        yield event;
    }
    yield {type:'x.tail', text:context.path};
}"#).unwrap();
    let middleware = crate::user_scripts::ExtensionGatewayMiddleware {
        script, timeout_secs: 5, config: serde_json::json!({}), stage: "response".into(), order: 0,
    };
    let plan = vec![("filter".into(), middleware)];
    let server = mock_search().await;
    Mock::given(path("/v1/chat/completions")).respond_with(ResponseTemplate::new(200).set_body_raw(ANSWER, "text/event-stream"))
        .expect(1).mount(&server).await;
    crate::extension_gateway::with_codex_response_plan_for_tests(Some(plan.clone()), async {
        for case in ["direct", "search", "buffered"] {
            let call = sse_chat_search_call("chatcmpl-first", "call_first", "rust");
            let (response, socket) = open_sse(if case == "search" { &call } else { ANSWER }).await;
            drop(socket);
            let mut upstream = live_fixture(response, &server.uri());
            if case == "buffered" {
                upstream.web_search_context = None;
                upstream.response = None;
                upstream.wire_api = UpstreamWireApi::Responses;
                upstream.buffered_body = Some(b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"answer\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_buffered\",\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":3}}}\n\n".to_vec());
            }
            let (body, log) = delivered(upstream).await;
            assert!(body.contains("\"delta\":\"rewritten\""), "{case}: {body}");
            assert_eq!(body.matches("event: x.tail").count(), 1, "{case}: {body}");
            assert!(body.find("event: response.completed").unwrap() < body.find("event: x.tail").unwrap());
            assert_eq!(body.contains("web_search_call"), case == "search");
            assert_eq!(log.entry.usage.as_ref().unwrap().input_tokens, 12);
            assert!(log.entry.final_response_evidence.is_none());
            assert!(log.entry.final_response_id.is_none());
        }
    }).await;
    let filter = crate::extension_gateway::ResponseFilter::start_with(&plan, "/responses", None).await.unwrap();
    filter.release_worker().await;
}

#[derive(Default)]
struct Output(Vec<u8>);
impl crate::launcher::SseSink for Output {
    async fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.0.extend_from_slice(bytes);
        Ok(())
    }
}

#[tokio::test]
async fn web_search_headers_only_times_out_without_issuing_receipt() {
    use crate::launcher::{UpstreamWait, web_search_stream::forward_web_search_protocol_proxy_stream};
    use std::time::Duration;
    let (response, _socket) = open_sse("").await;
    let mut upstream = live_fixture(response, "http://127.0.0.1:1");
    let context = upstream.web_search_context.take().unwrap();
    let mut log = ProxyRequestLog::begin_with("POST", "/responses", None, None, true);
    log.record_upstream(&upstream);
    let mut sink = Output::default();
    let mut terminal = None;
    let wait = UpstreamWait { live_request_id: None, idle: Duration::from_millis(30) };
    let (failure, _, first) = tokio::time::timeout(Duration::from_secs(2), forward_web_search_protocol_proxy_stream(
        &mut sink, &mut upstream, context, ProxySessionHeaders::default(), wait, &mut terminal, &mut log,
    )).await.unwrap().unwrap();
    assert!(failure.unwrap().contains("空闲超时"));
    assert!(!log.entry.success && terminal.is_none() && first.is_none());
    assert!(String::from_utf8(sink.0).unwrap().contains("event: response.failed"));
}

#[tokio::test]
async fn web_search_followup_headers_only_times_out_and_preserves_first_usage() {
    use crate::launcher::{UpstreamWait, web_search_stream::forward_web_search_protocol_proxy_stream};
    use std::time::Duration;
    let search = mock_search().await;
    let followup = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut upstream, _first) = search_with_usage(&search, &followup).await;
    let context = upstream.web_search_context.take().unwrap();
    let mut log = ProxyRequestLog::begin_with("POST", "/responses", None, None, true);
    log.record_upstream(&upstream);
    let mut sink = Output::default();
    let mut terminal = None;
    let wait = UpstreamWait { live_request_id: None, idle: Duration::from_secs(2) };
    let mut forward = Box::pin(forward_web_search_protocol_proxy_stream(
        &mut sink, &mut upstream, context, ProxySessionHeaders::default(), wait, &mut terminal, &mut log,
    ));
    // 先确认搜索成功、第二段确实已发回响应头，避免前一阶段出错后一直等空监听器。
    let _second = tokio::select! {
        result = &mut forward => panic!("二段响应头发送前转发已结束：{result:?}"),
        socket = tokio::time::timeout(Duration::from_secs(10), serve_open_sse(&followup, "")) => {
            socket.expect("没有收到二段请求")
        }
    };
    let result = tokio::time::timeout(Duration::from_secs(5), forward)
        .await
        .expect("二段仅返回响应头时应触发空闲超时");
    assert!(result.unwrap().0.unwrap().contains("空闲超时"));
    assert!(!log.entry.success && terminal.is_none());
    let usage = log.entry.usage.as_ref().unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (10, 2));
    let body = String::from_utf8(sink.0).unwrap();
    assert_eq!(body.matches("event: response.failed").count(), 1);
    assert!(!body.contains("event: response.completed"));
}

#[tokio::test]
async fn web_search_cancels_by_live_id_during_first_provider_and_followup_reads() {
    use crate::request_log::{cancel_live_request, request_log_test_guard, running_requests};
    use std::time::Duration;
    let _guard = request_log_test_guard();
    let search = mock_search().await;
    for stage in ["headers", "provider", "followup"] {
        let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let call = sse_chat_search_call("chatcmpl-first", "call_first", "rust");
        let (response, _first) = open_sse(if stage == "headers" { "" } else { &call }).await;
        let mut upstream = live_fixture(response, &format!("http://{}", stalled.local_addr().unwrap()));
        if stage == "followup" {
            upstream.web_search_context.as_mut().unwrap().search_endpoint = Some(format!("{}/search", search.uri()));
        }
        let mut log = ProxyRequestLog::begin_with("POST", "/responses", None, Some("thread".into()), false);
        log.record_upstream(&upstream);
        let id = log.entry.id.clone();
        let mut sink = Output::default();
        let mut terminal = None;
        let forward = crate::launcher::forward_upstream_stream(
            &mut sink, &mut upstream, None, ProxySessionHeaders { thread_id: Some("thread"), ..Default::default() },
            Some("thread"), false, &mut terminal, &mut log,
        );
        let cancel = async {
            let _pending = if stage == "headers" {
                None
            } else {
                Some(serve_open_sse(&stalled, "").await)
            };
            tokio::task::yield_now().await;
            let row = running_requests().into_iter().find(|row| row.id == id).unwrap();
            assert_eq!(row.first_token_ms.is_some(), stage != "headers", "{stage}");
            assert!(cancel_live_request(&id));
            _pending
        };
        let (result, _held) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(forward, cancel) }).await.expect(stage);
        assert!(result.unwrap().0.unwrap().contains("手动取消"), "{stage}");
        assert!(!log.entry.success && terminal.is_none());
        assert_eq!(log.entry.status_code, 499, "{stage}");
        let body = String::from_utf8(sink.0).unwrap();
        assert_eq!(body.matches("event: response.failed").count(), 1, "{stage}");
        assert!(!body.contains("event: response.completed"));
        drop(log);
        assert!(!cancel_live_request(&id));
    }
}

#[tokio::test]
async fn cancelled_delivery_only_drains_a_failed_stream_and_respects_backpressure() {
    use crate::request_log::{cancel_live_request, request_log_test_guard};
    use std::io;
    let _guard = request_log_test_guard();
    let mut log = ProxyRequestLog::begin_with("POST", "/responses", None, None, false);
    assert!(cancel_live_request(&log.entry.id));
    let mut wrote = false;
    let error = log.deliver(async {
        wrote = true;
        Ok::<(), io::Error>(())
    }).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert!(!wrote);
    log.record_stream(Some("手动取消"), None, None);
    let stalled = std::future::pending::<io::Result<()>>();
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), log.deliver(stalled))
        .await.unwrap().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert!(!log.entry.success);
}

#[tokio::test]
async fn web_search_live_stream_preserves_reasoning_and_merges_followup() {
    use crate::settings::{
        BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider, WebSearchSettings,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _retry_delay = WebSearchTestRetryDelayGuard::disable();
    let search_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "title": "Codex result",
                "url": "https://example.com/codex",
                "content": "Codex content"
            }]
        })))
        .mount(&search_server)
        .await;

    let first_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-first\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"reasoning_content\":\"first thought\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_search\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Codex\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4,\"total_tokens\":14,\"completion_tokens_details\":{\"reasoning_tokens\":2}}}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .mount(&first_model_server)
        .await;

    let followup_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-final\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"content\":\"final answer\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3,\"total_tokens\":10,\"completion_tokens_details\":{\"reasoning_tokens\":5}}}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .mount(&followup_model_server)
        .await;

    let first_response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", first_model_server.uri()))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let relay = RelayProfile {
        base_url: format!("{}/v1", followup_model_server.uri()),
        api_key: "sk-upstream".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    };
    let mut upstream = UpstreamProxyResponse {
        status_code: 200,
        is_stream: true,
        content_type: "text/event-stream; charset=utf-8".to_string(),
        wire_api: UpstreamWireApi::ChatCompletions,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        response: Some(first_response),
        web_search_context: None,
        upstream_reasoning_included: false,
        stream_prefix: Vec::new(),
        request_trace: None,
        exec_adapted: false,
        exec_outcome: None,
        websocket: None,
    };

    let settings = WebSearchSettings {
        enabled: true,
        provider: WebSearchProvider::Exa,
        exa_api_key: "exa-key".to_string(),
        exa_api_key_env: String::new(),
        tavily_api_key: String::new(),
        tavily_api_key_env: String::new(),
        result_limit: 1,
        max_rounds: 3,
        timeout_seconds: 5,
    };
    let context = WebSearchExecutionContext {
        rotation: Default::default(),
        relay,
        endpoint: format!("{}/v1/chat/completions", followup_model_server.uri()),
        chat_request: serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true,
            "tools": [{
                "type": "function",
                "function": { "name": "web_search", "parameters": { "type": "object" } }
            }]
        }),
        original_request: serde_json::json!({
            "model": "fixture-model",
            "input": "hi",
            "stream": true,
            "tools": [{ "type": "web_search" }]
        }),
        settings: BackendSettings {
            web_search: settings,
            ..BackendSettings::default()
        },
        original_user_agent: None,
        beta_features: None,
        search_endpoint: Some(format!("{}/search", search_server.uri())),
    };

    let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
        .await
        .unwrap();
    let (mut writer, _) = downstream.accept().await.unwrap();
    let session_headers = ProxySessionHeaders {
        session_id: None,
        thread_id: Some("web-search-latest-round-usage"),
        opencode_session: None,
        client_identity: &[],
    };
    let forwarded = tokio::spawn(async move {
        let failure = deliver_search_fixture(
            &mut writer,
            &mut upstream,
            context,
            session_headers,
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "web search stream failed: {failure:?}");
    });
    let mut response = Vec::new();
    reader.read_to_end(&mut response).await.unwrap();
    forwarded.await.unwrap();
    let response = String::from_utf8(response).unwrap();

    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert_eq!(response.matches("event: response.created").count(), 1);
    assert_eq!(response.matches("event: response.completed").count(), 1);
    assert!(!response.contains("response.custom_tool_call_input.delta"));
    let reasoning_at = response.find("first thought").unwrap();
    let search_at = response
        .find("web_search_call")
        .unwrap_or_else(|| panic!("missing web_search_call in response: {response}"));
    let answer_at = response
        .find("final answer")
        .unwrap_or_else(|| panic!("missing followup answer in response: {response}"));
    let completed_at = response.find("event: response.completed").unwrap();
    assert!(reasoning_at < search_at);
    assert!(search_at < answer_at);
    assert!(answer_at < completed_at);
    assert!(response.contains("\"input_tokens\":7"));
    assert!(response.contains("\"output_tokens\":3"));
    assert!(response.contains("\"total_tokens\":10"));
    assert!(response.contains("\"reasoning_tokens\":5"));

    let anchor =
        crate::context_usage::anchor_for(Some("web-search-latest-round-usage"), "fixture-model")
            .expect("web search turn should record latest round usage anchor");
    assert_eq!(anchor.context_used, 10);

    let turn_usage_event = crate::diagnostic_log::recent_diagnostic_records()
        .into_iter()
        .filter(|record| record["event"] == "web_search.turn_usage")
        .filter(|record| record["detail"]["turnUsage"]["input_tokens"] == 17)
        .last()
        .expect("web_search.turn_usage event missing");
    assert_eq!(turn_usage_event["detail"]["upstreamRequestCount"], 2);
    assert_eq!(turn_usage_event["detail"]["turnUsage"]["output_tokens"], 7);
    assert_eq!(turn_usage_event["detail"]["turnUsage"]["total_tokens"], 24);
    assert_eq!(
        turn_usage_event["detail"]["latestRoundUsage"]["input_tokens"],
        7
    );
    assert_eq!(
        turn_usage_event["detail"]["latestRoundUsage"]["total_tokens"],
        10
    );

    let followup_request = followup_model_server
        .received_requests()
        .await
        .unwrap()
        .pop()
        .unwrap();
    let followup_body: serde_json::Value = serde_json::from_slice(&followup_request.body).unwrap();
    assert_eq!(followup_body["stream"], true);
    let followup_tools = followup_body["tools"].as_array().unwrap();
    assert!(
        followup_tools
            .iter()
            .any(|tool| tool.pointer("/function/name") == Some(&serde_json::json!("web_search")))
    );
    assert!(followup_body.get("tool_choice").is_none());
    let messages = followup_body["messages"].as_array().unwrap();
    assert_eq!(messages[1]["content"], "");
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(messages[2]["tool_call_id"], "call_search");

    let search_request = search_server
        .received_requests()
        .await
        .unwrap()
        .pop()
        .unwrap();
    let search_body: serde_json::Value = serde_json::from_slice(&search_request.body).unwrap();
    assert_eq!(search_body["query"], "Codex");
}

#[tokio::test]
async fn web_search_live_stream_executes_sequential_rounds() {
    use crate::settings::{
        BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider, WebSearchSettings,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let search_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "title": "Search result",
                "url": "https://example.com/result",
                "text": "Search content"
            }]
        })))
        .mount(&search_server)
        .await;

    let first_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-first\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_first\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Rust\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .mount(&first_model_server)
        .await;

    let followup_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let followup_address = followup_listener.local_addr().unwrap();
    let followup_server = tokio::spawn(async move {
        let responses = [
            concat!(
                "data: {\"id\":\"chatcmpl-second\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_second\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Go\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            ),
            concat!(
                "data: {\"id\":\"chatcmpl-final\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"content\":\"both answers\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            ),
        ];
        let mut requests = Vec::new();
        for body in responses {
            let (mut socket, _) = followup_listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await.unwrap();
            requests.push(serde_json::from_slice::<serde_json::Value>(&request.body).unwrap());
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
        requests
    });

    let first_response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", first_model_server.uri()))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let relay = RelayProfile {
        base_url: format!("http://{followup_address}"),
        api_key: "sk-upstream".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    };
    let mut upstream = UpstreamProxyResponse {
        status_code: 200,
        is_stream: true,
        content_type: "text/event-stream; charset=utf-8".to_string(),
        wire_api: UpstreamWireApi::ChatCompletions,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        response: Some(first_response),
        web_search_context: None,
        exec_adapted: false,
        exec_outcome: None,
        upstream_reasoning_included: false,
        stream_prefix: Vec::new(),
        request_trace: None,
        websocket: None,
    };

    let settings = WebSearchSettings {
        enabled: true,
        provider: WebSearchProvider::Exa,
        exa_api_key: "exa-key".to_string(),
        exa_api_key_env: String::new(),
        tavily_api_key: String::new(),
        tavily_api_key_env: String::new(),
        result_limit: 1,
        max_rounds: 3,
        timeout_seconds: 5,
    };
    let context = WebSearchExecutionContext {
        rotation: Default::default(),
        relay,
        endpoint: format!("http://{followup_address}/v1/chat/completions"),
        chat_request: serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "search twice" }],
            "stream": true,
            "tools": [{
                "type": "function",
                "function": { "name": "web_search", "parameters": { "type": "object" } }
            }],
            "tool_choice": { "type": "web_search" }
        }),
        original_request: serde_json::json!({
            "model": "fixture-model",
            "input": "search twice",
            "stream": true,
            "tools": [{ "type": "web_search" }],
            "tool_choice": { "type": "web_search" }
        }),
        settings: BackendSettings {
            web_search: settings,
            ..BackendSettings::default()
        },
        original_user_agent: None,
        beta_features: None,
        search_endpoint: Some(format!("{}/search", search_server.uri())),
    };

    let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
        .await
        .unwrap();
    let (mut writer, _) = downstream.accept().await.unwrap();
    let forwarded = tokio::spawn(async move {
        let failure = deliver_search_fixture(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "web search stream failed: {failure:?}");
    });
    let mut response = Vec::new();
    reader.read_to_end(&mut response).await.unwrap();
    forwarded.await.unwrap();
    let response = String::from_utf8(response).unwrap();
    let followup_requests = followup_server.await.unwrap();

    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert_eq!(response.matches("event: response.created").count(), 1);
    assert_eq!(response.matches("event: response.completed").count(), 1);
    assert!(response.contains("\"call_id\":\"call_first\""));
    assert!(response.contains("\"call_id\":\"call_second\""));
    assert!(response.contains("both answers"));
    assert!(!response.contains("event: response.failed"));

    let search_requests = search_server.received_requests().await.unwrap();
    assert_eq!(search_requests.len(), 2);
    let queries = search_requests
        .iter()
        .map(|request| {
            serde_json::from_slice::<serde_json::Value>(&request.body).unwrap()["query"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect::<Vec<_>>();
    assert!(queries.contains(&"Rust".to_string()));
    assert!(queries.contains(&"Go".to_string()));

    assert_eq!(followup_requests.len(), 2);
    let first_followup_tools = followup_requests[0]["tools"].as_array().unwrap();
    assert!(
        first_followup_tools
            .iter()
            .any(|tool| tool.pointer("/function/name") == Some(&serde_json::json!("web_search")))
    );
    assert_eq!(followup_requests[0]["tool_choice"], "auto");
    let first_messages = followup_requests[0]["messages"].as_array().unwrap();
    // tool 结果之后跟一条内部提示：预算内告知剩余轮数，只进上游请求。
    assert_eq!(first_messages[2]["role"], "tool");
    assert_eq!(first_messages[2]["tool_call_id"], "call_first");
    let first_reminder = first_messages.last().unwrap();
    assert_eq!(first_reminder["role"], "user");
    assert!(
        first_reminder["content"]
            .as_str()
            .unwrap()
            .contains("web_search has completed 1 of 3"),
        "预算内 followup 缺少剩余轮数提示: {first_reminder:?}"
    );
    // 提示只发给上游模型，客户端可见的响应流里不能出现。
    assert!(!response.contains("Internal reminder"));
    let second_messages = followup_requests[1]["messages"].as_array().unwrap();
    assert_eq!(second_messages.len(), first_messages.len() + 3);
    let second_reminder = second_messages.last().unwrap();
    assert!(
        second_reminder["content"]
            .as_str()
            .unwrap()
            .contains("web_search has completed 2 of 3"),
        "第二轮 followup 缺少剩余轮数提示: {second_reminder:?}"
    );
    // 预算上限为 3，第 2 轮仍在预算内：工具保留，提示只报进度。
    assert!(
        followup_requests[1]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool.pointer("/function/name") == Some(&serde_json::json!("web_search")))
    );
}

#[tokio::test(flavor = "current_thread")]
async fn web_search_followup_and_summary_failure_returns_failed_search_results() {
    use crate::settings::{
        BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider, WebSearchSettings,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _diagnostic_guard = WEB_SEARCH_DIAGNOSTIC_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let search_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "title": "Codex result",
                "url": "https://example.com/codex",
                "text": "Codex content"
            }]
        })))
        .mount(&search_server)
        .await;

    let first_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-search\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_search\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Codex\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .mount(&first_model_server)
        .await;

    let followup_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({
            "error": { "message": "router queue wait limit reached" }
        })))
        .mount(&followup_model_server)
        .await;

    let first_response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", first_model_server.uri()))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let relay = RelayProfile {
        base_url: format!("{}/v1", followup_model_server.uri()),
        api_key: "sk-upstream".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    };
    let mut upstream = UpstreamProxyResponse {
        status_code: 200,
        is_stream: true,
        content_type: "text/event-stream; charset=utf-8".to_string(),
        wire_api: UpstreamWireApi::ChatCompletions,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        response: Some(first_response),
        web_search_context: None,
        exec_adapted: false,
        exec_outcome: None,
        upstream_reasoning_included: false,
        stream_prefix: Vec::new(),
        request_trace: None,
        websocket: None,
    };

    let settings = WebSearchSettings {
        enabled: true,
        provider: WebSearchProvider::Exa,
        exa_api_key: "exa-key".to_string(),
        exa_api_key_env: String::new(),
        tavily_api_key: String::new(),
        tavily_api_key_env: String::new(),
        result_limit: 1,
        max_rounds: 3,
        timeout_seconds: 5,
    };
    let context = WebSearchExecutionContext {
        rotation: Default::default(),
        relay,
        endpoint: format!("{}/v1/chat/completions", followup_model_server.uri()),
        chat_request: serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "search Codex" }],
            "stream": true,
            "tools": [{
                "type": "function",
                "function": { "name": "web_search", "parameters": { "type": "object" } }
            }]
        }),
        original_request: serde_json::json!({
            "model": "fixture-model",
            "input": "search Codex",
            "stream": true,
            "tools": [{ "type": "web_search" }]
        }),
        settings: BackendSettings {
            web_search: settings,
            ..BackendSettings::default()
        },
        original_user_agent: None,
        beta_features: None,
        search_endpoint: Some(format!("{}/search", search_server.uri())),
    };

    let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
        .await
        .unwrap();
    let (mut writer, _) = downstream.accept().await.unwrap();
    let forwarded = tokio::spawn(async move {
        let _retry_delay = WebSearchTestRetryDelayGuard::disable();
        let failure = deliver_search_fixture(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_some(), "response.failed 也必须记为失败");
    });
    let mut response = Vec::new();
    reader.read_to_end(&mut response).await.unwrap();
    forwarded.await.unwrap();
    let response = String::from_utf8(response).unwrap();

    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(response.contains("\"call_id\":\"call_search\""));
    assert!(response.contains("Web search results for query: Codex"));
    assert!(response.contains("1. Codex result - https://example.com/codex"));
    assert!(
        !response.contains("Codex content"),
        "history injection must use the compact summary instead of full result content"
    );
    assert!(!response.contains("event: response.completed"));
    assert!(response.contains("event: response.failed"));
    assert!(response.contains("web_search_summary_unavailable"));
    assert!(response.contains("HTTP 503"));
    // 第一次 followup 503 后原样重试一次，仍是 503 才发无工具的总结；
    // 总结也失败时，保留搜索摘要，但必须显式返回 response.failed。
    assert_eq!(
        followup_model_server
            .received_requests()
            .await
            .unwrap()
            .len(),
        3
    );
    let requests = followup_model_server.received_requests().await.unwrap();
    assert_eq!(requests[0].body, requests[1].body);
    let summary_body: serde_json::Value = serde_json::from_slice(&requests[2].body).unwrap();
    let summary_messages = summary_body["messages"].as_array().unwrap();
    let all_model_request_bodies = requests
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(summary_messages[1]["tool_calls"][0]["id"], "call_search");
    assert_eq!(summary_messages[2]["tool_call_id"], "call_search");
    assert_eq!(summary_messages[3]["role"], "user");
    assert!(
        summary_messages[3]["content"]
            .as_str()
            .unwrap()
            .contains("upstream transport failure"),
        "总结请求缺少上游失败提示: {summary_messages:?}"
    );
    assert!(!response.contains("router queue wait limit reached"));
    assert!(!all_model_request_bodies.contains("router queue wait limit reached"));
    assert!(
        !serde_json::to_string(&web_search_diagnostic_events())
            .unwrap()
            .contains("router queue wait limit reached")
    );
    assert!(summary_body.get("tools").is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn web_search_transient_followup_retry_can_continue_searching() {
    use crate::settings::{
        BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider, WebSearchSettings,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _diagnostic_guard = WEB_SEARCH_DIAGNOSTIC_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let diagnostic_baseline = web_search_diagnostic_events().len();
    let search_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "title": "Codex result",
                "url": "https://example.com/codex",
                "text": "Codex content"
            }]
        })))
        .mount(&search_server)
        .await;

    let first_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            sse_chat_search_call("chatcmpl-first", "call_first", "Codex"),
            "text/event-stream",
        ))
        .mount(&first_model_server)
        .await;

    let followup_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({
            "error": { "message": "router policy class \"default\" queue max_wait_ms limit reached (current=15000, limit=15000)" }
        })))
        .up_to_n_times(1)
        .mount(&followup_model_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            sse_chat_search_call("chatcmpl-second", "call_second", "Rust"),
            "text/event-stream",
        ))
        .up_to_n_times(1)
        .mount(&followup_model_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            sse_chat_answer("chatcmpl-final", "both searches"),
            "text/event-stream",
        ))
        .mount(&followup_model_server)
        .await;

    let first_response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", first_model_server.uri()))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let mut settings = BackendSettings::default();
    settings.web_search = WebSearchSettings {
        enabled: true,
        provider: WebSearchProvider::Exa,
        exa_api_key: "exa-key".to_string(),
        exa_api_key_env: String::new(),
        tavily_api_key: String::new(),
        tavily_api_key_env: String::new(),
        result_limit: 1,
        max_rounds: 3,
        timeout_seconds: 5,
    };
    let context = WebSearchExecutionContext {
        rotation: Default::default(),
        relay: RelayProfile {
            base_url: format!("{}/v1", followup_model_server.uri()),
            api_key: "sk-upstream".to_string(),
            protocol: RelayProtocol::ChatCompletions,
            ..RelayProfile::default()
        },
        endpoint: format!("{}/v1/chat/completions", followup_model_server.uri()),
        chat_request: serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "search twice" }],
            "stream": true,
            "tools": [{
                "type": "function",
                "function": { "name": "web_search", "parameters": { "type": "object" } }
            }]
        }),
        original_request: serde_json::json!({
            "model": "fixture-model",
            "input": "search twice",
            "stream": true,
            "tools": [{ "type": "web_search" }]
        }),
        settings,
        original_user_agent: None,
        beta_features: None,
        search_endpoint: Some(format!("{}/search", search_server.uri())),
    };
    let mut upstream = UpstreamProxyResponse {
        status_code: 200,
        is_stream: true,
        content_type: "text/event-stream; charset=utf-8".to_string(),
        wire_api: UpstreamWireApi::ChatCompletions,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        response: Some(first_response),
        web_search_context: None,
        exec_adapted: false,
        exec_outcome: None,
        upstream_reasoning_included: false,
        stream_prefix: Vec::new(),
        request_trace: None,
        websocket: None,
    };

    let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
        .await
        .unwrap();
    let (mut writer, _) = downstream.accept().await.unwrap();
    let forwarded = tokio::spawn(async move {
        let _retry_delay = WebSearchTestRetryDelayGuard::disable();
        let failure = deliver_search_fixture(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "web search stream failed: {failure:?}");
    });
    let mut response = Vec::new();
    reader.read_to_end(&mut response).await.unwrap();
    forwarded.await.unwrap();
    let response = String::from_utf8(response).unwrap();

    assert_eq!(response.matches("event: response.completed").count(), 1);
    assert!(!response.contains("event: response.failed"));
    assert!(response.contains("both searches"));
    assert!(response.contains("\"call_id\":\"call_first\""));
    assert!(response.contains("\"call_id\":\"call_second\""));
    assert_no_summary_fallback_marker(&response);
    assert_eq!(search_server.received_requests().await.unwrap().len(), 2);
    let requests = followup_model_server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].body, requests[1].body);
    let retried: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert!(
        retried["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool.pointer("/function/name") == Some(&serde_json::json!("web_search")))
    );
    let events = web_search_diagnostic_events();
    assert_transient_followup_diagnostic(&events, diagnostic_baseline, 1, true, Some(200));
}

#[tokio::test(flavor = "current_thread")]
async fn web_search_summary_fallback_marks_completed_answer() {
    use crate::settings::{
        BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider, WebSearchSettings,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _diagnostic_guard = WEB_SEARCH_DIAGNOSTIC_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let diagnostic_baseline = web_search_diagnostic_events().len();
    let search_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "title": "Codex result",
                "url": "https://example.com/codex",
                "text": "Codex content"
            }]
        })))
        .mount(&search_server)
        .await;

    let first_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            sse_chat_search_call("chatcmpl-first", "call_first", "Codex"),
            "text/event-stream",
        ))
        .mount(&first_model_server)
        .await;

    let followup_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({
            "error": { "message": "router policy class \"default\" queue max_wait_ms limit reached (current=15000, limit=15000)" }
        })))
        .up_to_n_times(1)
        .mount(&followup_model_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({
            "error": { "message": "router queue wait limit reached" }
        })))
        .up_to_n_times(1)
        .mount(&followup_model_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            sse_chat_answer("chatcmpl-summary", "fallback answer"),
            "text/event-stream",
        ))
        .mount(&followup_model_server)
        .await;

    let first_response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", first_model_server.uri()))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let mut settings = BackendSettings::default();
    settings.web_search = WebSearchSettings {
        enabled: true,
        provider: WebSearchProvider::Exa,
        exa_api_key: "exa-key".to_string(),
        exa_api_key_env: String::new(),
        tavily_api_key: String::new(),
        tavily_api_key_env: String::new(),
        result_limit: 1,
        max_rounds: 3,
        timeout_seconds: 5,
    };
    let context = WebSearchExecutionContext {
        rotation: Default::default(),
        relay: RelayProfile {
            base_url: format!("{}/v1", followup_model_server.uri()),
            api_key: "sk-upstream".to_string(),
            protocol: RelayProtocol::ChatCompletions,
            ..RelayProfile::default()
        },
        endpoint: format!("{}/v1/chat/completions", followup_model_server.uri()),
        chat_request: serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "search Codex" }],
            "stream": true,
            "tools": [{
                "type": "function",
                "function": { "name": "web_search", "parameters": { "type": "object" } }
            }]
        }),
        original_request: serde_json::json!({
            "model": "fixture-model",
            "input": "search Codex",
            "stream": true,
            "tools": [{ "type": "web_search" }]
        }),
        settings,
        original_user_agent: None,
        beta_features: None,
        search_endpoint: Some(format!("{}/search", search_server.uri())),
    };
    let mut upstream = UpstreamProxyResponse {
        status_code: 200,
        is_stream: true,
        content_type: "text/event-stream; charset=utf-8".to_string(),
        wire_api: UpstreamWireApi::ChatCompletions,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        response: Some(first_response),
        web_search_context: None,
        exec_adapted: false,
        exec_outcome: None,
        upstream_reasoning_included: false,
        stream_prefix: Vec::new(),
        request_trace: None,
        websocket: None,
    };

    let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
        .await
        .unwrap();
    let (mut writer, _) = downstream.accept().await.unwrap();
    let forwarded = tokio::spawn(async move {
        let _retry_delay = WebSearchTestRetryDelayGuard::disable();
        let failure = deliver_search_fixture(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "web search stream failed: {failure:?}");
    });
    let mut response = Vec::new();
    reader.read_to_end(&mut response).await.unwrap();
    forwarded.await.unwrap();
    let response = String::from_utf8(response).unwrap();

    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(response.contains("\"call_id\":\"call_first\""));
    assert!(response.contains("Web search results for query: Codex"));
    assert!(response.contains("1. Codex result - https://example.com/codex"));
    assert!(!response.contains("Codex content"));
    assert_eq!(response.matches("event: response.completed").count(), 1);
    assert!(!response.contains("event: response.failed"));
    assert!(response.contains("fallback answer"));
    assert_summary_fallback_marker(&response);
    assert_eq!(search_server.received_requests().await.unwrap().len(), 1);

    let requests = followup_model_server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].body, requests[1].body);
    let retried: Value = serde_json::from_slice(&requests[1].body).unwrap();
    assert!(
        retried["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool.pointer("/function/name") == Some(&serde_json::json!("web_search")))
    );
    let summary: Value = serde_json::from_slice(&requests[2].body).unwrap();
    assert!(summary.get("tools").is_none());

    let events = web_search_diagnostic_events();
    assert_transient_followup_diagnostic(&events, diagnostic_baseline, 1, false, Some(503));
    assert!(events.iter().any(|record| {
        record["event"] == "web_search.summary_fallback_answer"
            && record["detail"]["stage"] == "summary"
            && record["detail"]["searchRound"] == 1
            && record["detail"]["answerSource"] == "summary_fallback"
    }));
}

#[tokio::test]
async fn web_search_permanent_followup_failure_skips_summary() {
    use crate::settings::{
        BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider, WebSearchSettings,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _diagnostic_guard = WEB_SEARCH_DIAGNOSTIC_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let search_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "title": "Codex result",
                "url": "https://example.com/codex",
                "text": "Codex content"
            }]
        })))
        .mount(&search_server)
        .await;

    let first_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            sse_chat_search_call("chatcmpl-first", "call_first", "Codex"),
            "text/event-stream",
        ))
        .mount(&first_model_server)
        .await;

    let followup_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "error": { "message": "invalid tool history" }
        })))
        .mount(&followup_model_server)
        .await;

    let first_response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", first_model_server.uri()))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let mut settings = BackendSettings::default();
    settings.web_search = WebSearchSettings {
        enabled: true,
        provider: WebSearchProvider::Exa,
        exa_api_key: "exa-key".to_string(),
        exa_api_key_env: String::new(),
        tavily_api_key: String::new(),
        tavily_api_key_env: String::new(),
        result_limit: 1,
        max_rounds: 3,
        timeout_seconds: 5,
    };
    let context = WebSearchExecutionContext {
        rotation: Default::default(),
        relay: RelayProfile {
            base_url: format!("{}/v1", followup_model_server.uri()),
            api_key: "sk-upstream".to_string(),
            protocol: RelayProtocol::ChatCompletions,
            ..RelayProfile::default()
        },
        endpoint: format!("{}/v1/chat/completions", followup_model_server.uri()),
        chat_request: serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "search Codex" }],
            "stream": true,
            "tools": [{
                "type": "function",
                "function": { "name": "web_search", "parameters": { "type": "object" } }
            }]
        }),
        original_request: serde_json::json!({
            "model": "fixture-model",
            "input": "search Codex",
            "stream": true,
            "tools": [{ "type": "web_search" }]
        }),
        settings,
        original_user_agent: None,
        beta_features: None,
        search_endpoint: Some(format!("{}/search", search_server.uri())),
    };
    let mut upstream = UpstreamProxyResponse {
        status_code: 200,
        is_stream: true,
        content_type: "text/event-stream; charset=utf-8".to_string(),
        wire_api: UpstreamWireApi::ChatCompletions,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        response: Some(first_response),
        web_search_context: None,
        exec_adapted: false,
        exec_outcome: None,
        upstream_reasoning_included: false,
        stream_prefix: Vec::new(),
        request_trace: None,
        websocket: None,
    };

    let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
        .await
        .unwrap();
    let (mut writer, _) = downstream.accept().await.unwrap();
    let forwarded = tokio::spawn(async move {
        let failure = deliver_search_fixture(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_some(), "response.failed 也必须记为失败");
    });
    let mut response = Vec::new();
    reader.read_to_end(&mut response).await.unwrap();
    forwarded.await.unwrap();
    let response = String::from_utf8(response).unwrap();

    assert!(!response.contains("event: response.completed"));
    assert!(response.contains("event: response.failed"));
    assert!(response.contains("web_search_summary_unavailable"));
    assert!(response.contains("HTTP 400"));
    assert!(!response.contains("invalid tool history"));
    assert!(
        !serde_json::to_string(&web_search_diagnostic_events())
            .unwrap()
            .contains("invalid tool history")
    );
    assert!(response.contains("跳过模型总结请求"));
    assert!(response.contains("Web search results for query: Codex"));
    assert_eq!(
        followup_model_server
            .received_requests()
            .await
            .unwrap()
            .len(),
        1
    );
    let events = web_search_diagnostic_events();
    assert!(events.iter().any(|record| {
        record["event"] == "web_search.followup_retry_decision"
            && record["detail"]["searchRound"] == 1
            && record["detail"]["statusCode"] == 400
            && record["detail"]["errorClass"] == "permanent"
            && record["detail"]["retry"] == false
    }));
    assert!(events.iter().any(|record| {
        record["event"] == "web_search.followup_fast_fail"
            && record["detail"]["searchRound"] == 1
            && record["detail"]["statusCode"] == 400
            && record["detail"]["summarySkipped"] == "permanent_error"
    }));
}

#[tokio::test(flavor = "current_thread")]
async fn web_search_retry_incomplete_stream_fails_without_summary() {
    use crate::settings::{
        BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider, WebSearchSettings,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _diagnostic_guard = WEB_SEARCH_DIAGNOSTIC_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let search_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "title": "Codex result",
                "url": "https://example.com/codex",
                "text": "Codex content"
            }]
        })))
        .mount(&search_server)
        .await;

    let first_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            sse_chat_search_call("chatcmpl-first", "call_first", "Codex"),
            "text/event-stream",
        ))
        .mount(&first_model_server)
        .await;

    let followup_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({
            "error": { "message": "router queue wait limit reached" }
        })))
        .up_to_n_times(1)
        .mount(&followup_model_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-incomplete\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"content\":\"partial answer\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .mount(&followup_model_server)
        .await;

    let first_response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", first_model_server.uri()))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let mut settings = BackendSettings::default();
    settings.web_search = WebSearchSettings {
        enabled: true,
        provider: WebSearchProvider::Exa,
        exa_api_key: "exa-key".to_string(),
        exa_api_key_env: String::new(),
        tavily_api_key: String::new(),
        tavily_api_key_env: String::new(),
        result_limit: 1,
        max_rounds: 3,
        timeout_seconds: 5,
    };
    let context = WebSearchExecutionContext {
        rotation: Default::default(),
        relay: RelayProfile {
            base_url: format!("{}/v1", followup_model_server.uri()),
            api_key: "sk-upstream".to_string(),
            protocol: RelayProtocol::ChatCompletions,
            ..RelayProfile::default()
        },
        endpoint: format!("{}/v1/chat/completions", followup_model_server.uri()),
        chat_request: serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "search Codex" }],
            "stream": true,
            "tools": [{
                "type": "function",
                "function": { "name": "web_search", "parameters": { "type": "object" } }
            }]
        }),
        original_request: serde_json::json!({
            "model": "fixture-model",
            "input": "search Codex",
            "stream": true,
            "tools": [{ "type": "web_search" }]
        }),
        settings,
        original_user_agent: None,
        beta_features: None,
        search_endpoint: Some(format!("{}/search", search_server.uri())),
    };
    let mut upstream = UpstreamProxyResponse {
        status_code: 200,
        is_stream: true,
        content_type: "text/event-stream; charset=utf-8".to_string(),
        wire_api: UpstreamWireApi::ChatCompletions,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        response: Some(first_response),
        web_search_context: None,
        exec_adapted: false,
        exec_outcome: None,
        upstream_reasoning_included: false,
        stream_prefix: Vec::new(),
        request_trace: None,
        websocket: None,
    };

    let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
        .await
        .unwrap();
    let (mut writer, _) = downstream.accept().await.unwrap();
    let forwarded = tokio::spawn(async move {
        let _retry_delay = WebSearchTestRetryDelayGuard::disable();
        let failure = deliver_search_fixture(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            failure.as_deref(),
            Some("二段响应缺少完成事件"),
            "incomplete followup stream must fail"
        );
    });
    let mut response = Vec::new();
    reader.read_to_end(&mut response).await.unwrap();
    forwarded.await.unwrap();
    let response = String::from_utf8(response).unwrap();

    assert!(response.contains("partial answer"));
    assert!(response.contains("event: response.failed"));
    assert!(response.contains("stream_incomplete"));
    assert!(!response.contains("event: response.completed"));
    assert!(!response.contains("summary_fallback"));
    assert_eq!(
        followup_model_server
            .received_requests()
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn web_search_live_stream_mixed_tools_returns_client_tool_and_results() {
    use crate::settings::{
        BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider, WebSearchSettings,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let search_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "title": "Codex result",
                "url": "https://example.com/codex",
                "text": "Search content"
            }]
        })))
        .mount(&search_server)
        .await;

    let model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-mixed\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"tool_calls\":[",
                "{\"index\":0,\"id\":\"call_search\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Codex\\\"}\"}},",
                "{\"index\":1,\"id\":\"call_patch\",\"function\":{\"name\":\"apply_patch\",\"arguments\":\"{\\\"input\\\":\\\"patch\\\"}\"}}",
                "]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .mount(&model_server)
        .await;

    let first_response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", model_server.uri()))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let relay = RelayProfile {
        base_url: format!("{}/v1", model_server.uri()),
        api_key: "sk-upstream".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    };
    let mut upstream = UpstreamProxyResponse {
        status_code: 200,
        is_stream: true,
        content_type: "text/event-stream; charset=utf-8".to_string(),
        wire_api: UpstreamWireApi::ChatCompletions,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        response: Some(first_response),
        web_search_context: None,
        exec_adapted: false,
        exec_outcome: None,
        upstream_reasoning_included: false,
        stream_prefix: Vec::new(),
        request_trace: None,
        websocket: None,
    };

    let mut settings = BackendSettings::default();
    settings.web_search = WebSearchSettings {
        enabled: true,
        provider: WebSearchProvider::Exa,
        exa_api_key: "exa-key".to_string(),
        exa_api_key_env: String::new(),
        tavily_api_key: String::new(),
        tavily_api_key_env: String::new(),
        result_limit: 1,
        max_rounds: 3,
        timeout_seconds: 5,
    };
    let context = WebSearchExecutionContext {
        rotation: Default::default(),
        relay,
        endpoint: format!("{}/v1/chat/completions", model_server.uri()),
        chat_request: serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "search and patch" }],
            "stream": true,
            "tools": [
                { "type": "function", "function": { "name": "web_search", "parameters": { "type": "object" } } },
                { "type": "function", "function": { "name": "apply_patch", "parameters": { "type": "object" } } }
            ]
        }),
        original_request: serde_json::json!({
            "model": "fixture-model",
            "input": "search and patch",
            "stream": true,
            "tools": [
                { "type": "web_search" },
                { "type": "custom", "name": "apply_patch" }
            ]
        }),
        settings,
        original_user_agent: None,
        beta_features: None,
        search_endpoint: Some(format!("{}/search", search_server.uri())),
    };

    let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
        .await
        .unwrap();
    let (mut writer, _) = downstream.accept().await.unwrap();
    let forwarded = tokio::spawn(async move {
        let failure = deliver_search_fixture(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(
            failure.is_none(),
            "mixed web search stream failed: {failure:?}"
        );
    });
    let mut response = Vec::new();
    reader.read_to_end(&mut response).await.unwrap();
    forwarded.await.unwrap();
    let response = String::from_utf8(response).unwrap();

    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert_eq!(response.matches("event: response.created").count(), 1);
    assert_eq!(response.matches("event: response.completed").count(), 1);
    assert!(!response.contains("event: response.failed"));
    assert!(response.contains("\"type\":\"web_search_call\""));
    assert!(response.contains("\"status\":\"completed\""));
    assert!(response.contains("\"name\":\"apply_patch\""));
    assert!(response.contains("Web search results for query: Codex"));
    assert!(response.contains("1. Codex result - https://example.com/codex"));
    assert!(
        !response.contains("Search content"),
        "history injection must use the compact summary instead of full result content"
    );
    // 混合同轮调用时客户端工具必须保持原类型收敛（custom_tool_call），
    // 不能被 web_search 编排错误序列化成 web_search_call（id 前缀 ws_）。
    assert!(
        response.contains("\"type\":\"custom_tool_call\""),
        "apply_patch should close as custom_tool_call, got: {response}"
    );
    assert!(
        !response.contains("\"id\":\"ws_call_patch\""),
        "client tool must not be serialized as a web_search_call"
    );
    let completed = completed_response_from_sse(&response);
    let output_types = completed["response"]["output"]
        .as_array()
        .expect("completed response should have output array")
        .iter()
        .map(|item| item["type"].as_str().unwrap_or_default())
        .collect::<Vec<_>>();
    assert_eq!(
        output_types,
        ["web_search_call", "custom_tool_call", "reasoning"],
        "completed output items must preserve client tool type, got: {response}"
    );
    assert!(
        response.contains("event: response.reasoning_summary_text.delta"),
        "search summary should render in reasoning, got: {response}"
    );
    assert!(
        !response.contains("\"id\":\"msg_chatcmpl-mixed_web_search_results\""),
        "search summary must not render as an assistant message"
    );

    assert_eq!(model_server.received_requests().await.unwrap().len(), 1);
    assert_eq!(search_server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn web_search_provider_failure_degrades_to_completed_response() {
    use crate::settings::{
        BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider, WebSearchSettings,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _diagnostic_guard = WEB_SEARCH_DIAGNOSTIC_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    const SENTINEL: &str = "SENTINEL_PROVIDER_SECRET_DO_NOT_LEAK";
    let search_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(500).set_body_string(SENTINEL))
        .mount(&search_server)
        .await;

    let first_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-provider-fail\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"content\":\"先分析问题\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_search\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Codex\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .mount(&first_model_server)
        .await;

    // provider 失败先落成 item 级 failed，再把失败原因交给模型总结。
    let followup_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-provider-summary\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"content\":\"Search service unavailable; please retry.\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .mount(&followup_model_server)
        .await;

    let first_response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", first_model_server.uri()))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let relay = RelayProfile {
        base_url: format!("{}/v1", followup_model_server.uri()),
        api_key: "sk-upstream".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    };
    let mut upstream = UpstreamProxyResponse {
        status_code: 200,
        is_stream: true,
        content_type: "text/event-stream; charset=utf-8".to_string(),
        wire_api: UpstreamWireApi::ChatCompletions,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        response: Some(first_response),
        web_search_context: None,
        exec_adapted: false,
        exec_outcome: None,
        upstream_reasoning_included: false,
        stream_prefix: Vec::new(),
        request_trace: None,
        websocket: None,
    };

    let mut settings = BackendSettings::default();
    settings.web_search = WebSearchSettings {
        enabled: true,
        provider: WebSearchProvider::Exa,
        exa_api_key: "exa-key".to_string(),
        exa_api_key_env: String::new(),
        tavily_api_key: String::new(),
        tavily_api_key_env: String::new(),
        result_limit: 1,
        max_rounds: 3,
        timeout_seconds: 5,
    };
    let context = WebSearchExecutionContext {
        rotation: Default::default(),
        relay,
        endpoint: format!("{}/v1/chat/completions", followup_model_server.uri()),
        chat_request: serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true,
            "tools": [{
                "type": "function",
                "function": { "name": "web_search", "parameters": { "type": "object" } }
            }]
        }),
        original_request: serde_json::json!({
            "model": "fixture-model",
            "input": "hi",
            "stream": true,
            "tools": [{ "type": "web_search" }]
        }),
        settings,
        original_user_agent: None,
        beta_features: None,
        search_endpoint: Some(format!("{}/search", search_server.uri())),
    };

    let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
        .await
        .unwrap();
    let (mut writer, _) = downstream.accept().await.unwrap();
    let forwarded = tokio::spawn(async move {
        let failure = deliver_search_fixture(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(
            failure.is_none(),
            "provider failure must degrade: {failure:?}"
        );
    });
    let mut response = Vec::new();
    reader.read_to_end(&mut response).await.unwrap();
    forwarded.await.unwrap();
    let response = String::from_utf8(response).unwrap();

    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    // 已流式输出的原始内容不能丢。
    assert!(response.contains("先分析问题"));
    // 超限/失败只落在 item 级，不允许把整个响应标成 failed。
    assert!(response.contains("\"type\":\"web_search_call\""));
    assert!(response.contains("\"status\":\"failed\""));
    assert!(response.contains("\"code\":\"web_search_provider_failed\""));
    assert!(response.contains("Exa 搜索失败（服务端错误）"));
    assert!(!response.contains(SENTINEL));
    assert!(response.contains("event: response.completed"));
    assert!(!response.contains("event: response.failed"));
    assert!(
        response.contains("Search service unavailable; please retry."),
        "missing model summary: {response}"
    );
    // 第一轮就失败：没有已完成结果，不能回填空摘要。
    assert!(!response.contains("Web search results for"));
    assert_eq!(search_server.received_requests().await.unwrap().len(), 1);
    assert_eq!(
        followup_model_server
            .received_requests()
            .await
            .unwrap()
            .len(),
        1
    );
    let requests = followup_model_server.received_requests().await.unwrap();
    let summary_body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    let summary_messages = summary_body["messages"].as_array().unwrap();
    assert_eq!(summary_messages[1]["tool_calls"][0]["id"], "call_search");
    assert_eq!(summary_messages[2]["tool_call_id"], "call_search");
    assert!(
        summary_messages[2]["content"]
            .as_str()
            .unwrap()
            .contains("Exa 搜索失败（服务端错误）"),
        "provider 失败结果没有交给模型: {summary_messages:?}"
    );
    let summary_body_text = serde_json::to_string(&summary_body).unwrap();
    assert!(!summary_body_text.contains(SENTINEL));
    let diagnostic = serde_json::to_string(&web_search_diagnostic_events()).unwrap();
    assert!(!diagnostic.contains(SENTINEL));
    assert!(
        summary_messages[3]["content"]
            .as_str()
            .unwrap()
            .contains("provider failed on the current call in round 1"),
        "provider 失败提示不完整: {summary_messages:?}"
    );
    assert!(summary_body.get("tools").is_none());
    assert!(!response.contains("Internal reminder"));
}

#[tokio::test]
async fn web_search_partial_provider_failure_keeps_body_out_of_followup_request() {
    use crate::settings::{
        BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider, WebSearchSettings,
    };
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const SENTINEL: &str = "SENTINEL_PROVIDER_SECRET_DO_NOT_LEAK";
    let _diagnostic_guard = WEB_SEARCH_DIAGNOSTIC_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let search_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .and(body_json(serde_json::json!({
            "query": "failed query",
            "max_results": 1,
            "search_depth": "basic"
        })))
        .respond_with(ResponseTemplate::new(500).set_body_string(SENTINEL))
        .mount(&search_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .and(body_json(serde_json::json!({
            "query": "Codex result",
            "max_results": 1,
            "search_depth": "basic"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "title": "Codex result",
                "url": "https://example.com/codex",
                "content": "Codex content"
            }]
        })))
        .mount(&search_server)
        .await;

    let model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(non_stream_text_response(
            "chatcmpl-partial-summary",
            "Search service unavailable; please retry.",
        ))
        .mount(&model_server)
        .await;
    let relay = RelayProfile {
        base_url: format!("{}/v1", model_server.uri()),
        api_key: "sk-upstream".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    };
    let settings = BackendSettings {
        web_search: WebSearchSettings {
            enabled: true,
            provider: WebSearchProvider::Tavily,
            exa_api_key: String::new(),
            exa_api_key_env: String::new(),
            tavily_api_key: "tavily-key".to_string(),
            tavily_api_key_env: String::new(),
            result_limit: 1,
            max_rounds: 3,
            timeout_seconds: 5,
        },
        ..BackendSettings::default()
    };
    let mut partial_response = non_stream_search_call_response(
        "chatcmpl-partial",
        "call_search",
        "failed query",
    );
    partial_response.buffered_body = Some(
        serde_json::to_vec(&serde_json::json!({
            "id": "chatcmpl-partial",
            "model": "fixture-model",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_search",
                        "type": "function",
                        "function": {
                            "name": "web_search",
                            "arguments": "{\"queries\":[\"failed query\",\"Codex result\"]}"
                        }
                    }]
                }
            }]
        }))
        .unwrap(),
    );
    let mut response = execute_web_search_round(
        None,
        partial_response,
        relay,
        chat_completions_url(&format!("{}/v1", model_server.uri())),
        serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": false,
            "tools": [{"type": "function", "function": {"name": "web_search", "parameters": {"type": "object"}}}]
        }),
        &serde_json::json!({
            "model": "fixture-model",
            "input": "hi",
            "stream": false,
            "tools": [{"type": "web_search"}]
        }),
        &settings,
        Default::default(),
        None,
        None,
        ProxySessionHeaders::default(),
        Some(&format!("{}/search", search_server.uri())),
    )
    .await
    .unwrap();
    let response_json: Value =
        serde_json::from_slice(&response.read_body().await.unwrap()).unwrap();
    let followup = model_server.received_requests().await.unwrap_or_default();
    let followup_text = followup
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body))
        .collect::<Vec<_>>()
        .join("\n");
    let diagnostics = serde_json::to_string(&web_search_diagnostic_events()).unwrap();

    assert_eq!(response_json["status"], "completed");
    assert_eq!(response_json["output"][0]["type"], "web_search_call");
    assert_eq!(response_json["output"][0]["status"], "completed");
    assert!(response_json.to_string().contains("Codex result"));
    assert!(!response_json.to_string().contains(SENTINEL));
    assert_eq!(followup.len(), 1);
    assert!(!followup_text.contains(SENTINEL));
    assert!(
        followup_text
            .contains(
                "Web search failed for query: failed query\\nError: Tavily 搜索返回 HTTP 5xx 服务端错误\\nWeb search results for query: Codex result"
            ),
        "provider failure category missing from follow-up: {followup_text}"
    );
    assert!(followup_text.contains("Codex result"));
    assert!(followup_text.contains("Codex content"));
    assert!(!diagnostics.contains(SENTINEL));
}

#[tokio::test]
async fn web_search_round_limit_degrades_to_completed_response() {
    use crate::settings::{
        BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider, WebSearchSettings,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let search_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "title": "Codex result",
                "url": "https://example.com/codex",
                "text": "Search content"
            }]
        })))
        .mount(&search_server)
        .await;

    let first_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-first\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_first\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Codex\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .mount(&first_model_server)
        .await;

    // 工具声明已被移除，模型仍在二段里发起下一次 web_search。
    let followup_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-second\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_second\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Go\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .up_to_n_times(1)
        .mount(&followup_model_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-limit-summary\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"content\":\"Search budget is spent; here is the final answer.\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .mount(&followup_model_server)
        .await;

    let first_response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", first_model_server.uri()))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let relay = RelayProfile {
        base_url: format!("{}/v1", followup_model_server.uri()),
        api_key: "sk-upstream".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    };
    let mut upstream = UpstreamProxyResponse {
        status_code: 200,
        is_stream: true,
        content_type: "text/event-stream; charset=utf-8".to_string(),
        wire_api: UpstreamWireApi::ChatCompletions,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        response: Some(first_response),
        web_search_context: None,
        exec_adapted: false,
        exec_outcome: None,
        upstream_reasoning_included: false,
        stream_prefix: Vec::new(),
        request_trace: None,
        websocket: None,
    };

    let mut settings = BackendSettings::default();
    settings.web_search = WebSearchSettings {
        enabled: true,
        provider: WebSearchProvider::Exa,
        exa_api_key: "exa-key".to_string(),
        exa_api_key_env: String::new(),
        tavily_api_key: String::new(),
        tavily_api_key_env: String::new(),
        result_limit: 1,
        max_rounds: 1,
        timeout_seconds: 5,
    };
    let context = WebSearchExecutionContext {
        rotation: Default::default(),
        relay,
        endpoint: format!("{}/v1/chat/completions", followup_model_server.uri()),
        chat_request: serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "search once then again" }],
            "stream": true,
            "tools": [{
                "type": "function",
                "function": { "name": "web_search", "parameters": { "type": "object" } }
            }]
        }),
        original_request: serde_json::json!({
            "model": "fixture-model",
            "input": "search once then again",
            "stream": true,
            "tools": [{ "type": "web_search" }]
        }),
        settings,
        original_user_agent: None,
        beta_features: None,
        search_endpoint: Some(format!("{}/search", search_server.uri())),
    };

    let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
        .await
        .unwrap();
    let (mut writer, _) = downstream.accept().await.unwrap();
    let forwarded = tokio::spawn(async move {
        let failure = deliver_search_fixture(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "round limit must degrade: {failure:?}");
    });
    let mut response = Vec::new();
    reader.read_to_end(&mut response).await.unwrap();
    forwarded.await.unwrap();
    let response = String::from_utf8(response).unwrap();

    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(response.contains("event: response.completed"));
    assert!(!response.contains("event: response.failed"));
    // 超限调用只落成 item 级 failed，并给出可继续的指引。
    assert!(response.contains("\"call_id\":\"call_second\""));
    assert!(response.contains("\"status\":\"failed\""));
    assert!(response.contains("\"code\":\"web_search_round_limit\""));
    assert!(response.contains("已达上限（1/1）"));
    // 已完成轮次的结果摘要照常回填。
    assert!(response.contains("Web search results for query: Codex"));
    assert!(response.contains("1. Codex result - https://example.com/codex"));
    assert!(
        response.contains("Search budget is spent; here is the final answer."),
        "missing model summary: {response}"
    );
    assert_eq!(search_server.received_requests().await.unwrap().len(), 1);
    assert_eq!(
        followup_model_server
            .received_requests()
            .await
            .unwrap()
            .len(),
        2
    );
    // max_rounds=1：该 followup 已用尽预算，收尾提示必须发给模型，
    // 且只出现在上游请求里，不出现在客户端响应流。
    let exhausted_requests = followup_model_server.received_requests().await.unwrap();
    let exhausted_body: serde_json::Value =
        serde_json::from_slice(&exhausted_requests[1].body).unwrap();
    let exhausted_messages = exhausted_body["messages"].as_array().unwrap();
    assert_eq!(exhausted_messages.len(), 7);
    assert_eq!(exhausted_messages[1]["tool_calls"][0]["id"], "call_first");
    assert_eq!(exhausted_messages[2]["tool_call_id"], "call_first");
    assert_eq!(exhausted_messages[4]["tool_calls"][0]["id"], "call_second");
    assert_eq!(exhausted_messages[5]["tool_call_id"], "call_second");
    assert!(
        exhausted_messages[5]["content"]
            .as_str()
            .unwrap()
            .contains("已达上限"),
        "超限调用的 tool 输出缺少失败原因: {exhausted_messages:?}"
    );
    let exhausted_text = exhausted_messages.last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        exhausted_text.contains("reached the configured limit of 1 rounds"),
        "最终 followup 缺少收尾提示: {exhausted_text}"
    );
    assert!(!response.contains("Internal reminder"));
    assert_no_summary_fallback_marker(&response);
}

#[tokio::test]
async fn web_search_live_stream_returns_client_tool_after_search_with_results() {
    use crate::settings::{
        BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider, WebSearchSettings,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let search_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "title": "Codex result",
                "url": "https://example.com/codex",
                "text": "Search content"
            }]
        })))
        .mount(&search_server)
        .await;

    let first_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-search\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_search\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Codex\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .mount(&first_model_server)
        .await;

    let followup_model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-patch\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_patch\",\"function\":{\"name\":\"apply_patch\",\"arguments\":\"{\\\"input\\\":\\\"patch\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .mount(&followup_model_server)
        .await;

    let first_response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", first_model_server.uri()))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let relay = RelayProfile {
        base_url: format!("{}/v1", followup_model_server.uri()),
        api_key: "sk-upstream".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    };
    let mut upstream = UpstreamProxyResponse {
        status_code: 200,
        is_stream: true,
        content_type: "text/event-stream; charset=utf-8".to_string(),
        wire_api: UpstreamWireApi::ChatCompletions,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        response: Some(first_response),
        web_search_context: None,
        exec_adapted: false,
        exec_outcome: None,
        upstream_reasoning_included: false,
        stream_prefix: Vec::new(),
        request_trace: None,
        websocket: None,
    };

    let mut settings = BackendSettings::default();
    settings.web_search = WebSearchSettings {
        enabled: true,
        provider: WebSearchProvider::Exa,
        exa_api_key: "exa-key".to_string(),
        exa_api_key_env: String::new(),
        tavily_api_key: String::new(),
        tavily_api_key_env: String::new(),
        result_limit: 1,
        max_rounds: 3,
        timeout_seconds: 5,
    };
    let context = WebSearchExecutionContext {
        rotation: Default::default(),
        relay,
        endpoint: format!("{}/v1/chat/completions", followup_model_server.uri()),
        chat_request: serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "search then patch" }],
            "stream": true,
            "tools": [
                { "type": "function", "function": { "name": "web_search", "parameters": { "type": "object" } } },
                { "type": "function", "function": { "name": "apply_patch", "parameters": { "type": "object" } } }
            ]
        }),
        original_request: serde_json::json!({
            "model": "fixture-model",
            "input": "search then patch",
            "stream": true,
            "tools": [
                { "type": "web_search" },
                { "type": "custom", "name": "apply_patch" }
            ]
        }),
        settings,
        original_user_agent: None,
        beta_features: None,
        search_endpoint: Some(format!("{}/search", search_server.uri())),
    };

    let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
        .await
        .unwrap();
    let (mut writer, _) = downstream.accept().await.unwrap();
    let forwarded = tokio::spawn(async move {
        let failure = deliver_search_fixture(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(
            failure.is_none(),
            "search then patch stream failed: {failure:?}"
        );
    });
    let mut response = Vec::new();
    reader.read_to_end(&mut response).await.unwrap();
    forwarded.await.unwrap();
    let response = String::from_utf8(response).unwrap();

    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert_eq!(response.matches("event: response.created").count(), 1);
    assert_eq!(response.matches("event: response.completed").count(), 1);
    assert!(!response.contains("event: response.failed"));
    assert!(response.contains("\"type\":\"web_search_call\""));
    assert!(response.contains("\"name\":\"apply_patch\""));
    assert!(response.contains("Web search results for query: Codex"));
    assert!(response.contains("1. Codex result - https://example.com/codex"));
    assert!(
        !response.contains("Search content"),
        "history injection must use the compact summary instead of full result content"
    );
    // 二段返回客户端工具时同样必须保持原类型收敛，搜索结果 reasoning 紧随其后。
    assert!(
        response.contains("\"type\":\"custom_tool_call\""),
        "apply_patch should close as custom_tool_call, got: {response}"
    );
    assert!(
        !response.contains("\"id\":\"ws_call_patch\""),
        "client tool must not be serialized as a web_search_call"
    );
    let completed = completed_response_from_sse(&response);
    let output_types = completed["response"]["output"]
        .as_array()
        .expect("completed response should have output array")
        .iter()
        .map(|item| item["type"].as_str().unwrap_or_default())
        .collect::<Vec<_>>();
    assert_eq!(
        output_types,
        ["web_search_call", "custom_tool_call", "reasoning"],
        "completed output items must preserve client tool type, got: {response}"
    );
    assert!(
        response.contains("event: response.reasoning_summary_text.delta"),
        "search summary should render in reasoning, got: {response}"
    );
    assert!(
        !response.contains("\"id\":\"msg_chatcmpl-patch_web_search_results\""),
        "search summary must not render as an assistant message"
    );

    assert_eq!(
        followup_model_server
            .received_requests()
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(search_server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn web_search_live_stream_passes_client_tool_calls_through() {
    use crate::settings::{
        BackendSettings, RelayProfile, RelayProtocol, WebSearchProvider, WebSearchSettings,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let model_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            concat!(
                "data: {\"id\":\"chatcmpl-client-tool\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"reasoning_content\":\"need a patch\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_patch\",\"function\":{\"name\":\"apply_patch\",\"arguments\":\"{\\\"input\\\":\\\"patch\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes()
            .to_vec(),
            "text/event-stream",
        ))
        .mount(&model_server)
        .await;

    let first_response = reqwest::Client::new()
        .post(format!("{}/v1/chat/completions", model_server.uri()))
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let relay = RelayProfile {
        base_url: format!("{}/v1", model_server.uri()),
        api_key: "sk-upstream".to_string(),
        protocol: RelayProtocol::ChatCompletions,
        ..RelayProfile::default()
    };
    let mut upstream = UpstreamProxyResponse {
        status_code: 200,
        is_stream: true,
        content_type: "text/event-stream; charset=utf-8".to_string(),
        wire_api: UpstreamWireApi::ChatCompletions,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        response: Some(first_response),
        web_search_context: None,
        upstream_reasoning_included: false,
        stream_prefix: Vec::new(),
        request_trace: None,
        exec_adapted: false,
        exec_outcome: None,
        websocket: None,
    };

    let mut settings = BackendSettings::default();
    settings.web_search = WebSearchSettings {
        enabled: true,
        provider: WebSearchProvider::Exa,
        exa_api_key: "exa-key".to_string(),
        exa_api_key_env: String::new(),
        tavily_api_key: String::new(),
        tavily_api_key_env: String::new(),
        result_limit: 1,
        max_rounds: 3,
        timeout_seconds: 5,
    };
    let context = WebSearchExecutionContext {
        rotation: Default::default(),
        relay,
        endpoint: format!("{}/v1/chat/completions", model_server.uri()),
        chat_request: serde_json::json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true,
            "tools": [
                { "type": "function", "function": { "name": "web_search", "parameters": { "type": "object" } } },
                { "type": "function", "function": { "name": "apply_patch", "parameters": { "type": "object" } } }
            ]
        }),
        original_request: serde_json::json!({
            "model": "fixture-model",
            "input": "hi",
            "stream": true,
            "tools": [
                { "type": "web_search" },
                { "type": "custom", "name": "apply_patch" }
            ]
        }),
        settings,
        original_user_agent: None,
        beta_features: None,
        search_endpoint: None,
    };

    let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
        .await
        .unwrap();
    let (mut writer, _) = downstream.accept().await.unwrap();
    let forwarded = tokio::spawn(async move {
        let failure = deliver_search_fixture(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "client tool stream failed: {failure:?}");
    });
    let mut response = Vec::new();
    reader.read_to_end(&mut response).await.unwrap();
    forwarded.await.unwrap();
    let response = String::from_utf8(response).unwrap();

    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(response.contains("need a patch"));
    assert!(response.contains("apply_patch"));
    assert_eq!(
        response
            .matches("event: response.custom_tool_call_input.delta")
            .count(),
        1
    );
    assert_eq!(response.matches("event: response.completed").count(), 1);
    assert!(!response.contains("event: response.failed"));
    assert!(!response.contains("web_search_call"));

    // 客户端工具必须交还 Codex 执行，不能在这里发起二段模型请求。
    assert!(model_server.received_requests().await.unwrap().len() == 1);
}

#[tokio::test]
async fn deliver_http_stream_keeps_success_when_client_closes_after_completed() {
    crate::extension_gateway::with_codex_response_plan_for_tests(Some(vec![]), async {
        let (response, mut upstream_socket) = open_sse(ANSWER).await;
        upstream_socket.shutdown().await.unwrap();
        let mut upstream = live_fixture(response, "http://127.0.0.1:1");
        upstream.web_search_context = None;

        let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
            .await
            .unwrap();
        let (mut writer, _) = downstream.accept().await.unwrap();

        // 客户端收到 response.completed 后立刻关连接（Windows 上常导致服务端 shutdown() 报 WSAECONNRESET）。
        let reader_task = tokio::spawn(async move {
            let mut client = client;
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            while let Ok(n) = client.read(&mut tmp).await {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if String::from_utf8_lossy(&buf).contains("event: response.completed") {
                    drop(client);
                    break;
                }
            }
        });

        let mut log = ProxyRequestLog::begin_with("POST", "/responses", None, None, true);
        log.record_upstream(&upstream);
        let (failure, _) = deliver_http_stream(
            &mut writer,
            &mut upstream,
            "/responses",
            None,
            ProxySessionHeaders::default(),
            false,
            &mut log,
        )
        .await
        .expect("完成事件已写出后关闭连接不应报错");
        reader_task.await.unwrap();
        assert_eq!(failure, None);
        assert!(log.entry.success);
        assert_eq!(log.entry.stream_outcome.as_deref(), Some("ok"));
    })
    .await;
}

#[tokio::test]
async fn mid_stream_downstream_write_error_marks_client_disconnect() {
    struct FailingSink;
    impl crate::launcher::SseSink for FailingSink {
        async fn send(&mut self, _bytes: &[u8]) -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "broken pipe",
            ))
        }
    }

    let (response, mut upstream_socket) = open_sse(ANSWER).await;
    upstream_socket.shutdown().await.unwrap();
    let mut upstream = live_fixture(response, "http://127.0.0.1:1");
    upstream.web_search_context = None;

    let mut log = ProxyRequestLog::begin_with("POST", "/responses", None, None, true);
    log.record_upstream(&upstream);
    let mut sink = FailingSink;
    let err = crate::launcher::forward_upstream_stream(
        &mut sink,
        &mut upstream,
        None,
        ProxySessionHeaders::default(),
        None,
        false,
        &mut None,
        &mut log,
    )
    .await
    .expect_err("下游写失败应返回 Err");
    assert!(err.to_string().contains("broken pipe"), "{err}");
    assert!(!log.entry.success);
    assert_eq!(log.entry.stream_outcome.as_deref(), Some("客户端提前断开"));
}

#[tokio::test]
async fn responses_passthrough_mid_stream_read_error_emits_synthetic_failed_event() {
    struct CollectSink(Vec<u8>);
    impl crate::launcher::SseSink for CollectSink {
        async fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            self.0.extend_from_slice(bytes);
            Ok(())
        }
    }

    // 构造 chunked 传输并在未发完当前 chunk 时强行断开，让 reqwest bytes_stream 产出读取 Err。
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_http_request(&mut socket).await.unwrap();
        let first_event = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"status\":\"in_progress\"}}\n\n";
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n50\r\npartial",
            first_event.len(),
            first_event
        );
        socket.write_all(header.as_bytes()).await.unwrap();
        drop(socket);
    });

    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(url)
        .send()
        .await
        .unwrap();
    let mut upstream = crate::launcher::final_response_gateway_tests::final_upstream();
    upstream.wire_api = UpstreamWireApi::Responses;
    upstream.response = Some(response);

    let mut log = ProxyRequestLog::begin_with("POST", "/responses", None, None, true);
    log.record_upstream(&upstream);
    let mut sink = CollectSink(Vec::new());
    let (failure, _) = crate::launcher::forward_upstream_stream(
        &mut sink,
        &mut upstream,
        None,
        ProxySessionHeaders::default(),
        None,
        false,
        &mut None,
        &mut log,
    )
    .await
    .unwrap();
    server.await.unwrap();

    assert!(failure.is_some(), "中途断流必须记录失败原因");
    assert!(!log.entry.success);
    let body = String::from_utf8(sink.0).unwrap();
    assert!(body.contains("event: response.created"), "{body}");
    assert!(body.contains("event: response.failed"), "{body}");
    assert!(body.contains("\"code\":\"stream_error\""), "{body}");
}

#[tokio::test]
async fn chat_completions_stream_prefix_is_forwarded_to_converter() {
    crate::extension_gateway::with_codex_response_plan_for_tests(Some(vec![]), async {
        // 场景 1：prefix 含首段正文，其余由上游流补齐。
        let first_chunk = "data: {\"id\":\"chatcmpl-p1\",\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n";
        let rest = concat!(
            "data: {\"id\":\"chatcmpl-p1\",\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (response, mut socket) = open_sse(rest).await;
        socket.shutdown().await.unwrap();
        let mut upstream = live_fixture(response, "http://127.0.0.1:1");
        upstream.web_search_context = None;
        upstream.stream_prefix = first_chunk.as_bytes().to_vec();
        let (body, log) = delivered(upstream).await;
        assert!(body.contains("\"delta\":\"hel\""), "{body}");
        assert!(body.contains("\"delta\":\"lo\""), "{body}");
        assert_eq!(body.matches("event: response.completed").count(), 1);
        assert_eq!(log.entry.stream_outcome.as_deref(), Some("ok"));

        // 场景 2：短响应（如 codex-auto-review）整个回答和 [DONE] 都已在 prefix 中，不挂等上游 EOF。
        let (response2, _keep_open_socket) = open_sse("").await;
        let mut upstream2 = live_fixture(response2, "http://127.0.0.1:1");
        upstream2.web_search_context = None;
        upstream2.stream_prefix = ANSWER.as_bytes().to_vec();
        let (body2, log2) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            delivered(upstream2),
        )
        .await
        .expect("prefix 已含 [DONE] 时不应挂等上游 EOF");
        assert!(body2.contains("\"delta\":\"answer\""), "{body2}");
        assert_eq!(body2.matches("event: response.completed").count(), 1);
        assert_eq!(log2.entry.stream_outcome.as_deref(), Some("ok"));
    })
    .await;
}

#[tokio::test]
async fn web_search_stream_preserves_chat_completions_stream_prefix() {
    crate::extension_gateway::with_codex_response_plan_for_tests(Some(vec![]), async {
        // 场景 1：启用 web_search_context 时，首段 delta 已在 stream_prefix 中、其余由响应流补齐。
        let first_chunk = "data: {\"id\":\"chatcmpl-ws-p1\",\"choices\":[{\"delta\":{\"content\":\"search \"}}]}\n\n";
        let rest = concat!(
            "data: {\"id\":\"chatcmpl-ws-p1\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (response, mut socket) = open_sse(rest).await;
        socket.shutdown().await.unwrap();
        let mut upstream = live_fixture(response, "http://127.0.0.1:1");
        assert!(upstream.web_search_context.is_some());
        upstream.stream_prefix = first_chunk.as_bytes().to_vec();
        let (body, log) = delivered(upstream).await;
        assert!(body.contains("\"delta\":\"search \""), "{body}");
        assert!(body.contains("\"delta\":\"ok\""), "{body}");
        assert_eq!(body.matches("event: response.completed").count(), 1);
        assert_eq!(log.entry.stream_outcome.as_deref(), Some("ok"));

        // 场景 2：整段短响应 + [DONE] 已全部落在 stream_prefix 中，同样不能丢弃或挂等上游 EOF。
        let (response2, _keep_open_socket) = open_sse("").await;
        let mut upstream2 = live_fixture(response2, "http://127.0.0.1:1");
        assert!(upstream2.web_search_context.is_some());
        upstream2.stream_prefix = ANSWER.as_bytes().to_vec();
        let (body2, log2) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            delivered(upstream2),
        )
        .await
        .expect("web_search 路径下 prefix 已含 [DONE] 时不应挂等上游 EOF");
        assert!(body2.contains("\"delta\":\"answer\""), "{body2}");
        assert_eq!(body2.matches("event: response.completed").count(), 1);
        assert_eq!(log2.entry.stream_outcome.as_deref(), Some("ok"));
    })
    .await;
}
