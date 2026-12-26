use super::*;
use crate::gateway::store::{AgentBinding, GatewayPathTestScope};
use crate::settings::{RelayApiKey, RelayProfile};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TYPE: &str = "multipart/form-data; boundary=\"probe-boundary\"";
const MP4: &[u8] = b"--probe-boundary\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nuser_data\r\n--probe-boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"probe.mp4\"\r\nContent-Type: video/mp4\r\n\r\n\x00\x00\x00\x18ftypmp42\xff\x00\x80\r\n--probe-boundary--\r\n";
const RESPONSES: &str = "/gw/codex/v1/responses";
const FILES: &str = "/gw/codex/v1/files";

fn headers(id: &str) -> String {
    format!("{PROVIDER}: {id}\r\nContent-Type: {TYPE}\r\n")
}

fn video(id: &str) -> Value {
    json!({
        "model": "astra", "stream": false,
        "tools": [{"type":"video_read", "execution":"server"}],
        "input": [{"role":"user", "content":[
            {"type":"input_video_reference", "execution":"server", "file_id":id},
            {"type":"input_text", "text":"describe the video"}
        ]}]
    })
}

fn config(listener: &TcpListener) -> GatewaySettings {
    let mut gateway = GatewaySettings::default();
    gateway.bindings.insert("codex".into(), AgentBinding {
        enabled: true,
        token: "local-test-token".into(),
        model: "astra".into(),
        ..Default::default()
    });
    // 同一个模拟服务的两个前缀代表同名模型的两家供应商，第二家才是上传目标。
    for id in ["files-first", "files-second"] {
        let mut relay = RelayProfile {
            id: id.into(),
            name: id.into(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::Responses,
            base_url: format!("http://{}/{id}/v1", listener.local_addr().unwrap()),
            model: "astra".into(),
            model_list: "astra".into(),
            api_key: format!("test-{id}"),
            gateway_proxy: Some("direct".into()),
            ..Default::default()
        };
        crate::relay_config::normalize_relay_profile_for_storage(&mut relay).unwrap();
        let mut provider = GatewayProvider::new(relay, "manual");
        provider.proxy = "direct".into();
        provider.extra.insert("responsesFiles".into(), json!(true));
        gateway.providers.push(provider);
    }
    gateway
}

async fn mock(listener: &TcpListener, status: u16, reply: Value) -> (String, Vec<u8>) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut bytes = Vec::new();
    let mut buf = [0; 4096];
    let (headers, body) = loop {
        let n = stream.read(&mut buf).await.unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&buf[..n]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8(bytes[..end].to_vec()).unwrap();
            let length: usize = header(&headers, "content-length").unwrap().unwrap_or("0").parse().unwrap();
            if bytes.len() >= end + 4 + length {
                break (headers, bytes[end + 4..].to_vec());
            }
        }
    };
    let location = if status == 307 { "Location: /files-first/v1/files\r\n" } else { "" };
    let reply = reply.to_string();
    let answer = format!(
        "HTTP/1.1 {status} Test\r\n{location}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()
    );
    stream.write_all(answer.as_bytes()).await.unwrap();
    (headers, body)
}

// 同线程调用入口，GatewayPathTestScope 的路径覆盖只在当前测试线程内生效。
async fn call(method: &str, path: &str, extra: &str, body: &[u8]) -> (u16, Value) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    let (mut server, _) = listener.accept().await.unwrap();
    let headers = format!("{method} {path} HTTP/1.1\r\nAuthorization: Bearer local-test-token\r\n{extra}\r\n");
    Box::pin(crate::gateway::server::handle(&mut server, method, path, &headers, body, vec![], None)).await.unwrap();
    drop(server);
    let mut answer = String::new();
    client.read_to_string(&mut answer).await.unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    (head.split_whitespace().nth(1).unwrap().parse().unwrap(), serde_json::from_str(body).unwrap())
}

