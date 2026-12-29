use super::*;
use crate::remote_control::{self as remote, devices, server, service, tunnel::TunnelConfig};
use futures_util::{SinkExt, StreamExt};
use opentunnel::protocol::bridge::{decode_data_frame, encode_data_frame};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{Request, Response},
};

const HOST: &str = "codex.demo.relay.test";
type Bridge = WebSocketStream<TcpStream>;

#[test]
fn restricts_the_api_route_and_identity_to_one_service() {
    let managed = Endpoint::parse(None, Some("evil.test")).unwrap();
    assert_eq!(
        managed.public_url("abc", "abc.opentunnel.xyz").unwrap(),
        "https://codex.abc.opentunnel.xyz"
    );
    for host in [
        "other.opentunnel.xyz",
        "abc.opentunnel.xyz.evil.test",
        "abc.evil.test",
        "abc.opentunnel.xyz:9090",
        "abc.opentunnel.xyz/path",
    ] {
        assert_eq!(managed.public_url("abc", host), Err(BAD_HOST));
    }
    for raw in [
        "http://relay.test",
        "https://name:pass@relay.test",
        "https://relay.test/api",
        "https://relay.test?debug",
        "https://relay.test#secrets",
    ] {
        assert_eq!(Endpoint::parse(Some(raw), None).err(), Some(BAD_API));
    }
    for domain in ["*.test", "bad..test", "localhost", "127.0.0.1", "bad.test/"] {
        assert_eq!(
            Endpoint::parse(Some("https://relay.test"), Some(domain)).err(),
            Some(BAD_API)
        );
    }
    let custom =
        Endpoint::parse(Some("https://api.example.org:4443/"), Some("relay.test")).unwrap();
    assert_eq!(
        custom.public_url("demo", "demo.relay.test").unwrap(),
        format!("https://{HOST}")
    );
    let dir = tempfile::tempdir().unwrap();
    assert_ne!(
        custom.storage(dir.path()).root(),
        managed.storage(dir.path()).root()
    );
    assert_eq!(routes(53452).len(), 1);
    assert_eq!(routes(53452)[ROUTE].target, "127.0.0.1:53452");
    assert_eq!(routes(53452)[ROUTE].proxy_protocol, None);
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
}

#[test]
fn a_late_bridge_notification_cannot_reopen_a_disabled_host() {
    let state = State::default();
    state.set_off();
    state.set_phase("starting", None);
    state.set_online(format!("https://{HOST}"));
    assert!(state.allowed_host().is_none());
    assert!(state.public_url().is_none());
}

#[test]
fn permanent_failures_stop_without_echoing_server_or_proxy_data() {
    let api = |status| Error::Api {
        status,
        tag: "private-tag".into(),
        message: "private-response".into(),
    };
    for (error, expected) in [
        (Error::Attach("bad_token".into()), AUTH_ERROR),
        (Error::Attach("cert_not_ready".into()), CERT_ERROR),
        (
            Error::CertificateFailed("private-reason".into()),
            CERT_ERROR,
        ),
        (
            Error::Invalid("socks5://secret@localhost".into()),
            CONFIG_ERROR,
        ),
        (api(403), AUTH_ERROR),
        (api(429), NETWORK_ERROR),
        (api(503), NETWORK_ERROR),
    ] {
        assert_eq!(public_error(&error), expected);
        assert_eq!(error.is_transient(), expected == NETWORK_ERROR);
    }
}

// 模拟官方 API 证书检查和桥接，所有流量都在临时回环端口。让 SDK 自行处理重连。
async fn relay(listener: TcpListener, certificate: String, connections: mpsc::Sender<Bridge>) {
    loop {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut head = [0; 128];
        loop {
            match stream.peek(&mut head).await.unwrap() {
                0 => return,
                1..=33 => tokio::task::yield_now().await,
                _ => break,
            }
        }
        if head.starts_with(b"GET /api/tunnel/demo/certificate ") {
            let mut reader = tokio::io::BufReader::new(&mut stream);
            let mut line = String::new();
            loop {
                line.clear();
                if tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line)
                    .await
                    .unwrap()
                    == 0
                    || line == "\r\n"
                {
                    break;
                }
            }
            let body = json!({"id": "cert", "state": {
                "type": "ready", "certificate": certificate, "chain": "", "expiry": "2099-01-01T00:00:00Z"
            }}).to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
            continue;
        }
        let mut bridge = tokio_tungstenite::accept_hdr_async(
            stream,
            |request: &Request, mut reply: Response| {
                assert_eq!(request.uri().path(), "/api/tunnel/demo/connect");
                reply
                    .headers_mut()
                    .insert("sec-websocket-protocol", "opentunnel".parse().unwrap());
                Ok(reply)
            },
        )
        .await
        .unwrap();
        let msg = bridge.next().await.unwrap().unwrap().into_text().unwrap();
        let attach: Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(attach["type"], "attach");
        assert_eq!(attach["routes"], json!(["codex"]));
        assert!(attach["token"] == "test-only");
        if connections.send(bridge).await.is_err() {
            break;
        }
    }
}

