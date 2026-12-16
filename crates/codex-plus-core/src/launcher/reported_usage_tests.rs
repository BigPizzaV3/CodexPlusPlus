use super::*;
use serde_json::json;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

struct RestoreSettings(Option<PathBuf>);

impl Drop for RestoreSettings {
    fn drop(&mut self) {
        crate::paths::set_settings_path_for_tests(self.0.take());
        crate::builtin_takeover::invalidate();
    }
}

fn usage() -> Value {
    json!({"input_tokens":305936,"output_tokens":1552,"total_tokens":307488,
        "input_tokens_details":{"cached_tokens":305624}})
}

fn response(streaming: bool) -> String {
    let response = json!({"id":"fixture-response","status":"completed","usage":usage(),
        "output":[{"type":"message","id":"fixture-message","role":"assistant",
            "content":[{"type":"output_text","text":"Fixture summary."}]}]});
    if streaming {
        format!(
            "data: {}\n\n",
            json!({"type":"response.completed","response":response})
        )
    } else {
        response.to_string()
    }
}

fn request(streaming: bool, compact: bool) -> Value {
    json!({"model":"fixture","stream":streaming,
    "tools":if compact {json!([])} else {json!([
        {"type":"function","name":"lookup","parameters":{"type":"object"}}
    ])},
    "client_metadata":{"x-codex-turn-metadata":json!({
        "request_kind":if compact {"compaction"} else {"sampling"},
        "compaction":{"implementation":"responses"}
    }).to_string()},
    "input":[
        {"type":"web_search_call","id":"fixture-search","status":"completed",
            "action":{"type":"search","query":"fixture"}},
        {"role":"user","content":[{"type":"input_text",
            "text":if compact {"Fixture handoff."} else {"Fixture task."}}]}
    ]})
}

async fn helper_request(body: &Value, originator: &str) -> (String, Vec<u8>) {
    let identity = format!("Originator: {originator}\r\nX-Codex-Window-Id: fixture-window\r\n");
    helper_request_with_identity(body, &identity).await
}

async fn helper_request_with_identity(body: &Value, identity: &str) -> (String, Vec<u8>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, remote) = listener.accept().await.unwrap();
        handle_helper_connection(stream, Some(remote))
            .await
            .unwrap();
    });
    let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
    let body = body.to_string();
    let raw = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: {address}\r\n{identity}Thread-Id: fixture-thread\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    client.write_all(raw.as_bytes()).await.unwrap();
    let mut received = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), client.read_to_end(&mut received))
        .await
        .unwrap()
        .unwrap();
    server.await.unwrap();
    let end = find_header_end(&received).unwrap();
    (
        String::from_utf8(received[..end].to_vec()).unwrap(),
        received[end + 4..].to_vec(),
    )
}

fn write_settings(
    path: &Path,
    url: &str,
    enabled: bool,
    master: bool,
    buffered: bool,
    local: bool,
    search: bool,
) {
    let settings = json!({
        "enhancementsEnabled":master,
        "codexAppReportedUsageCompaction":enabled,
        "protocolProxyAutoRetry":buffered,
        "protocolProxyAutoRetryMode":if buffered {"buffered"} else {"streaming"},
        "relayProfilesEnabled":true,"activeRelayId":"usage-fixture",
        "relayProfiles":[{"id":"usage-fixture","name":"Usage fixture",
            "upstreamBaseUrl":format!("{url}/v1"),"baseUrl":format!("{url}/v1"),
            "apiKey":"fixture-only","protocol":"responses","relayMode":"pureApi",
            "localCompactionPromptAtEnd":local,"webSearchHistoryCompat":search}]
    });
    std::fs::write(path, serde_json::to_vec(&settings).unwrap()).unwrap();
}