#[tokio::test]
async fn authenticated_upload_reference_and_delete_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let _scope = GatewayPathTestScope::new(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut gateway = config(&listener);
    gateway.providers[1].max_output_tokens = Some(512);
    gateway.providers[1].model_max_output_tokens.insert("astra".into(), 256);
    GatewayStore::default().save(&gateway).unwrap();
    let upload_headers = headers("files-second");
    let invalid = format!("x-api-key: incorrect\r\n{upload_headers}");
    assert_eq!(call("POST", FILES, &invalid, MP4).await.0, 401);
    let check = async {
        let ((status, file), (head, bytes)) = tokio::join!(
            call("POST", FILES, &upload_headers, MP4),
            mock(&listener, 201, json!({"id":"file-shared", "purpose":"user_data"}))
        );
        assert_eq!(status, 201, "{file}");
        assert!(head.starts_with("POST /files-second/v1/files HTTP/"));
        assert_eq!(header(&head, "Content-Type").unwrap(), Some(TYPE));
        assert_eq!(header(&head, "Authorization").unwrap(), Some("Bearer test-files-second"));
        assert!(!head.contains("local-test-token"));
        assert_eq!(header(&head, PROVIDER).unwrap(), None);
        assert_eq!(bytes, MP4);
        let id = file["id"].as_str().unwrap();
        let path = binding_path(id).unwrap();
        let record = fs::read_to_string(&path).unwrap();
        assert!(!record.contains("test-files-second") && !record.contains("probe.mp4"));
        let mut request = video(id);
        request["max_output_tokens"] = json!(8192);
        let request = request.to_string();
        let ((status, answer), (head, bytes)) = tokio::join!(
            call("POST", RESPONSES, "Content-Type: application/json\r\n", request.as_bytes()),
            mock(&listener, 200, json!({"object":"response","id":"resp-ok","status":"completed","output":[]}))
        );
        assert_eq!(status, 200, "{answer}");
        assert!(head.starts_with("POST /files-second/v1/responses HTTP/"));
        assert_eq!(header(&head, "Authorization").unwrap(), Some("Bearer test-files-second"));
        let mut expected = video("file-shared");
        expected["max_output_tokens"] = json!(256);
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);
        let delete_path = format!("{FILES}/{id}");
        let ((status, _), _) = tokio::join!(
            call("DELETE", &delete_path, "", b""),
            mock(&listener, 503, json!({"error":"temporarily unavailable"}))
        );
        assert_eq!(status, 503);
        assert!(path.is_file());
        let ((status, deleted), (head, _)) = tokio::join!(
            call("DELETE", &delete_path, "", b""),
            mock(&listener, 200, json!({"id":"file-shared","deleted":true}))
        );
        assert_eq!(status, 200);
        assert!(head.starts_with("DELETE /files-second/v1/files/file-shared HTTP/"));
        assert_eq!(header(&head, "Authorization").unwrap(), Some("Bearer test-files-second"));
        assert_eq!(deleted["id"], id);
        assert!(!path.exists());
        assert_eq!(call("DELETE", &delete_path, "", b"").await.0, 400);
        assert_eq!(call("POST", RESPONSES, "", request.as_bytes()).await.0, 400);
    };
    tokio::time::timeout(Duration::from_secs(10), check).await.unwrap();
}

#[tokio::test]
async fn bound_response_cancel_releases_its_key_and_unauthorized_never_fails_over() {
    let _guard = crate::request_log::request_log_test_guard();
    let dir = tempfile::tempdir().unwrap();
    let _scope = GatewayPathTestScope::new(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut gateway = config(&listener);
    let id = "files-cancel-fixture";
    gateway.providers[1].relay.id = id.into();
    gateway.providers[1].key_concurrency = Some(1);
    GatewayStore::default().save(&gateway).unwrap();
    let gateway = GatewayStore::default().load().unwrap();
    let key = target(&gateway, id).unwrap().key;
    let limits = gateway.provider(id).unwrap().key_limits();
    let check = async {
        let upload_headers = headers(id);
        let ((status, file), _) = tokio::join!(
            call("POST", FILES, &upload_headers, MP4),
            mock(&listener, 201, json!({"id":"file-owner", "purpose":"user_data"}))
        );
        assert_eq!(status, 201);
        let body = video(file["id"].as_str().unwrap()).to_string();
        let ((status, _), ()) = tokio::join!(call("POST", RESPONSES, "", body.as_bytes()), async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            assert!(stream.read(&mut buf).await.unwrap() > 0);
            let active = crate::request_log::running_requests().into_iter()
                .find(|entry| entry.relay_id == id).unwrap();
            assert_eq!(active.attempts, 1);
            assert!(matches!(key_pool::limit_state(&key, limits, Instant::now()), key_pool::KeyLimitState::Full { .. }));
            assert!(crate::request_log::cancel_live_request(&active.id));
            stream.read_to_end(&mut Vec::new()).await.unwrap();
        });
        assert_eq!(status, 499);
        assert_eq!(key_pool::limit_state(&key, limits, Instant::now()), key_pool::KeyLimitState::Free);
        let ((status, _), (head, _)) = tokio::join!(
            call("POST", RESPONSES, "", body.as_bytes()),
            mock(&listener, 401, json!({"error":{"message":"mock denied"}}))
        );
        assert_eq!(status, 401);
        assert!(head.starts_with("POST /files-second/v1/responses "));
        assert!(target(&gateway, id).is_err());
        assert_ne!(call("POST", RESPONSES, "", body.as_bytes()).await.0, 200);
    };
    tokio::time::timeout(Duration::from_secs(8), check).await.unwrap();
}

