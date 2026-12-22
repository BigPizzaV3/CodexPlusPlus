use super::*;
use crate::gateway::store::{GatewayProvider, GatewaySettings, KeyRotationMode};
use crate::settings::{RelayMode, RelayProfile};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

const SDP: &str = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=rtpmap:102 H264/90000\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n";
const KEY: &str = "test-sd-relay-key";
const LOCAL: &str = "Authorization: Bearer test-local";

fn offer() -> Value {
    json!({
        "session": {
            "type": "skydive", "computer": {"platform": "macos", "reasoning_effort": "medium"},
            "context": "test-context"
        },
        "transport": {"type": "webrtc", "dcid": 0, "sdp": SDP}
    })
}

fn provider_for(base: &str) -> GatewayProvider {
    let mut profile = RelayProfile {
        id: Uuid::new_v4().to_string(), name: "my relay".to_owned(),
        base_url: base.to_owned(), upstream_base_url: base.to_owned(), api_key: KEY.to_owned(),
        relay_mode: RelayMode::PureApi, ..RelayProfile::default()
    };
    crate::relay_config::normalize_relay_profile_for_storage(&mut profile).unwrap();
    let mut provider = GatewayProvider::new(profile, "fixture");
    provider.proxy = "direct".to_owned();
    provider
}

fn fixture(base: &str, protocol: Protocol) -> (TempDir, Arc<Binding>) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("gateway.json");
    GatewayStore::at(&path).save(&GatewaySettings {
        providers: vec![provider_for(base)], ..Default::default()
    }).unwrap();
    let view = provider::list(&path).unwrap().pop().expect("provider should be selectable").view;
    let binding = Binding::new(view, protocol, 45678, path);
    (temp, Arc::new(binding))
}

async fn send(binding: &Arc<Binding>, path: &str, body: &Value) -> Result<(u16, Value)> {
    let headers = format!("POST {path} HTTP/1.1\r\nAuthorization: Bearer {}\r\nCookie: do-not-send\r\nChatGPT-Account-Id: no-identity\r\n\r\n", binding.token);
    timeout(Duration::from_secs(8), dispatch(Some(binding), true, "POST", path, &headers, body.to_string().as_bytes()))
        .await.expect("request stalled")
}

async fn receive(listener: &TcpListener) -> (TcpStream, String, String) {
    let (socket, _) = timeout(Duration::from_secs(8), listener.accept()).await.unwrap().unwrap();
    let mut reader = BufReader::new(socket);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert!(reader.read_line(&mut head).await.unwrap() != 0);
    }
    let head = head.to_lowercase();
    let len = head.lines().find_map(|l| l.strip_prefix("content-length: ")).unwrap_or("0").parse::<usize>().unwrap();
    let mut body = vec![0; len];
    reader.read_exact(&mut body).await.unwrap();
    assert!(head.contains(&format!("authorization: bearer {KEY}\r\n")));
    assert!(!head.contains("do-not-send") && !head.contains("no-identity") && !head.contains("cpx-sd-"));
    (reader.into_inner(), head, String::from_utf8(body).unwrap())
}