#[tokio::test]
async fn helper_reported_usage_scopes_to_codex_clients_and_preserves_genuine_markers() {
    let _log_guard = crate::request_log::request_log_test_guard();
    let _settings_guard = crate::paths::settings_path_test_guard();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let _restore = RestoreSettings(crate::paths::set_settings_path_for_tests(Some(
        path.clone(),
    )));
    for streaming in [false, true] {
        for buffered in [false, true] {
            if buffered && !streaming {
                continue;
            }
            for (has_marker, local_upstream) in [(false, false), (true, false), (true, true)] {
                let genuine = has_marker && !local_upstream;
                for (originator, enabled, master) in [
                    ("Codex Desktop", true, true),
                    ("codex_work_desktop", true, true),
                    ("codex_work_desktop", false, true),
                    ("codex_work_desktop", true, false),
                    ("codex_cli_rs", true, true),
                    ("codex_exec", true, true),
                    ("fixture-other", true, true),
                    ("Codex Desktop", false, true),
                    ("Codex Desktop", true, false),
                ] {
                    let upstream = MockServer::start().await;
                    let mut reply = ResponseTemplate::new(200)
                        .set_body_string(response(streaming))
                        .insert_header(
                            "Content-Type",
                            if streaming {
                                "text/event-stream"
                            } else {
                                "application/json"
                            },
                        );
                    if has_marker {
                        reply = reply.insert_header("X-Reasoning-Included", "true");
                    }
                    if local_upstream {
                        reply = reply.insert_header("X-CodexPlus-Compaction-Usage", "reported");
                    }
                    Mock::given(method("POST"))
                        .respond_with(reply)
                        .expect(1)
                        .mount(&upstream)
                        .await;
                    write_settings(
                        &path,
                        &upstream.uri(),
                        enabled,
                        master,
                        buffered,
                        false,
                        false,
                    );
                    let body = request(streaming, false);
                    let (headers, received) = helper_request(&body, originator).await;
                    assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
                    let local = originator != "fixture-other" && enabled && master;
                    assert_eq!(
                        header_value_from_headers(&headers, "x-reasoning-included").as_deref(),
                        (local || genuine).then_some("true"),
                        "{originator} {enabled} {master}: {headers}"
                    );
                    assert_eq!(
                        header_value_from_headers(&headers, "x-codexplus-compaction-usage"),
                        (local && !genuine).then_some("reported".into())
                    );
                    let received: Value = if streaming {
                        let text = String::from_utf8(received).unwrap();
                        text.lines()
                            .filter_map(|line| line.strip_prefix("data: "))
                            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                            .find(|event| event["type"] == "response.completed")
                            .unwrap()["response"]
                            .clone()
                    } else {
                        serde_json::from_slice(&received).unwrap()
                    };
                    assert_eq!(
                        received["usage"],
                        usage(),
                        "Never rewrite reported usage or cached tokens"
                    );
                    let sent = upstream.received_requests().await.unwrap();
                    assert_eq!(sent[0].body_json::<Value>().unwrap(), body);
                    assert!(!sent[0].headers.contains_key("x-reasoning-included"));
                    assert!(!sent[0].headers.contains_key("x-codexplus-compaction-usage"));
                }
            }
        }
    }
}

#[tokio::test]
async fn helper_reported_usage_requires_codex_client_identity() {
    let _log_guard = crate::request_log::request_log_test_guard();
    let _settings_guard = crate::paths::settings_path_test_guard();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let _restore = RestoreSettings(crate::paths::set_settings_path_for_tests(Some(
        path.clone(),
    )));
    for (identity, enabled) in [
        ("", false),
        ("Originator: Codex Desktop\r\n", true),
        ("originator: codex_work_desktop\r\n", true),
        ("Originator: codex_work_desktop_other\r\n", false),
        ("Originator: CODEX_WORK_DESKTOP\r\n", false),
        ("User-Agent: codex_work_desktop\r\n", false),
        ("Originator: codex_cli_rs\r\n", true),
        ("Originator: codex_exec\r\n", true),
        ("Originator: fixture-other\r\n", false),
        ("X-Codex-Window-Id: fixture-window\r\n", false),
    ] {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(response(false))
                    .insert_header("Content-Type", "application/json"),
            )
            .expect(1)
            .mount(&upstream)
            .await;
        write_settings(&path, &upstream.uri(), true, true, false, false, false);
        let (headers, _) = helper_request_with_identity(&request(false, false), identity).await;
        assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
        assert_eq!(
            header_value_from_headers(&headers, "x-reasoning-included").is_some(),
            enabled
        );
        assert_eq!(
            header_value_from_headers(&headers, "x-codexplus-compaction-usage").is_some(),
            enabled
        );
    }
}