#[tokio::test]
async fn native_upload_is_opt_in_and_never_follows_a_changed_target() {
    let dir = tempfile::tempdir().unwrap();
    let _scope = GatewayPathTestScope::new(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut gateway = config(&listener);
    let raw = format!("Content-Type: {TYPE}\r\n");
    assert!(upload_target(&gateway, &raw).is_err());
    set_default_upload_provider(&mut gateway, "files-first", true).unwrap();
    set_default_upload_provider(&mut gateway, "files-second", true).unwrap();
    assert!(!gateway.providers[0].extra.contains_key("responsesFilesDefault"));
    assert_eq!(upload_target(&gateway, &headers("files-first")).unwrap().provider.relay.id, "files-first");
    for header in [headers(""), headers("nonexistent"), headers("a,b"), headers("files-second").repeat(2)] {
        assert!(upload_target(&gateway, &header).is_err());
    }
    GatewayStore::default().save(&gateway).unwrap();
    let check = async {
        let ((status, file), (head, bytes)) = tokio::join!(
            call("POST", FILES, &raw, MP4),
            mock(&listener, 201, json!({"id":"file-native", "purpose":"user_data"}))
        );
        assert_eq!(status, 201, "{file}");
        assert!(head.starts_with("POST /files-second/v1/files HTTP/"));
        assert_eq!(bytes, MP4);
        assert!(file["id"].as_str().unwrap().starts_with(PREFIX));
    };
    tokio::time::timeout(Duration::from_secs(5), check).await.unwrap();
    let valid = gateway.clone();
    gateway.providers[0].extra.insert("responsesFilesDefault".into(), json!(true));
    assert!(upload_target(&gateway, &raw).is_err());
    let mut gateway = valid.clone();
    gateway.providers[1].relay.api_key = "changed".into();
    assert!(upload_target(&gateway, &raw).is_err());
    let mut gateway = valid.clone();
    gateway.providers[1].relay.upstream_base_url = "https://other.example.test/v1".into();
    assert!(upload_target(&gateway, &raw).is_err());
    let mut gateway = valid;
    gateway.providers[1].enabled = false;
    assert!(upload_target(&gateway, &raw).is_err());
    set_default_upload_provider(&mut gateway, "files-second", false).unwrap();
    assert!(upload_target(&gateway, &raw).is_err());
}

#[tokio::test]
async fn disabled_or_ambiguous_uploads_never_reach_an_upstream() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut gateway = config(&listener);
    let valid = headers("files-second");
    for p in &mut gateway.providers {
        p.extra.clear();
    }
    assert_eq!(upload(&gateway, &valid, MP4).await.unwrap_err().0, 404);
    assert!(open_if_bound(&gateway, &ToolId::Codex, RESPONSES, &mut video("file-existing"), None, None).await.is_none());
    gateway.providers[1].extra.insert("responsesFiles".into(), json!(true));
    let malformed = [
        String::new(), headers("files-first"), headers("unknown"),
        format!("{valid}{PROVIDER}: files-first\r\n"),
        format!("{PROVIDER}: files-second\r\nContent-Type: multipart/form-data\r\n"),
        valid.replace("probe-boundary", "wrong"),
        format!("{valid}Content-Encoding: gzip\r\n"),
    ];
    for input in malformed {
        assert_eq!(upload(&gateway, &input, MP4).await.unwrap_err().0, 400);
    }
    assert!(delete(&gateway, "", "file-cpx-../other").await.is_err());
    let relay = &mut gateway.providers[1].relay;
    relay.protocol = RelayProtocol::ChatCompletions;
    assert!(target(&gateway, "files-second").is_err());
    let relay = &mut gateway.providers[1].relay;
    relay.protocol = RelayProtocol::Responses;
    relay.api_keys.push(RelayApiKey { id: "second".into(), name: "second".into(), api_key: "other".into() });
    assert!(target(&gateway, "files-second").is_err());
    gateway.providers[1].relay.api_keys.pop();
    gateway.bindings.get_mut("codex").unwrap().pool_exclude.push("files-second".into());
    assert!(target(&gateway, "files-second").is_err());
}

