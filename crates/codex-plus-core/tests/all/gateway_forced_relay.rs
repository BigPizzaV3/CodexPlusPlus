//! 网关用的「强制上游」钩子：绕过当前供应商、聚合与模型映射，只发往指定供应商。

use codex_plus_core::protocol_proxy::{
    ForcedRelay, ProxySessionHeaders, open_responses_proxy_request_for_relay,
};
use codex_plus_core::settings::{BackendSettings, RelayMode, RelayProfile, RelayProtocol};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn capture_once(listener: tokio::net::TcpListener, status: u16, body: String) -> Value {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut buffer = Vec::new();
    let mut chunk = [0; 4096];
    let (end, length) = loop {
        let read = stream.read(&mut chunk).await.unwrap();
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
    let response = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
    serde_json::from_slice(&buffer[end..end + length]).unwrap()
}

fn relay(id: &str, base_url: String) -> RelayProfile {
    RelayProfile {
        id: id.into(),
        name: id.into(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::ChatCompletions,
        base_url,
        api_key: format!("sk-{id}"),
        model_list: "listed-model".into(),
        ..RelayProfile::default()
    }
}

fn chat_completion() -> String {
    json!({
        "id": "c", "object": "chat.completion", "model": "x",
        "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }]
    })
    .to_string()
}

#[tokio::test]
async fn forced_relay_ignores_active_relay_and_applies_model_override() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    // 当前供应商指向一个不可达地址：强制上游不能读它。
    let settings = BackendSettings {
        active_relay_id: "active".into(),
        relay_profiles: vec![relay("active", "http://127.0.0.1:9/v1".into())],
        protocol_proxy_map_unlisted_models: true,
        ..BackendSettings::default()
    };
    let capture = tokio::spawn(capture_once(listener, 200, chat_completion()));
    let body = json!({
        "model": "client-model-not-listed",
        "input": [{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] }]
    })
    .to_string();
    let response = open_responses_proxy_request_for_relay(
        &body,
        settings,
        ForcedRelay {
            relay: relay("forced", base),
            upstream_model: Some("forced-model".into()),
            auto_retry: false,
            gateway_retry: None,
        },
        None,
        "/responses",
        ProxySessionHeaders::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(response.status_code, 200);
    let upstream = capture.await.unwrap();
    assert_eq!(upstream["model"], "forced-model");
}

#[tokio::test]
async fn forced_relay_without_override_keeps_client_model_and_skips_unlisted_mapping() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let forced = relay("forced", base);
    let settings = BackendSettings {
        active_relay_id: "forced".into(),
        relay_profiles: vec![forced.clone()],
        protocol_proxy_map_unlisted_models: true,
        ..BackendSettings::default()
    };
    let capture = tokio::spawn(capture_once(
        listener,
        503,
        "{\"error\":{\"message\":\"busy\"}}".into(),
    ));
    let body = json!({ "model": "unlisted", "input": "hi" }).to_string();
    let response = open_responses_proxy_request_for_relay(
        &body,
        settings,
        ForcedRelay {
            relay: forced,
            upstream_model: None,
            auto_retry: false,
            gateway_retry: None,
        },
        None,
        "/responses",
        ProxySessionHeaders::default(),
        None,
    )
    .await
    .unwrap();
    // 关掉自动重试时 503 直接交回，由网关自己决定是否换上游。
    assert_eq!(response.status_code, 503);
    assert_eq!(capture.await.unwrap()["model"], "unlisted");
}