#[test]
fn reported_usage_new_desktop_identity_is_scoped_to_codex_gateway() {
    use crate::tools::ToolId;

    let _settings_guard = crate::paths::settings_path_test_guard();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let _restore = RestoreSettings(crate::paths::set_settings_path_for_tests(Some(
        path.clone(),
    )));
    write_settings(&path, "http://127.0.0.1", true, true, false, false, false);
    let headers = "POST /gw/codex/v1/responses HTTP/1.1\r\nOriginator: codex_work_desktop\r\n\r\n";
    let identity = crate::gateway::server::client_identity_headers(&ToolId::Codex, headers);
    let applies = |agent| codex_reported_usage_policy(&ProxyOpener::Gateway(agent), &identity);
    assert!(applies(ToolId::Codex));
    crate::extension_gateway::with_replaced_segments_sync(&["builtin:reported-usage-compaction"], || {
        assert!(!applies(ToolId::Codex));
    });
    // WebSocket 握手直接提取身份头，其他 Agent 即使带同一标识也不能套用 Codex 的策略。
    assert!(!applies(ToolId::Grok));
    assert!(!applies(ToolId::Unknown("fixture".into())));
}

#[tokio::test]
async fn helper_reported_usage_coexists_with_local_cache_and_search_repair() {
    let _log_guard = crate::request_log::request_log_test_guard();
    let _settings_guard = crate::paths::settings_path_test_guard();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let _restore = RestoreSettings(crate::paths::set_settings_path_for_tests(Some(
        path.clone(),
    )));
    for streaming in [false, true] {
        for (local, search) in [(false, false), (false, true), (true, false), (true, true)] {
            let upstream = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_string(response(streaming))
                        .insert_header(
                            "Content-Type",
                            if streaming {
                                "text/event-stream"
                            } else {
                                "application/json"
                            },
                        ),
                )
                .expect(2)
                .mount(&upstream)
                .await;
            write_settings(&path, &upstream.uri(), true, true, false, local, search);
            helper_request(&request(streaming, false), "Codex Desktop").await;
            let compact = request(streaming, true);
            let (headers, received) = helper_request(&compact, "Codex Desktop").await;
            assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
            assert_eq!(
                header_value_from_headers(&headers, "x-codexplus-compaction-usage"),
                Some("reported".into())
            );
            assert!(String::from_utf8_lossy(&received).contains("Fixture summary."));
            let sent = upstream.received_requests().await.unwrap();
            let sent: Value = sent[1].body_json().unwrap();
            assert_eq!(
                sent["input"], compact["input"],
                "Keep search history intact"
            );
            let tools = sent["tools"].as_array().unwrap();
            assert_eq!(tools.iter().any(|tool| tool["type"] == "function"), local);
            assert_eq!(
                tools.iter().any(|tool| tool["type"] == "web_search"),
                search
            );
            if local || search {
                assert_eq!(sent["tool_choice"], "none");
            }
        }
    }
}