async fn respond(mut socket: TcpStream, status: &str, headers: &str, body: &str) {
    let response = format!("HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    socket.write_all(response.as_bytes()).await.unwrap();
}

#[test]
fn endpoints_preserve_mounts_and_reject_unsafe_urls() {
    for suffix in ["", "/", "/v1/", "/v1/responses", "/v1/chat/completions", "/v1/skydive", "/realtime/sd", "/v1/realtime/calls"] {
        let base = protocol::parse_base(&format!("https://relay.test/prefix{suffix}")).unwrap();
        for kind in [Protocol::CliProxyApi, Protocol::RealtimeSd, Protocol::CodexPool, Protocol::OpenDive, Protocol::RawRoute] {
            let url = protocol::endpoint(&kind.root(base.clone()), kind.path());
            assert_eq!(url.as_str(), format!("https://relay.test/prefix{}", kind.path()));
        }
    }
    for url in ["http://relay.test", "https://name:pwd@relay.test", "https://relay.test/?key=123", "https://relay.test/#frag", "file:///test", "http://127.0.0.1:57321/gw/codex/v1"] {
        assert!(protocol::parse_base(url).is_none());
    }
    assert!(protocol::parse_base(&format!("http://127.0.0.1:{}/v1", crate::protocol_proxy::protocol_proxy_port())).is_none());
    for location in ["https://evil.test/v1/realtime/calls/id", "/v1/realtime/calls/../../id", "/v1/realtime/calls/id?redirect=1", "/v1/realtime/calls/id%2Fabc", "/v1/realtime/calls/"] {
        assert!(protocol::call_id(location).is_err());
    }
}

#[test]
fn codex_pool_recognizes_chatgpt_bases_only_when_selected() {
    let address = |kind: Protocol, path: &str| {
        let base = protocol::parse_base(&format!("https://pool.test/team{path}")).unwrap();
        protocol::endpoint(&kind.root(base), kind.path()).to_string()
    };
    for path in [
        "/backend-api",
        "/backend-api/codex/",
        "/backend-api/codex/v1",
        "/backend-api/codex/responses",
    ] {
        assert_eq!(address(Protocol::CodexPool, path), "https://pool.test/team/realtime/sd");
    }
    for (kind, path) in [
        (Protocol::CodexPool, "/backend-api/v1"),
        (Protocol::OpenDive, "/backend-api"),
        (Protocol::RealtimeSd, "/backend-api"),
    ] {
        assert_eq!(address(kind, path), "https://pool.test/team/backend-api/realtime/sd");
    }
    assert_eq!(address(Protocol::CodexPool, "/my-backend-api"), "https://pool.test/team/my-backend-api/realtime/sd");
    for (kind, name, path) in [
        (Protocol::CliProxyApi, "cliProxyApi", "/v1/skydive"),
        (Protocol::RealtimeSd, "realtimeSd", "/realtime/sd"),
        (Protocol::RawRoute, "rawRoute", "/v1/skydive"),
        (Protocol::CodexPool, "codexPool", "/realtime/sd"),
        (Protocol::OpenDive, "openDive", "/realtime/sd"),
        (Protocol::SkyBridge, "skyBridge", "/v1/connect"),
    ] {
        assert_eq!(serde_json::to_value(kind).unwrap(), name);
        assert_eq!(serde_json::from_value::<Protocol>(json!(name)).unwrap(), kind);
        assert_eq!(kind.local_path(), path);
    }
}

#[test]
fn opt_in_auth_has_no_browser_query_or_identity_fallback() {
    let headers = |lines: &str| format!("POST /realtime/sd?key=test-local HTTP/1.1\r\n{lines}\r\n\r\n");
    assert_eq!(authorize(true, "POST", &headers(LOCAL), "test-local"), Ok(()));
    for lines in ["", "X-API-Key: test-local", "Authorization: Basic test-local", "Authorization: Bearer test-relay", "Authorization: Bearer test-local\r\nAuthorization: Bearer other"] {
        assert_eq!(authorize(true, "POST", &headers(lines), "test-local"), Err(DENIED));
    }
    assert_eq!(authorize(true, "POST", &headers(&format!("{LOCAL}\r\nOrigin: null")), "test-local").unwrap_err().0, 403);
    assert_eq!(authorize(false, "POST", &headers(LOCAL), "test-local").unwrap_err().0, 403);
    assert_eq!(authorize(true, "GET", &headers(LOCAL), "test-local").unwrap_err().0, 405);
    for path in ["/v1/responses", "/v1/realtime/calls", "/v1/realtime", "/gw/codex/v1/responses", "/v1/skydive-extra"] {
        assert!(!is_path(path));
    }
}

#[tokio::test]
async fn closed_by_default_and_rejects_invalid_offers_before_spending() {
    let headers = "POST /v1/skydive HTTP/1.1\r\n";
    assert_eq!(dispatch(None, true, "POST", "/v1/skydive", headers, b"").await, Err(OFF));
    let (_temp, binding) = fixture("https://relay.test/private-path/v1", Protocol::CliProxyApi);
    let status = serde_json::to_string(&binding.info).unwrap();
    for hidden in [KEY, binding.token.as_str(), "private-path"] {
        assert!(!status.contains(hidden));
    }
    assert_eq!(dispatch(Some(&binding), true, "POST", "/v1/skydive", headers, b"").await, Err(DENIED));
    assert_eq!(Offer::parse(&vec![b' '; 10 * protocol::MAX_BODY + 1], Protocol::CliProxyApi).err().unwrap().0, 413);
    for (pointer, wrong) in [("/session/type", json!("other")), ("/transport/type", json!("http")), ("/transport/dcid", json!(1)), ("/transport/sdp", json!("bad"))] {
        let mut invalid = offer();
        *invalid.pointer_mut(pointer).unwrap() = wrong;
        assert_eq!(send(&binding, "/v1/skydive", &invalid).await.unwrap_err().0, 400);
    }
    binding.stop.send_replace(true);
    assert_eq!(send(&binding, "/v1/skydive", &offer()).await, Err(OFF));
}

#[test]
fn only_enabled_api_transports_and_current_provider_address_are_eligible() {
    let mut p = provider_for("https://relay.test/v1");
    let eligible = |p| provider::Provider::new(p, KeyRotationMode::Sticky).is_some();
    assert!(eligible(p.clone()));
    p.relay.relay_mode = RelayMode::MixedApi;
    assert!(eligible(p.clone()));
    p.relay.relay_mode = RelayMode::Official;
    assert!(!eligible(p.clone()));
    p.relay.relay_mode = RelayMode::Aggregate;
    assert!(!eligible(p.clone()));
    p.relay.relay_mode = RelayMode::PureApi;
    p.enabled = false;
    assert!(!eligible(p.clone()));
    p.enabled = true;
    p.relay.no_auth = true;
    assert!(!eligible(p.clone()));
    p.relay.no_auth = false;
    p.relay.api_key = "cpx-gw-codex-local".into();
    assert!(!eligible(p));
    let (_temp, binding) = fixture("https://relay.test/v1", Protocol::CliProxyApi);
    let path = &binding.gateway_path;
    let original = &binding.info.provider.id;
    let store = GatewayStore::at(path);
    let mut next = provider_for("https://another.test/v1");
    next.relay.id = store.load().unwrap().providers[0].relay.id.clone();
    store.save(&GatewaySettings { providers: vec![next], ..Default::default() }).unwrap();
    assert_eq!(provider::find(path, original).err(), Some(provider::UNAVAILABLE));
}

#[test]
fn provider_keys_obey_model_restrictions_and_concurrency() {
    use crate::gateway::{key_pool, store::CredentialSettings};
    let mut p = provider_for("https://relay.test/v1");
    let open = |p| provider::Provider::new(p, KeyRotationMode::Sticky).unwrap().open(Protocol::CliProxyApi);
    p.credentials.settings.insert(
        key_pool::PRIMARY_KEY_ID.to_owned(),
        CredentialSettings {
            models: vec!["regular-model".to_owned()],
            ..Default::default()
        },
    );
    assert_eq!(open(p.clone()).err(), Some(Error(429, "key_unavailable")));
    p.credentials.settings.clear();
    p.key_concurrency = Some(1);
    let first = open(p.clone()).unwrap();
    assert_eq!(open(p.clone()).err(), Some(Error(429, "key_unavailable")));
    drop(first);
    assert!(open(p).is_ok());
}

#[tokio::test]
async fn disabled_connector_interrupts_pending_request_and_bad_content_type_stays_local() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_temp, binding) = fixture(
        &format!("http://{}", listener.local_addr().unwrap()),
        Protocol::CliProxyApi,
    );
    let headers = format!(
        "POST /v1/skydive HTTP/1.1\r\nAuthorization: Bearer {}\r\nContent-Type: text/plain\r\n\r\n",
        binding.token,
    );
    let wrong_type = dispatch(
        Some(&binding), true, "POST", "/v1/skydive", &headers, offer().to_string().as_bytes(),
    ).await;
    assert_eq!(wrong_type, Err(Error(415, "json_required")));
    let mock = async {
        let (mut socket, _, _) = receive(&listener).await;
        binding.stop.send_replace(true);
        let mut buf = [0u8; 1];
        let read = timeout(Duration::from_secs(3), socket.read(&mut buf)).await.unwrap();
        assert!(matches!(read, Ok(0) | Err(_)));
    };
    let task = offer();
    let (result, ()) = tokio::join!(send(&binding, "/v1/skydive", &task), mock);
    assert_eq!(result, Err(OFF));
    assert_eq!(binding.snapshot().activity.pending, 0);
}

#[tokio::test]
async fn json_routes_send_one_authenticated_offer_and_return_only_negotiation() {
    for (protocol, local_path, upstream_path) in [
        (Protocol::CliProxyApi, "/realtime/sd", "/v1/skydive"),
        (Protocol::RealtimeSd, "/v1/skydive", "/realtime/sd"),
        (Protocol::CodexPool, "/realtime/sd", "/realtime/sd"),
        (Protocol::OpenDive, "/v1/skydive", "/realtime/sd"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (_temp, binding) = fixture(&format!("http://{}/relay/v1", listener.local_addr().unwrap()), protocol);
        let mock = tokio::spawn(async move {
            let (socket, head, body) = receive(&listener).await;
            assert!(head.starts_with(&format!("post /relay{upstream_path} http/1.1")));
            assert!(head.contains("content-type: application/json"));
            assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), offer());
            let answer = json!({"session":{"id":"sd-1","debug":KEY},"transport":{"type":"webrtc","sdp":SDP},"unknown":KEY});
            let status = if protocol == Protocol::OpenDive { "200 OK" } else { "201 Created" };
            respond(socket, status, "Content-Type: application/json\r\n", &answer.to_string()).await;
        });
        let response = send(&binding, local_path, &offer()).await;
        mock.await.unwrap();
        assert_eq!(response.unwrap(), (201, json!({"session":{"id":"sd-1"}, "transport":{"type":"webrtc","dcid":0,"sdp":SDP}})));
    }
}