async fn reference_status(gateway: &GatewaySettings, request: &mut Value) -> u16 {
    open_if_bound(gateway, &ToolId::Codex, RESPONSES, request, None, None)
        .await
        .expect("本地文件引用不能回落到普通路由")
        .0
        .status_code
}

#[tokio::test]
async fn same_upstream_ids_cannot_cross_accounts_or_follow_redirects() {
    let dir = tempfile::tempdir().unwrap();
    let _scope = GatewayPathTestScope::new(dir.path());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut gateway = config(&listener);
    // 此用例会替换 Key，使用独立供应商，避免与其他用例已登记的同名凭据相互影响。
    gateway.providers[0].relay.id = "binding-first".into();
    gateway.providers[1].relay.id = "binding-second".into();
    GatewayStore::default().save(&gateway).unwrap();
    let check = async {
        let mut ids = Vec::new();
        for name in ["binding-first", "binding-second"] {
            let h = headers(name);
            let (uploaded, _) = tokio::join!(upload(&gateway, &h, MP4), mock(&listener, 200, json!({"id":"file-same"})));
            ids.push(uploaded.unwrap().1["id"].as_str().unwrap().to_string());
        }
        assert_ne!(ids[0], ids[1]);
        let mut mixed = video(&ids[0]);
        mixed["input"][0]["content"][1] = video(&ids[1])["input"][0]["content"][0].clone();
        assert_eq!(reference_status(&gateway, &mut mixed).await, 400);
        let mut prompt = json!({"model":"astra", "prompt":{"variables":{"upload":{"file_id":ids[1]}}},
            "tools":[{"type":"code_interpreter", "container":{"file_ids":[ids[0]]}}]});
        assert_eq!(reference_status(&gateway, &mut prompt).await, 400);
        assert!(delete(&gateway, &headers("binding-first"), &ids[1]).await.is_err());
        let mut wrong = video(&ids[1]);
        wrong["model"] = json!("binding-first/astra");
        assert_eq!(reference_status(&gateway, &mut wrong).await, 400);
        let mut valid = video(&ids[1]);
        let (status, (head, _)) = tokio::join!(
            reference_status(&gateway, &mut valid),
            mock(&listener, 429, json!({"error":"rate limited"}))
        );
        assert_eq!(status, 429);
        assert!(head.starts_with("POST /files-second/v1/responses HTTP/"));
        let h = headers("binding-second");
        for (status, reply) in [(307, json!({})), (503, json!({})), (200, json!({"id":"../account"}))] {
            let (result, _) = tokio::join!(upload(&gateway, &h, MP4), mock(&listener, status, reply));
            assert!(result.is_err());
        }
        let original = gateway.providers[1].relay.clone();
        gateway.providers[1].relay.upstream_base_url.push_str("/other");
        assert_eq!(delete(&gateway, "", &ids[1]).await.unwrap_err(), CHANGED);
        gateway.providers[1].relay = original;
        let relay = &mut gateway.providers[1].relay;
        relay.api_key = "replaced".into();
        relay.api_keys[0].api_key = "replaced".into();
        GatewayStore::default().save(&gateway).unwrap();
        assert_eq!(delete(&gateway, "", &ids[1]).await.unwrap_err(), CHANGED);
        assert_eq!(reference_status(&gateway, &mut video(&ids[1])).await, 409);
        gateway.providers[1].extra.clear();
        assert_eq!(reference_status(&gateway, &mut video(&ids[1])).await, 400);
        assert!(tokio::time::timeout(Duration::from_millis(50), listener.accept()).await.is_err());
    };
    tokio::time::timeout(Duration::from_secs(10), check).await.unwrap();
}