async fn attached(bridge: &mut Bridge) {
    let ready = json!({"type":"attached", "session":"test-session", "routes":[ROUTE],
        "heartbeat_ms":15000, "idle_timeout_ms":45000});
    bridge.send(Message::text(ready.to_string())).await.unwrap();
}

async fn wait_for_host(state: &State, expected: Option<&str>) {
    while state.allowed_host().as_deref() != expected {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// 模拟公网用户经中继建立 TLS。中继只搬运二进制数据帧，不解密 HTTP。
async fn through_bridge(
    bridge: &mut Bridge,
    tls: &tokio_rustls::TlsConnector,
    conn: u32,
    request: &str,
) -> String {
    let open = json!({"type":"open", "sni":HOST, "peer":"127.0.0.1:52341", "conn":conn, "alpn":"http/1.1"});
    bridge.send(Message::text(open.to_string())).await.unwrap();
    let (browser, mut wire) = tokio::io::duplex(64 * 1024);
    let exchange = async {
        let mut stream = tls
            .connect(HOST.try_into().unwrap(), browser)
            .await
            .unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut result = String::new();
        // SDK 可能在 TLS close_notify 前收到上游关闭。仍须有完整的 HTTP 响应。
        let _ = stream.read_to_string(&mut result).await;
        let (headers, body) = result.split_once("\r\n\r\n").unwrap();
        let size = headers
            .lines()
            .find_map(|s| s.strip_prefix("Content-Length: "))
            .unwrap();
        assert_eq!(size.parse::<usize>().unwrap(), body.len());
        result
    };
    tokio::pin!(exchange);
    let mut buffer = [0; 16 * 1024];
    loop {
        tokio::select! {
            response = &mut exchange => return response,
            event = bridge.next() => match event.unwrap().unwrap() {
                Message::Binary(data) => {
                    let (id, bytes) = decode_data_frame(&data).unwrap();
                    if id == conn {
                        wire.write_all(bytes).await.unwrap();
                    }
                }
                Message::Text(data) => {
                    let value: Value = serde_json::from_str(&data).unwrap();
                    if value["conn"] == conn && value["type"] == "end" {
                        wire.shutdown().await.unwrap();
                    }
                    assert!(value["conn"] != conn || value["type"] != "reset");
                }
                _ => {}
            },
            len = wire.read(&mut buffer) => {
                let len = len.unwrap();
                assert!(len > 0);
                bridge.send(Message::binary(encode_data_frame(conn, &buffer[..len]))).await.unwrap();
            }
        }
    }
}

async fn run_fixture() {
    let tmp = tempfile::tempdir().unwrap();
    remote::set_state_path_for_tests(Some(tmp.path().join("remote-control.json")));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint {
        api: Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap(),
        domain: "relay.test".into(),
    };
    let state = State::default();
    {
        let mut guard = state.0.lock().unwrap();
        guard.mode = "opentunnel";
        guard.phase = "starting";
    }
    let config = TunnelConfig {
        enabled: true,
        mode: "opentunnel".into(),
        ..Default::default()
    };
    let scope = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = scope.local_addr().unwrap().port();
    let context = server::ServerContext {
        service: service::RemoteService::new(service::ServiceConfig {
            codex_home: tmp.path().to_owned(),
            app_dir: None,
            debug_port: None,
        }),
        scope: server::Scope::Tunnel,
        tunnel: Some(state.clone()),
        port,
        // 主令牌即使误传给这个端口也不能被接受。
        token: "master".into(),
    };
    let server = tokio::spawn(server::serve(scope, Arc::new(context)));
    let key = rcgen::KeyPair::generate().unwrap();
    let certificate = rcgen::CertificateParams::new(vec![HOST.to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let identity = opentunnel::Identity {
        id: "demo".into(),
        hostname: "demo.relay.test".into(),
        token: "test-only".into(),
        private_key: key.serialize_pem(),
        certificate: certificate.pem(),
        chain: String::new(),
        certificate_expiry: "2099-01-01T00:00:00Z".into(),
    };
    let storage = endpoint.storage(tmp.path());
    storage.save(PROFILE, &identity).unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let relay = tokio::spawn(relay(listener, certificate.pem(), tx));
    let worker = connect(&state, endpoint, tmp.path(), port);
    tokio::pin!(worker);
    let exercise = async {
        let mut bridge = rx.recv().await.unwrap();
        assert!(state.allowed_host().is_none());
        attached(&mut bridge).await;
        wait_for_host(&state, Some(HOST)).await;
        let snapshot = state.snapshot(&config, Some(port));
        assert_eq!(snapshot["publicUrl"], format!("https://{HOST}"));
        assert!(!snapshot.to_string().contains("test-only"));
        assert!(!snapshot.to_string().contains("test-session"));
        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate.der().clone()).unwrap();
        let provider = rustls::crypto::CryptoProvider::get_default()
            .unwrap()
            .clone();
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls));
        let code = devices::start_pairing(devices::Role::View).code;
        let (device, token) = devices::redeem(&code, "mobile").unwrap();
        for (index, (host, origin, auth, method, status)) in [
            (
                "different.demo.relay.test",
                HOST,
                token.as_str(),
                "GET",
                421,
            ),
            (HOST, "untrusted.test", token.as_str(), "GET", 403),
            (HOST, HOST, "master", "GET", 401),
            (HOST, HOST, token.as_str(), "GET", 200),
            (HOST, HOST, token.as_str(), "POST", 403),
            (HOST, HOST, token.as_str(), "GET", 401),
        ]
        .into_iter()
        .enumerate()
        {
            if index == 5 {
                devices::revoke(&device.id).unwrap();
            }
            let path = if method == "GET" { "me" } else { "threads" };
            let request = format!(
                "{method} /api/{path} HTTP/1.1\r\nHost: {host}\r\nOrigin: https://{origin}\r\nAuthorization: Bearer {auth}\r\nCF-Connecting-IP: 203.0.113.4\r\nConnection: close\r\n\r\n"
            );
            let response =
                through_bridge(&mut bridge, &connector, index as u32 + 1, &request).await;
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status} ")),
                "request {index} expected {status}"
            );
            if status == 200 {
                assert!(response.contains(r#""connection":"opentunnel""#));
                assert_eq!(
                    devices::list()[0].last_address.as_deref(),
                    Some("OpenTunnel")
                );
            }
        }
        drop(bridge);
        let mut reconnect = rx.recv().await.unwrap();
        wait_for_host(&state, None).await;
        attached(&mut reconnect).await;
        wait_for_host(&state, Some(HOST)).await;
        drop(reconnect);
        let mut rejected = rx.recv().await.unwrap();
        rejected
            .send(Message::text(
                r#"{"type":"attach_error","code":"bad_token"}"#,
            ))
            .await
            .unwrap();
    };
    let ((), ()) = tokio::join!(&mut worker, exercise);
    assert_eq!(state.allowed_host(), None);
    assert_eq!(state.snapshot(&config, Some(port))["error"], AUTH_ERROR);
    assert!(storage.load(PROFILE).unwrap().unwrap() == identity);
    relay.abort();
    server.abort();
}

#[tokio::test]
async fn official_client_forwards_tls_to_device_scope_and_recovers_the_same_host() {
    // SDK 从环境读取代理，独占子进程确保测试请求绝不会交给外部代理，也不影响其他用例。
    const FIXTURE: &str = "CODEX_PLUS_TEST_OPENTUNNEL";
    if std::env::var_os(FIXTURE).is_none() {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env(FIXTURE, "1")
            .env("NO_PROXY", "*")
            .env("no_proxy", "*")
            .env_remove("OPENTUNNEL_CA_CERT")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        return;
    }
    tokio::time::timeout(Duration::from_secs(15), run_fixture())
        .await
        .unwrap();
}
