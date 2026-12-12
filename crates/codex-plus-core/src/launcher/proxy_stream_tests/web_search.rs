use super::common::{
    assert_no_summary_fallback_marker, assert_summary_fallback_marker, completed_response_from_sse,
};
use super::helpers::{
    assert_transient_followup_diagnostic, sse_chat_answer, sse_chat_search_call,
    web_search_diagnostic_events,
};
use crate::launcher::web_search_stream::WebSearchTestRetryDelayGuard;
use crate::launcher::{forward_web_search_protocol_proxy_stream, read_http_request};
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
        let (failure, _, _, _) = forward_web_search_protocol_proxy_stream(
            &mut writer,
            &mut upstream,
            context,
            session_headers,
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "web search stream failed: {failure:?}");
        writer.shutdown().await.unwrap();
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
        let (failure, _, _, _) = forward_web_search_protocol_proxy_stream(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "web search stream failed: {failure:?}");
        writer.shutdown().await.unwrap();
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
        let (failure, _, _, _) = forward_web_search_protocol_proxy_stream(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "web search stream failed: {failure:?}");
        writer.shutdown().await.unwrap();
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
        let (failure, _, _, _) = forward_web_search_protocol_proxy_stream(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "web search stream failed: {failure:?}");
        writer.shutdown().await.unwrap();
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
        let (failure, _, _, _) = forward_web_search_protocol_proxy_stream(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "web search stream failed: {failure:?}");
        writer.shutdown().await.unwrap();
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
        let (failure, _, _, _) = forward_web_search_protocol_proxy_stream(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "web search stream failed: {failure:?}");
        writer.shutdown().await.unwrap();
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
        let (failure, _, _, _) = forward_web_search_protocol_proxy_stream(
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
        writer.shutdown().await.unwrap();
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
        let (failure, _, _, _) = forward_web_search_protocol_proxy_stream(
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
        writer.shutdown().await.unwrap();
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
        let (failure, _, _, _) = forward_web_search_protocol_proxy_stream(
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
        writer.shutdown().await.unwrap();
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
        let (failure, _, _, _) = forward_web_search_protocol_proxy_stream(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "round limit must degrade: {failure:?}");
        writer.shutdown().await.unwrap();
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
        let (failure, _, _, _) = forward_web_search_protocol_proxy_stream(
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
        writer.shutdown().await.unwrap();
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
        let (failure, _, _, _) = forward_web_search_protocol_proxy_stream(
            &mut writer,
            &mut upstream,
            context,
            ProxySessionHeaders::default(),
        )
        .await
        .unwrap();
        assert!(failure.is_none(), "client tool stream failed: {failure:?}");
        writer.shutdown().await.unwrap();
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