#[tokio::test]
async fn native_sd_probes_use_the_configured_credential_and_expected_mount() {
    for (protocol, suffix) in [
        (Protocol::CodexPool, "/backend-api"),
        (Protocol::OpenDive, "/realtime/sd"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/team{suffix}", listener.local_addr().unwrap());
        let (_temp, binding) = fixture(&base, protocol);
        assert_eq!(binding.info.signaling_url, "http://127.0.0.1:45678/realtime/sd");
        let mock = tokio::spawn(async move {
            let (socket, head, body) = receive(&listener).await;
            assert!(head.starts_with("post /team/realtime/sd http/1.1"));
            assert!(head.contains("accept: application/json"));
            assert!(!head.contains("chatgpt-account-id:") && !head.contains("cookie:"));
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["transport"], offer()["transport"]);
            assert_eq!(body["session"]["computer"]["platform"], "macos");
            assert_eq!(body["session"]["context"], "");
            assert_eq!(body["session"]["computer"]["timing"].is_object(), protocol == Protocol::OpenDive);
            let answer = json!({"session":{"id":"sd-test"},"transport":{"type":"webrtc","sdp":SDP}});
            respond(socket, "200 OK", "Content-Type: application/json\r\n", &answer.to_string()).await;
        });
        let reply = binding.probe(SDP.to_owned()).await.unwrap();
        mock.await.unwrap();
        assert_eq!(reply["session"]["id"], "sd-test");
        assert!(binding.calls.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn open_dive_checks_video_platform_and_utf8_context_before_forwarding() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_temp, binding) = fixture(&format!("http://{}", listener.local_addr().unwrap()), Protocol::OpenDive);
    for (path, invalid, expected) in [
        ("/session/computer/platform", json!("windows"), Error(422, "unsupported_session")),
        ("/session/computer/timing", json!("unsupported"), Error(400, "invalid_offer")),
        ("/session/context", json!("é".repeat(16_385)), Error(413, "context_too_large")),
        ("/transport/sdp", json!(SDP.replace("m=video ", "m=audio ")), Error(400, "invalid_offer")),
    ] {
        let mut body = offer();
        if path == "/session/computer/timing" {
            body["session"]["computer"]["timing"] = invalid;
        } else {
            *body.pointer_mut(path).unwrap() = invalid;
        }
        assert_eq!(send(&binding, "/realtime/sd", &body).await, Err(expected));
        let parsed = Offer::parse(body.to_string().as_bytes(), Protocol::OpenDive).unwrap();
        assert!(parsed.encode(Protocol::RealtimeSd).is_ok());
    }
    assert!(timeout(Duration::from_millis(100), listener.accept()).await.is_err());
    let mut valid = offer();
    valid["session"]["context"] = json!("é".repeat(16_384));
    valid["session"]["computer"]["timing"] = json!({"client_action_freshness": false});
    let parsed = Offer::parse(valid.to_string().as_bytes(), Protocol::OpenDive).unwrap();
    let (_, body) = parsed.encode(Protocol::OpenDive).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), valid);
}

#[test]
fn switch_only_revokes_the_expected_generation_after_a_verified_launch() {
    let slot = RelaySlot(Mutex::new(None));
    let (_temp, first) = fixture("https://relay.test/v1", Protocol::SkyBridge);
    let (_next_temp, next) = fixture("https://relay.test/v1", Protocol::CodexPool);
    let initial = slot.activate(first.clone()).unwrap();
    assert_eq!(slot.activate(next.clone()).err(), Some("connector_active"));
    let status = |running, setup_complete| official::Status {
        host: "ChatGPT.app".into(), version: None, running, setup_complete,
    };
    assert_eq!(slot.switch_to_official("stale", || panic!("must not launch")).unwrap_err(), OFF.1);
    let generation = &initial.generation;
    for response in [Err("official_unverified"), Ok(status(true, false)), Ok(status(false, true))] {
        let expected = response.as_ref().err().copied().unwrap_or("official_not_ready");
        assert_eq!(slot.switch_to_official(generation, || response).unwrap_err(), expected);
        assert!(Arc::ptr_eq(&slot.current().unwrap(), &first));
        assert!(!*first.stop.borrow());
    }

    let late = slot.switch_to_official(generation, || {
        slot.revoke(Some(generation)).unwrap();
        slot.activate(next.clone()).unwrap();
        Ok(status(true, true))
    });
    assert_eq!(late.unwrap_err(), OFF.1);
    assert!(*first.stop.borrow() && !*next.stop.borrow());
    assert!(Arc::ptr_eq(&slot.current().unwrap(), &next));
    let returned = slot.switch_to_official(&next.info.generation, || Ok(status(true, true))).unwrap();
    assert!(returned.running && returned.setup_complete);
    assert!(slot.current().is_none() && *next.stop.borrow());
}

#[test]
fn skybridge_optional_session_type_and_larger_snapshots_are_opt_in() {
    let mut payload = offer();
    payload["session"].as_object_mut().unwrap().remove("type");
    let bytes = payload.to_string();
    for kind in [
        Protocol::SkyBridge,
        Protocol::OpenDive,
        Protocol::CodexPool,
        Protocol::RealtimeSd,
        Protocol::CliProxyApi,
    ] {
        assert!(Offer::parse(bytes.as_bytes(), kind).is_ok());
    }
    assert!(Offer::parse(bytes.as_bytes(), Protocol::RawRoute).is_err());
    for invalid in [json!(null), json!([]), json!({"type":"other"}), json!({"type":null})] {
        payload["session"] = invalid;
        assert!(Offer::parse(payload.to_string().as_bytes(), Protocol::SkyBridge).is_err());
    }
    let mut payload = offer();
    payload["session"]["state_snapshot"] = json!({"data":"x".repeat(protocol::MAX_BODY)});
    let bytes = payload.to_string();
    assert!(Offer::parse(bytes.as_bytes(), Protocol::SkyBridge).is_ok());
    assert!(Offer::parse(bytes.as_bytes(), Protocol::RealtimeSd).is_ok());
    assert_eq!(Offer::parse(bytes.as_bytes(), Protocol::RawRoute).err().unwrap().0, 413);
    payload["session"]["state_snapshot"] = json!("x".repeat(8 * protocol::MAX_BODY));
    assert_eq!(Offer::parse(payload.to_string().as_bytes(), Protocol::SkyBridge).err().unwrap().0, 413);
    assert_eq!(Offer::parse(&vec![0; 10 * protocol::MAX_BODY + 1], Protocol::SkyBridge).err().unwrap().0, 413);
}