async fn read_http_json(stream: &mut tokio::net::TcpStream) -> Value {
    let mut buffer = Vec::new();
    let mut chunk = [0; 4096];
    let (end, length) = loop {
        let read = stream.read(&mut chunk).await.unwrap();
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
    serde_json::from_slice(&buffer[end..end + length]).unwrap()
}

fn responses_relay(id: &str, base_url: String) -> RelayProfile {
    RelayProfile {
        id: id.into(),
        name: id.into(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        base_url,
        api_key: format!("sk-{id}"),
        model_list: "deepseek-flash".into(),
        ..RelayProfile::default()
    }
}

#[tokio::test]
async fn codex_title_request_strips_tools_before_forwarding_to_responses_upstream() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let forced = responses_relay("deepseek", base);
    let settings = BackendSettings {
        active_relay_id: "deepseek".into(),
        relay_profiles: vec![forced.clone()],
        ..BackendSettings::default()
    };
    let ok_response = json!({
        "id": "resp_title_1",
        "object": "response",
        "status": "completed",
        "output": [{
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "{\"title\":\"测试标题\",\"description\":\"测试描述\"}"}]
        }]
    })
    .to_string();
    let capture = tokio::spawn(capture_once(listener, 200, ok_response));
    let body = json!({
        "model": "gpt-6-luna",
        "client_metadata": {
            "x-codex-turn-metadata": "{\"turn_trigger\":\"thread_title\"}"
        },
        "input": [
            {
                "type": "additional_tools",
                "tools": [{ "type": "custom", "name": "exec" }]
            },
            {
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "Write a Workstream title and description in the user's language.\n\nUser prompt: 你好"
                }]
            }
        ],
        "tools": [
            { "type": "custom", "name": "exec", "description": "Run code" },
            { "type": "custom", "name": "apply_patch", "description": "Patch files" }
        ],
        "tool_choice": "auto",
        "parallel_tool_calls": true,
        "text": {
            "format": {
                "type": "json_schema",
                "name": "thread_title",
                "schema": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string" },
                        "description": { "type": "string" }
                    },
                    "required": ["title", "description"]
                }
            }
        }
    })
    .to_string();
    let response = open_responses_proxy_request_for_relay(
        &body,
        settings,
        ForcedRelay {
            relay: forced,
            upstream_model: Some("deepseek-flash".into()),
            auto_retry: false,
            gateway_retry: None,
        },
        None,
        "/responses",
        ProxySessionHeaders::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(response.status_code, 200);
    let upstream = capture.await.unwrap();
    assert_eq!(upstream["model"], "deepseek-flash");
    assert!(upstream.get("tools").is_none(), "纯消息起名请求不应携带 tools：{upstream}");
    assert!(upstream.get("tool_choice").is_none(), "纯消息起名请求不应携带 tool_choice：{upstream}");
    assert!(
        upstream.get("parallel_tool_calls").is_none(),
        "纯消息起名请求不应携带 parallel_tool_calls：{upstream}"
    );
    assert_eq!(upstream["text"]["format"]["type"], "json_schema");
    let input = upstream["input"].as_array().unwrap();
    assert_eq!(input.len(), 1, "additional_tools 输入项应一并清理：{upstream}");
    assert_eq!(input[0]["type"], "message");
}

#[tokio::test]
async fn responses_exec_retry_handles_rejection_with_request_id_suffix_and_preserves_forked_title_tool_history() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let forced = responses_relay("deepseek-fork", base);
    let settings = BackendSettings {
        active_relay_id: "deepseek-fork".into(),
        relay_profiles: vec![forced.clone()],
        ..BackendSettings::default()
    };
    let server = tokio::spawn(async move {
        let mut received = Vec::new();
        for attempt in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let req = read_http_json(&mut stream).await;
            received.push(req);
            let (status, resp_body) = if attempt == 0 {
                (
                    400,
                    json!({
                        "error": {
                            "message": "Unsupported custom tool: 'exec'. Only 'apply_patch' is supported. (request_id: 854c982a-d0dc-47d6-80f0-d533a2849dd3)",
                            "type": "invalid_request_error",
                            "param": null,
                            "code": "invalid_request_error"
                        }
                    })
                    .to_string(),
                )
            } else {
                (
                    200,
                    json!({
                        "id": "resp_fork_ok",
                        "object": "response",
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": "{\"title\":\"分叉标题\",\"description\":\"分叉描述\"}"}]
                        }]
                    })
                    .to_string(),
                )
            };
            let reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{resp_body}",
                resp_body.len()
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        }
        received
    });

    // 含工具调用历史的分叉起名请求：不能粗暴删掉 tools，应依赖 exec 兼容协商重试。
    let body = json!({
        "model": "gpt-6-luna",
        "input": [
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "查一下状态" }] },
            { "type": "custom_tool_call", "id": "ctc_1", "call_id": "call_1", "name": "exec", "input": "pwd" },
            { "type": "custom_tool_call_output", "id": "ctco_1", "call_id": "call_1", "output": "/repo" },
            {
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "You are in a fork of an existing Codex thread.\nFill the structured description field."
                }]
            }
        ],
        "tools": [
            { "type": "custom", "name": "exec", "description": "Run code" },
            { "type": "custom", "name": "apply_patch", "description": "Patch files" }
        ]
    })
    .to_string();
    let response = open_responses_proxy_request_for_relay(
        &body,
        settings,
        ForcedRelay {
            relay: forced,
            upstream_model: Some("deepseek-flash".into()),
            auto_retry: false,
            gateway_retry: None,
        },
        None,
        "/responses",
        ProxySessionHeaders::default(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(response.status_code, 200, "带 request_id 后缀的 exec 400 应触发兼容重试并成功");
    let received = server.await.unwrap();
    assert_eq!(received.len(), 2);
    assert_eq!(received[0]["tools"][0]["type"], "custom");
    assert_eq!(received[1]["tools"][0]["type"], "function");
    assert_eq!(received[1]["tools"][0]["name"], "exec");
}