#[tokio::test]
async fn helper_reported_usage_does_not_mask_compaction_errors_or_retry() {
    let _log_guard = crate::request_log::request_log_test_guard();
    let _settings_guard = crate::paths::settings_path_test_guard();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let _restore = RestoreSettings(crate::paths::set_settings_path_for_tests(Some(
        path.clone(),
    )));
    for status in [400, 200] {
        let upstream = MockServer::start().await;
        let body = if status == 200 {
            "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"fixture_error\",\"message\":\"response protection is unavailable\"}}}\n\n"
        } else {
            "{\"error\":{\"code\":\"fixture_error\",\"message\":\"response protection is unavailable\"}}"
        };
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status)
                    .set_body_string(body)
                    .insert_header(
                        "Content-Type",
                        if status == 200 {
                            "text/event-stream"
                        } else {
                            "application/json"
                        },
                    ),
            )
            .expect(1)
            .mount(&upstream)
            .await;
        write_settings(&path, &upstream.uri(), true, true, false, true, true);
        let (headers, received) =
            helper_request(&request(status == 200, true), "Codex Desktop").await;
        assert!(
            headers.starts_with(&format!("HTTP/1.1 {status}")),
            "{headers}"
        );
        let text = String::from_utf8(received).unwrap();
        assert!(
            text.contains("response protection is unavailable"),
            "{text}"
        );
        assert!(!text.contains("\"type\":\"response.completed\""));
        assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
    }
}

/// #3333：Responses WebSocket 路径也要按同一口径给 Codex 打标记。Codex 只在握手响应里读
/// X-Reasoning-Included，整条连接都按它判断上报用量是否已含推理。
#[tokio::test]
async fn helper_reported_usage_marks_websocket_handshake() {
    let _log_guard = crate::request_log::request_log_test_guard();
    let _settings_guard = crate::paths::settings_path_test_guard();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("settings.json");
    let _restore = RestoreSettings(crate::paths::set_settings_path_for_tests(Some(
        path.clone(),
    )));
    // WS 默认关，这里测打开之后的握手。
    let _gateway = crate::gateway::store::GatewayPathTestScope::new(temp.path());
    let enabled_ws: crate::gateway::store::GatewaySettings =
        serde_json::from_value(json!({"version":3,"responsesWebsocket":true,"autoModels":false})).unwrap();
    crate::gateway::store::GatewayStore::default().save(&enabled_ws).unwrap();
    for (originator, enabled, master, marked) in [
        ("Codex Desktop", true, true, true),
        ("codex_work_desktop", true, true, true),
        ("codex_work_desktop", false, true, false),
        ("codex_work_desktop", true, false, false),
        ("codex_work_desktop_other", true, true, false),
        ("codex_cli_rs", true, true, true),
        ("fixture-other", true, true, false),
        ("Codex Desktop", false, true, false),
        ("Codex Desktop", true, false, false),
    ] {
        let upstream = MockServer::start().await;
        write_settings(&path, &upstream.uri(), enabled, master, false, false, false);
        crate::builtin_takeover::invalidate();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, remote) = listener.accept().await.unwrap();
            let _ = handle_helper_connection(stream, Some(remote)).await;
        });
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        let raw = format!(
            "GET /v1/responses HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nOriginator: {originator}\r\n\r\n"
        );
        client.write_all(raw.as_bytes()).await.unwrap();
        let mut received = Vec::new();
        let mut buffer = [0u8; 1024];
        while find_header_end(&received).is_none() {
            let read = tokio::time::timeout(Duration::from_secs(10), client.read(&mut buffer))
                .await
                .unwrap()
                .unwrap();
            assert!(read > 0, "握手响应没读完：{}", String::from_utf8_lossy(&received));
            received.extend_from_slice(&buffer[..read]);
        }
        let headers = String::from_utf8_lossy(&received[..find_header_end(&received).unwrap()]).to_string();
        assert!(headers.starts_with("HTTP/1.1 101"), "{originator} {enabled} {master}: {headers}");
        assert_eq!(
            header_value_from_headers(&headers, "x-reasoning-included").as_deref(),
            marked.then_some("true"),
            "{originator} {enabled} {master}: {headers}"
        );
        assert_eq!(
            header_value_from_headers(&headers, "x-codexplus-compaction-usage"),
            marked.then_some("reported".into())
        );
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    }
}