#[tokio::test]
async fn skybridge_health_is_loopback_only_and_never_confers_session_access() {
    let (_temp, binding) = fixture("https://relay.test/v1", Protocol::SkyBridge);
    let (_other, standard) = fixture("https://relay.test/v1", Protocol::RealtimeSd);
    let get = "GET /healthz HTTP/1.1\r\n\r\n";
    let health = dispatch(Some(&binding), true, "GET", "/healthz", get, b"").await.unwrap();
    assert_eq!(health, (200, json!({"ok":true,"protocol":"skydive-v1"})));
    assert_eq!(dispatch(Some(&standard), true, "GET", "/healthz", get, b"").await, Err(OFF));
    assert_eq!(dispatch(Some(&binding), false, "GET", "/healthz", get, b"").await.unwrap_err().0, 403);
    let browser = "GET /healthz HTTP/1.1\r\nOrigin: https://example.test\r\n\r\n";
    assert_eq!(dispatch(Some(&binding), true, "GET", "/healthz", browser, b"").await.unwrap_err().0, 403);
    assert_eq!(dispatch(Some(&binding), true, "POST", "/v1/connect", "", b"").await, Err(DENIED));
    assert_eq!(send(&standard, "/v1/connect", &offer()).await, Err(OFF));
    for suffix in ["dcid=1", "dcid=0&dcid=0", "dcid=-1", "key=secret", "dcid=0&url=test"] {
        assert_eq!(send(&binding, &format!("/v1/connect?{suffix}"), &offer()).await,
            Err(Error(400, "invalid_offer")));
    }
    let activity = binding.snapshot().activity;
    assert_eq!((activity.pending, activity.answered, activity.failed), (0, 0, 0));
}

#[tokio::test]
async fn skybridge_forwards_one_offer_preserves_resume_fields_and_tracks_only_local_clients() {
    for (base_path, client_path, upstream) in [
        ("/team/v1", "/v1/connect?dcid=0", "/team/realtime/sd?dcid=0"),
        ("/team/v1/connect/", "/realtime/sd", "/team/v1/connect?dcid=0"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (_temp, binding) = fixture(&format!("http://{}{base_path}", listener.local_addr().unwrap()), Protocol::SkyBridge);
        assert!(binding.info.signaling_url.ends_with("/v1/connect"));
        let mut payload = offer();
        payload["session"].as_object_mut().unwrap().remove("type");
        payload["session"]["history"] = json!({"id":"hist","resume":true});
        payload["session"]["input"] = json!(["test-task"]);
        payload["transport"]["instant_connect"] = json!(true);
        let request = payload.clone();
        let active = binding.clone();
        let mock = tokio::spawn(async move {
            for probe in [true, false] {
                let (socket, head, body) = receive(&listener).await;
                assert!(head.starts_with(&format!("post {upstream} http/1.1")));
                assert_eq!(active.snapshot().activity.pending, if probe { 0 } else { 1 });
                let body: Value = serde_json::from_str(&body).unwrap();
                if probe {
                    assert_eq!(body["session"]["context"], "");
                    assert!(body["session"].get("input").is_none());
                } else {
                    assert_eq!(body, request);
                }
                let answer = json!({
                    "session":{"id":"secret-id","state_revision":7,"window_index":2,"debug":KEY,
                        "history":{"id":"hist","number":3,"resume":true,"debug":KEY}},
                    "transport":{"type":"webrtc","sdp":SDP,"trace":KEY}, "private":KEY
                });
                respond(socket, "201 Created", "Content-Type: application/json\r\n", &answer.to_string()).await;
            }
        });
        binding.probe(SDP.to_owned()).await.unwrap();
        assert_eq!(binding.snapshot().activity.answered, 0);
        assert_eq!(send(&binding, client_path, &Value::Null).await, Err(Error(400, "invalid_offer")));
        assert_eq!(binding.snapshot().activity.last_error, Some("invalid_offer"));
        let (status, reply) = send(&binding, client_path, &payload).await.unwrap();
        mock.await.unwrap();
        assert_eq!(status, 201);
        assert_eq!(reply["session"], json!({"id":"secret-id","state_revision":7,"window_index":2,
            "history":{"id":"hist","number":3,"resume":true}}));
        assert!(!reply.to_string().contains(KEY));
        let stats = binding.snapshot();
        assert_eq!((stats.activity.pending, stats.activity.answered, stats.activity.failed), (0, 1, 1));
        assert_eq!(stats.activity.last_error, None);
        let serialized = serde_json::to_string(&stats).unwrap();
        for secret in ["secret-id", "test-context", "test-task", KEY, &binding.token, "m=video"] {
            assert!(!serialized.contains(secret));
        }
    }
}

#[test]
fn skybridge_rejects_invalid_resume_metadata() {
    for session in [
        json!({"id":"s","history":{"id":""}}), json!({"id":"s","history":{"id":"h","resume":"yes"}}),
        json!({"id":"s","state_revision":-1}), json!({"id":"s","window_index":"2"}),
    ] {
        let bytes = json!({"session":session,"transport":{"type":"webrtc","sdp":SDP}}).to_string();
        assert_eq!(protocol::answer(bytes.as_bytes(), Protocol::SkyBridge, None), Err(protocol::BAD_ANSWER));
    }
}

#[tokio::test]
async fn rawroute_uses_multipart_control_socket_and_releases_the_same_call() {
    use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_temp, binding) = fixture(&format!("http://{}/relay/v1", listener.local_addr().unwrap()), Protocol::RawRoute);
    let mock = tokio::spawn(async move {
        let (socket, head, body) = receive(&listener).await;
        assert!(head.starts_with("post /relay/v1/realtime/calls http/1.1"));
        let boundary = head.lines().find_map(|s| s.strip_prefix("content-type: multipart/form-data; boundary=")).unwrap();
        let fields = body.split(&format!("--{boundary}")).collect::<Vec<_>>();
        assert_eq!(fields.len(), 4);
        assert_eq!(fields[1], format!("\r\nContent-Disposition: form-data; name=\"sdp\"\r\n\r\n{SDP}\r\n"));
        let session: Value = serde_json::from_str(fields[2].split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(session, json!({"type":"realtime","model":"skydive","instructions":"test-context","platform":"macos","reasoning_effort":"medium","prompt":"test task","drawing":true}));
        respond(socket, "201 Created", "Content-Type: application/sdp\r\nLocation: /v1/realtime/calls/mock-id\r\n", SDP).await;

        let (mut control, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(&mut control);
        let mut request = String::new();
        while !request.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut request).await.unwrap(), 0);
        }
        assert!(request.starts_with("GET /relay/v1/realtime?call_id=mock-id HTTP/1.1"));
        assert!(request.to_lowercase().contains(&format!("authorization: bearer {KEY}")));
        let key = request.lines().find_map(|s| s.split_once(':').filter(|(k,_)| k.eq_ignore_ascii_case("sec-websocket-key"))).unwrap().1.trim();
        let accept = derive_accept_key(key.as_bytes());
        control.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes()).await.unwrap();
        let mut frame = [0_u8; 2];
        control.read_exact(&mut frame).await.unwrap();
        assert_eq!(frame[0] & 0xf, 8, "control socket should close first");
        let (socket, head, _) = receive(&listener).await;
        assert!(head.starts_with("post /relay/v1/realtime/calls/mock-id/hangup http/1.1"));
        respond(socket, "202 Accepted", "", "").await;
    });
    let mut task = offer();
    task["session"]["input"] = json!([{"type":"message","role":"user","content":[{"type":"input_text","text":"test task"}]}]);
    task["session"]["computer"]["drawing"] = json!({"supported":["ink"]});
    let (code, answer) = send(&binding, "/v1/skydive", &task).await.unwrap();
    assert_eq!(code, 201);
    assert_eq!(answer["transport"]["sdp"], SDP);
    assert_eq!(answer["session"]["id"], "mock-id");
    let path = "/v1/realtime/calls/mock-id/hangup";
    assert_eq!(dispatch(Some(&binding), true, "POST", path, "", b"").await, Err(DENIED));
    assert_eq!(send(&binding, path, &Value::Null).await.unwrap().0, 202);
    timeout(Duration::from_secs(8), mock).await.unwrap().unwrap();
    assert!(binding.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rawroute_bad_answer_releases_lease_and_unsupported_input_is_not_dropped() {
    let mut task = offer();
    task["session"]["input"] = json!([{"type":"message","role":"user","content":[{"type":"input_image"}]}]);
    let incoming = Offer::parse(task.to_string().as_bytes(), Protocol::RawRoute).unwrap();
    assert_eq!(incoming.encode(Protocol::RawRoute).unwrap_err().0, 422);
    assert!(incoming.encode(Protocol::CliProxyApi).is_ok());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_temp, binding) = fixture(&format!("http://{}", listener.local_addr().unwrap()), Protocol::RawRoute);
    let mock = tokio::spawn(async move {
        let (socket, _, _) = receive(&listener).await;
        respond(socket, "201 Created", "Location: /v1/realtime/calls/bad\r\n", "not-sdp").await;
        let (socket, head, _) = receive(&listener).await;
        assert!(head.starts_with("post /v1/realtime/calls/bad/hangup http/1.1"));
        respond(socket, "202 Accepted", "", "").await;
    });
    assert_eq!(send(&binding, "/realtime/sd", &offer()).await, Err(protocol::BAD_ANSWER));
    mock.await.unwrap();
}

#[tokio::test]
async fn upstream_errors_and_redirects_are_sanitized_and_never_retried() {
    for (status, expected) in [("403 Forbidden", "relay_forbidden"), ("307 Temporary Redirect", "redirect_blocked"), ("200 OK", "invalid_answer")] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (_temp, binding) = fixture(&url, Protocol::CliProxyApi);
        let mock = tokio::spawn(async move {
            let (socket, _, _) = receive(&listener).await;
            respond(socket, status, &format!("Location: {url}/bad\r\n"), "secret-debug-test-context").await;
            assert!(timeout(Duration::from_millis(150), listener.accept()).await.is_err());
        });
        assert_eq!(send(&binding, "/v1/skydive", &offer()).await.unwrap_err().1, expected);
        mock.await.unwrap();
    }
}

fn build_test_tls_connector(ca_pem: &str) -> tokio_rustls::TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    for cert in cert::parse_cert_chain_pem(ca_pem).unwrap() {
        roots.add(cert).unwrap();
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(cfg))
}

async fn read_raw_http_response<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> (String, Vec<u8>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut tmp).await.unwrap();
        assert_ne!(n, 0, "响应提前结束");
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8(buf[..head_end].to_vec()).unwrap();
    let len = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = stream.read(&mut tmp).await.unwrap();
        assert_ne!(n, 0);
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(len);
    (head, body)
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn bridge_splits_target_process_to_relay_and_passes_other_processes_raw_l4() {
    let cert_dir = tempfile::tempdir().unwrap();
    let bundle = cert::ensure_local_certs(cert_dir.path()).unwrap();
    let acceptor = bundle.build_tls_acceptor().unwrap();
    let connector = build_test_tls_connector(&bundle.ca_cert_pem);

    // 1. 模拟中转上游（CLIProxyAPI /v1/skydive）
    let relay_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_url = format!("http://{}", relay_listener.local_addr().unwrap());
    let (_temp, binding) = fixture(&relay_url, Protocol::CliProxyApi);

    // 2. 模拟真实 chatgpt.com HTTP 回退上游（验证不伪造权限/usage）
    let real_chatgpt_http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let real_chatgpt_origin = format!("http://{}", real_chatgpt_http.local_addr().unwrap());

    // 3. 模拟 L4 原始透传上游（非目标进程不经过 TLS 解密，直接字节透传）
    let raw_passthrough = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let raw_passthrough_addr = raw_passthrough.local_addr().unwrap();

    let mut cfg = bridge::BridgeProxyConfig {
        split_bind_addr: "127.0.0.1:0".parse().unwrap(),
        proxy_bind_addr: Some("127.0.0.1:0".parse().unwrap()),
        bind_ipv6_loopback: false,
        intercept_processes: Vec::new(),
        require_official_signature: false,
        intercept_pids: [std::process::id()].into_iter().collect(),
        passthrough_upstream_host: "chatgpt.com".to_string(),
        passthrough_upstream_port: 443,
        passthrough_upstream_override: Some(raw_passthrough_addr),
        fallback_http_origin_override: Some(real_chatgpt_origin),
        dns_servers: Vec::new(),
    };

    let running = bridge::spawn_bridge_proxy(cfg.clone(), acceptor.clone(), Arc::clone(&binding))
        .await
        .unwrap();

    // 模拟中转：校验只收到供应商 API Key，绝未收到官方 Skydive 发来的 ChatGPT OAuth 令牌。
    let relay_task = tokio::spawn(async move {
        for idx in 0..3 {
            let (socket, head, _) = receive(&relay_listener).await;
            let expected_req = if idx == 0 {
                "post /v1/skydive?dcid=0 http/1.1"
            } else {
                "post /v1/skydive http/1.1"
            };
            assert!(head.starts_with(expected_req), "unexpected request line: {head}");
            assert!(head.contains(&format!("authorization: bearer {KEY}")));
            assert!(!head.contains("official-chatgpt-oauth-secret"));
            let reply = json!({
                "session": {"id": "bridged-session-1"},
                "transport": {"type": "webrtc", "dcid": 0, "sdp": SDP}
            })
            .to_string();
            respond(socket, "201 Created", "Content-Type: application/json\r\n", &reply).await;
        }
    });

    // 模拟真实 chatgpt.com：确认 /backend-api/wham/usage 原样转发官方业务头，并完整透传多值 Set-Cookie 等响应头。
    let real_task = tokio::spawn(async move {
        let (mut socket, _) = real_chatgpt_http.accept().await.unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut head).await.unwrap(), 0);
        }
        let lower = head.to_ascii_lowercase();
        assert!(lower.starts_with("get /backend-api/wham/usage?source=skydive http/1.1"));
        assert!(lower.contains("authorization: bearer official-chatgpt-oauth-secret"));
        assert!(lower.contains("x-openai-codex-pricing-chooser: 1"));
        assert!(lower.contains("originator: codex desktop"));
        respond(
            socket,
            "200 OK",
            "Content-Type: application/json\r\nSet-Cookie: a=1; Path=/\r\nSet-Cookie: b=2; Path=/\r\nX-Upstream-Trace: ok\r\n",
            r#"{"plan_type":"real_official","rate_limit":{"allowed":true}}"#,
        )
        .await;
    });

    // A. Split-TLS 直连测试（同一 keep-alive TLS 连接上测试 robots / rgstr / realtime/sd / wham/usage）
    {
        let tcp = tokio::net::TcpStream::connect(running.split_addr).await.unwrap();
        let server_name = rustls::pki_types::ServerName::try_from("chatgpt.com").unwrap();
        let mut tls = connector.connect(server_name, tcp).await.unwrap();

        // /robots.txt
        tls.write_all(b"GET /robots.txt HTTP/1.1\r\nHost: chatgpt.com\r\n\r\n")
            .await
            .unwrap();
        let (head, body) = read_raw_http_response(&mut tls).await;
        assert!(head.starts_with("HTTP/1.1 200"));
        assert!(body.is_empty());

        // /ces/v1/rgstr
        tls.write_all(
            b"POST /ces/v1/rgstr HTTP/1.1\r\nHost: chatgpt.com\r\nContent-Length: 2\r\n\r\n{}",
        )
        .await
        .unwrap();
        let (head, body) = read_raw_http_response(&mut tls).await;
        assert!(head.starts_with("HTTP/1.1 200"));
        assert_eq!(body, b"{}");

        // /realtime/sd（携带官方 OAuth 令牌，验证被改道到中转且令牌不泄漏）
        let offer_bytes = offer().to_string();
        let req = format!(
            "POST /realtime/sd?dcid=0 HTTP/1.1\r\nHost: chatgpt.com\r\nAuthorization: Bearer official-chatgpt-oauth-secret\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            offer_bytes.len(),
            offer_bytes
        );
        tls.write_all(req.as_bytes()).await.unwrap();
        let (head, body) = read_raw_http_response(&mut tls).await;
        assert!(head.starts_with("HTTP/1.1 201"));
        let answer: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(answer["session"]["id"], "bridged-session-1");
        assert_eq!(answer["transport"]["sdp"], SDP);

        // /backend-api/wham/usage（验证官方业务请求头与多值 Set-Cookie 响应头完整透传）
        tls.write_all(
            b"GET /backend-api/wham/usage?source=skydive HTTP/1.1\r\nHost: chatgpt.com\r\nAuthorization: Bearer official-chatgpt-oauth-secret\r\nx-openai-codex-pricing-chooser: 1\r\noriginator: Codex Desktop\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let (head, body) = read_raw_http_response(&mut tls).await;
        assert!(head.starts_with("HTTP/1.1 200"));
        let lower_head = head.to_ascii_lowercase();
        assert!(lower_head.contains("set-cookie: a=1; path=/"));
        assert!(lower_head.contains("set-cookie: b=2; path=/"));
        assert!(lower_head.contains("x-upstream-trace: ok"));
        let usage: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(usage["plan_type"], "real_official");
    }

    // B. 经内置 SOCKS5 代理端口走 chatgpt.com:443（零提权接入路径）
    let proxy_addr = running.proxy_addr.unwrap();
    {
        let mut s = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut m = [0u8; 2];
        s.read_exact(&mut m).await.unwrap();
        assert_eq!(m, [0x05, 0x00]);
        let domain = b"chatgpt.com";
        let mut connect = vec![0x05, 0x01, 0x00, 0x03, domain.len() as u8];
        connect.extend_from_slice(domain);
        connect.extend_from_slice(&443u16.to_be_bytes());
        s.write_all(&connect).await.unwrap();
        let mut rep = [0u8; 10];
        s.read_exact(&mut rep).await.unwrap();
        assert_eq!(rep[1], 0x00);

        let server_name = rustls::pki_types::ServerName::try_from("chatgpt.com").unwrap();
        let mut tls = connector.connect(server_name, s).await.unwrap();
        let offer_bytes = offer().to_string();
        let req = format!(
            "POST /realtime/sd HTTP/1.1\r\nHost: chatgpt.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            offer_bytes.len(),
            offer_bytes
        );
        tls.write_all(req.as_bytes()).await.unwrap();
        let (head, body) = read_raw_http_response(&mut tls).await;
        assert!(head.starts_with("HTTP/1.1 201"));
        let answer: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(answer["session"]["id"], "bridged-session-1");
    }

    // C. 经同一端口的 HTTP CONNECT 代理走 chatgpt.com:443
    {
        let mut s = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        s.write_all(b"CONNECT chatgpt.com:443 HTTP/1.1\r\nHost: chatgpt.com:443\r\n\r\n")
            .await
            .unwrap();
        let mut line = vec![0u8; 64];
        let n = s.read(&mut line).await.unwrap();
        assert!(std::str::from_utf8(&line[..n]).unwrap().contains("200 Connection Established"));

        let server_name = rustls::pki_types::ServerName::try_from("chatgpt.com").unwrap();
        let mut tls = connector.connect(server_name, s).await.unwrap();
        let offer_bytes = offer().to_string();
        let req = format!(
            "POST /v1/connect HTTP/1.1\r\nHost: chatgpt.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            offer_bytes.len(),
            offer_bytes
        );
        tls.write_all(req.as_bytes()).await.unwrap();
        let (head, _) = read_raw_http_response(&mut tls).await;
        assert!(head.starts_with("HTTP/1.1 201"));
    }

    let snap = running.stats.snapshot();
    assert_eq!(snap.intercepted_connections, 3);
    assert_eq!(snap.answered_offers, 3);
    assert_eq!(snap.failed_offers, 0);
    // 确认桥接请求独立统计，不污染外部客户端 SignalActivity 计数！
    assert_eq!(binding.snapshot().activity.answered, 0);

    // D. 验证 ab.chatgpt.com（Statsig 准入校验）绝不被拦截，经代理端口直接 L4 透传！
    assert!(!bridge::is_chatgpt_host("ab.chatgpt.com"));
    assert!(bridge::is_chatgpt_host("chatgpt.com"));
    let passthrough_task = tokio::spawn(async move {
        for expected in [b"AB-STATSIG-RAW".as_slice(), b"RAW-L4-BYTES".as_slice()] {
            let (mut sock, _) = raw_passthrough.accept().await.unwrap();
            let mut buf = [0u8; 32];
            let n = sock.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], expected);
            sock.write_all(b"RAW-L4-REPLY").await.unwrap();
        }
    });
    {
        let mut s = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        s.write_all(b"CONNECT ab.chatgpt.com:443 HTTP/1.1\r\nHost: ab.chatgpt.com:443\r\n\r\n")
            .await
            .unwrap();
        let mut line = vec![0u8; 64];
        let n = s.read(&mut line).await.unwrap();
        assert!(std::str::from_utf8(&line[..n]).unwrap().contains("200 Connection Established"));
        s.write_all(b"AB-STATSIG-RAW").await.unwrap();
        let mut reply = [0u8; 16];
        let n = s.read(&mut reply).await.unwrap();
        assert_eq!(&reply[..n], b"RAW-L4-REPLY");
    }

    // E. 关闭拦截后 Split-TLS 也走 L4 原始字节直通透传，不触碰 TLS 握手！
    running.set_intercept_enabled(false);
    {
        let mut tcp = tokio::net::TcpStream::connect(running.split_addr).await.unwrap();
        tcp.write_all(b"RAW-L4-BYTES").await.unwrap();
        let mut reply = [0u8; 16];
        let n = tcp.read(&mut reply).await.unwrap();
        assert_eq!(&reply[..n], b"RAW-L4-REPLY");
    }
    assert_eq!(running.stats.snapshot().passthrough_connections, 2);

    // 验证配置不包含当前 PID 时也不会拦截，且开启签名要求时伪造路径被拒
    cfg.intercept_pids.clear();
    assert!(!cfg.should_intercept(Some(&bridge::ProcessIdentity {
        pid: std::process::id(),
        exe_path: "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".to_string(),
        process_name: "Google Chrome".to_string(),
    })));
    cfg.intercept_processes = vec!["Skydive".to_string()];
    assert!(cfg.should_intercept(Some(&bridge::ProcessIdentity {
        pid: 99999,
        exe_path: "/Applications/ChatGPT.app/Contents/Resources/Skydive.app/Contents/MacOS/Skydive".to_string(),
        process_name: "Skydive".to_string(),
    })));
    cfg.require_official_signature = true;
    assert!(!cfg.should_intercept(Some(&bridge::ProcessIdentity {
        pid: 99998,
        exe_path: "/tmp/Skydive".to_string(),
        process_name: "Skydive".to_string(),
    })));

    timeout(Duration::from_secs(5), relay_task).await.unwrap().unwrap();
    timeout(Duration::from_secs(5), real_task).await.unwrap().unwrap();
    timeout(Duration::from_secs(5), passthrough_task).await.unwrap().unwrap();
    running.abort();
}

#[test]
fn non_skybridge_json_protocols_accept_large_official_state_snapshot() {
    let mut big = offer();
    big["session"]["state_snapshot"] = json!({"blob": "a".repeat(2 * 1024 * 1024)});
    big["session"]["context"] = Value::Null;
    let bytes = big.to_string().into_bytes();
    assert!(bytes.len() > 2 * 1024 * 1024);
    for proto in [
        Protocol::CliProxyApi,
        Protocol::CodexPool,
        Protocol::RealtimeSd,
        Protocol::SkyBridge,
    ] {
        assert!(Offer::parse(&bytes, proto).is_ok(), "protocol {proto:?} should accept >1 MiB official snapshot");
    }
    assert_eq!(Offer::parse(&bytes, Protocol::RawRoute).err().map(|e| e.0), Some(413));
}

#[test]
fn non_skybridge_json_answers_preserve_resume_metadata_and_allow_null_dcid() {
    let raw = json!({
        "session": {
            "id": "sd-resume",
            "state_revision": 12,
            "window_index": 3,
            "history": {"id": "hist-1", "number": 4, "resume": true, "secret": "drop-me"}
        },
        "transport": {"type": "webrtc", "dcid": null, "sdp": SDP}
    })
    .to_string();
    for proto in [
        Protocol::SkyBridge,
        Protocol::CodexPool,
        Protocol::CliProxyApi,
        Protocol::RealtimeSd,
    ] {
        let parsed = protocol::answer(raw.as_bytes(), proto, None).unwrap();
        assert_eq!(parsed["session"]["state_revision"], 12);
        assert_eq!(parsed["session"]["window_index"], 3);
        assert_eq!(
            parsed["session"]["history"],
            json!({"id": "hist-1", "number": 4, "resume": true})
        );
        assert_eq!(parsed["transport"]["dcid"], 0);
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn bridge_forwards_cache_headers_retry_after_rejects_unsupported_instant_connect_and_streams_sse() {
    let cert_dir = tempfile::tempdir().unwrap();
    let bundle = cert::ensure_local_certs(cert_dir.path()).unwrap();
    let acceptor = bundle.build_tls_acceptor().unwrap();
    let connector = build_test_tls_connector(&bundle.ca_cert_pem);

    // 1. 模拟 codex-pool 中转：首次返回 201 + OpenAI-Cache-Expires-At + resume 字段；二次返回 429 + Retry-After
    let relay_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_url = format!("http://{}/backend-api/codex/v1", relay_listener.local_addr().unwrap());
    let (_temp, binding) = fixture(&relay_url, Protocol::CodexPool);

    // 2. 模拟真实 chatgpt.com 返回 text/event-stream SSE 响应
    let sse_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sse_origin = format!("http://{}", sse_listener.local_addr().unwrap());

    let cfg = bridge::BridgeProxyConfig {
        split_bind_addr: "127.0.0.1:0".parse().unwrap(),
        proxy_bind_addr: None,
        bind_ipv6_loopback: false,
        intercept_processes: Vec::new(),
        require_official_signature: false,
        intercept_pids: [std::process::id()].into_iter().collect(),
        passthrough_upstream_host: "chatgpt.com".to_string(),
        passthrough_upstream_port: 443,
        passthrough_upstream_override: None,
        fallback_http_origin_override: Some(sse_origin),
        dns_servers: Vec::new(),
    };
    let running = bridge::spawn_bridge_proxy(cfg.clone(), acceptor.clone(), Arc::clone(&binding))
        .await
        .unwrap();

    let relay_task = tokio::spawn(async move {
        let (socket, head, _) = receive(&relay_listener).await;
        assert!(head.starts_with("post /realtime/sd?dcid=0 http/1.1"), "got {head}");
        let reply = json!({
            "session": {"id": "sd-warm", "state_revision": 5, "window_index": 1},
            "transport": {"type": "webrtc", "dcid": null, "sdp": SDP}
        })
        .to_string();
        respond(
            socket,
            "201 Created",
            "Content-Type: application/json\r\nOpenAI-Cache-Expires-At: 1790000000\r\n",
            &reply,
        )
        .await;

        let (socket, _, _) = receive(&relay_listener).await;
        respond(
            socket,
            "429 Too Many Requests",
            "Content-Type: application/json\r\nRetry-After: 42\r\n",
            r#"{"error":"rate_limited"}"#,
        )
        .await;
    });

    let sse_task = tokio::spawn(async move {
        let (mut socket, _) = sse_listener.accept().await.unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut head).await.unwrap(), 0);
        }
        let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\ndata: event-1\n\ndata: event-2\n\n";
        socket.write_all(resp.as_bytes()).await.unwrap();
    });

    // A. 验证 OpenAI-Cache-Expires-At、429 Retry-After 与 SSE chunked 透传
    {
        let tcp = TcpStream::connect(running.split_addr).await.unwrap();
        let server_name = rustls::pki_types::ServerName::try_from("chatgpt.com").unwrap();
        let mut tls = connector.connect(server_name, tcp).await.unwrap();

        let mut warm = offer();
        warm["transport"]["instant_connect"] = json!(true);
        let warm_str = warm.to_string();
        let req1 = format!(
            "POST /realtime/sd?dcid=0 HTTP/1.1\r\nHost: chatgpt.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            warm_str.len(),
            warm_str
        );
        tls.write_all(req1.as_bytes()).await.unwrap();
        let (head, body) = read_raw_http_response(&mut tls).await;
        assert!(head.starts_with("HTTP/1.1 201"));
        assert!(head.to_ascii_lowercase().contains("openai-cache-expires-at: 1790000000"));
        let answer: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(answer["session"]["state_revision"], 5);
        assert_eq!(answer["session"]["window_index"], 1);

        let req2 = format!(
            "POST /realtime/sd HTTP/1.1\r\nHost: chatgpt.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            warm_str.len(),
            warm_str
        );
        tls.write_all(req2.as_bytes()).await.unwrap();
        let (head, _) = read_raw_http_response(&mut tls).await;
        assert!(head.starts_with("HTTP/1.1 429"));
        assert!(head.to_ascii_lowercase().contains("retry-after: 42"));

        // SSE 流式透传（chunked）
        tls.write_all(
            b"GET /backend-api/events HTTP/1.1\r\nHost: chatgpt.com\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let mut raw_sse = Vec::new();
        tls.read_to_end(&mut raw_sse).await.unwrap();
        let sse_text = String::from_utf8_lossy(&raw_sse);
        assert!(sse_text.starts_with("HTTP/1.1 200"));
        assert!(sse_text.to_ascii_lowercase().contains("transfer-encoding: chunked"));
        assert!(sse_text.contains("data: event-1\n\n"));
        assert!(sse_text.contains("data: event-2\n\n"));
    }

    let snap = running.stats.snapshot();
    assert_eq!(snap.instant_connect_offers, 2);
    assert_eq!(snap.fallback_requests, 1);
    assert_eq!(snap.fallback_failed, 0);
    timeout(Duration::from_secs(5), relay_task).await.unwrap().unwrap();
    timeout(Duration::from_secs(5), sse_task).await.unwrap().unwrap();
    running.abort();

    // B. 验证 RawRoute 与 OpenDive 收到 instant_connect: true 时在桥接层直接拒绝 422 instant_connect_unsupported
    for proto in [Protocol::RawRoute, Protocol::OpenDive] {
        let (_t, b) = fixture("https://relay.test/v1", proto);
        let r = bridge::spawn_bridge_proxy(cfg.clone(), acceptor.clone(), Arc::clone(&b))
            .await
            .unwrap();
        let tcp = TcpStream::connect(r.split_addr).await.unwrap();
        let server_name = rustls::pki_types::ServerName::try_from("chatgpt.com").unwrap();
        let mut tls = connector.connect(server_name, tcp).await.unwrap();
        let mut warm = offer();
        warm["transport"]["instant_connect"] = json!(true);
        let s = warm.to_string();
        let req = format!(
            "POST /realtime/sd HTTP/1.1\r\nHost: chatgpt.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            s.len(),
            s
        );
        tls.write_all(req.as_bytes()).await.unwrap();
        let (head, body) = read_raw_http_response(&mut tls).await;
        assert!(head.starts_with("HTTP/1.1 422"), "{proto:?} expected 422, got {head}");
        let err_json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(err_json["error"]["code"], "instant_connect_unsupported");
        assert_eq!(r.stats.snapshot().instant_connect_offers, 1);
        assert_eq!(r.stats.snapshot().failed_offers, 1);
        r.abort();
    }
}

#[cfg(unix)]
#[test]
fn bridge_status_recommends_restart_when_stopped_with_stale_relay_vault_while_running() {
    let dir = tempfile::tempdir().unwrap();
    let relay_key = vault::profile_key(false, "provider-xyz");
    vault::switch_profile_in_dir(dir.path(), &relay_key).unwrap();
    assert_eq!(vault::current_profile(dir.path()), relay_key);

    // 模拟桥接关闭时写入期望态 Official，但 Skydive.app 仍在运行导致跳过热切：
    vault::set_desired_profile(true, "");
    let synced_while_running = vault::sync_desired_in_dir(dir.path(), true);
    assert!(!synced_while_running, "运行中不得热切 SQLite");
    assert_eq!(vault::current_profile(dir.path()), relay_key);
    assert!(
        compute_vault_restart_recommended(None, synced_while_running),
        "桥接为 None 且滞留 relay_* 时必须推荐重启 Skydive"
    );

    // 模拟 Skydive.app 退出后再次轮询：自动补切回 official，重启推荐清零。
    let synced_after_exit = vault::sync_desired_in_dir(dir.path(), false);
    assert!(synced_after_exit);
    assert_eq!(vault::current_profile(dir.path()), "official");
    assert!(!compute_vault_restart_recommended(None, synced_after_exit));

    // 同时验证活跃桥接分支在同步完成后清零标志。
    let mut active_flag = true;
    assert!(compute_vault_restart_recommended(Some(&mut active_flag), false));
    assert!(active_flag);
    assert!(!compute_vault_restart_recommended(Some(&mut active_flag), true));
    assert!(!active_flag);
}

