use super::*;
use crate::settings::RelayProfile;

#[test]
fn ssh_targets_must_be_codex_registrations_and_not_command_options() {
    let temp = tempfile::tempdir().unwrap();
    assert!(registered_targets(temp.path()).is_empty());
    std::fs::write(temp.path().join(".codex-global-state.json"), serde_json::json!({
        "codex-managed-remote-connections": [
            {"sshAlias":"prod", "sshHost":"other.example", "name":"ignored label"},
            {"sshAlias":"prod"},
            {"sshHost":"server.test", "sshUser":"alice", "sshPort":2222},
            {"sshAlias":"-oOption"},
            {"sshAlias":"test; echo failure"},
            {"sshHost":"user@-oOption"},
            {"sshHost":"path/host"},
            {"sshAlias":"bad", "port":0},
            {"sshAlias":"bad", "port":"invalid"},
            {"sshHost":"a@b@c"},
            {"hostId":"ui-only"},
        ]
    }).to_string()).unwrap();
    let list = registered_targets(temp.path());
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].destination, "prod");
    assert_eq!(list[1].destination, "alice@server.test");
    let cmd = ssh_command(&list[1], 55119);
    let args: Vec<_> = cmd.as_std().get_args().map(|arg| arg.to_str().unwrap()).collect();
    for option in ["StrictHostKeyChecking=yes", "BatchMode=yes", "ExitOnForwardFailure=yes", "ControlPath=none", "PermitLocalCommand=no"] {
        assert!(args.contains(&option));
    }
    assert!(args.windows(2).any(|a| a == ["-p", "2222"]));
    assert!(args.windows(2).any(|a| a == ["-R", "127.0.0.1:55119:127.0.0.1:55119"]));
    assert!(args.windows(2).any(|a| a == ["--", "alice@server.test"]));
    assert!(args.last().unwrap().starts_with("python3 -I -B -u -c "));
}

#[test]
fn ssh_direct_route_tracks_switching_and_refuses_missing_or_self_managed_profiles() {
    let mut saved = BackendSettings {
        relay_profiles_enabled: true,
        active_relay_id: "one".into(),
        relay_profiles: vec![
            RelayProfile { id: "one".into(), model: "current".into(), ..Default::default() },
            RelayProfile { id: "two".into(), model_list: "second[1M]\nother".into(), ..Default::default() },
        ],
        ..Default::default()
    };
    assert_eq!(direct_route(&saved).unwrap().model.as_deref(), Some("current"));
    saved.active_relay_id = "two".into();
    assert_eq!(direct_route(&saved).unwrap().model.as_deref(), Some("second"));
    saved.relay_profiles_enabled = false;
    assert!(direct_route(&saved).is_none());
    saved.relay_profiles_enabled = true;
    saved.active_relay_id = "missing".into();
    assert!(direct_route(&saved).is_none());
}

#[test]
#[ignore = "需要可用的 Python 3.11+，仅在临时主目录内执行随仓库提供的远端辅助程序"]
fn ssh_linux_configuration_roundtrip() {
    let python = std::env::var_os("CODEX_PLUS_TEST_PYTHON").unwrap_or_else(|| "python3".into());
    let fixture = tempfile::tempdir().unwrap();
    let result = std::process::Command::new(python)
        .args(["-I", "-B", "-c", include_str!("remote_test.py")])
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ssh_provider/remote.py"))
        .arg(fixture.path())
        .env("HOME", fixture.path())
        .status()
        .unwrap();
    assert!(result.success());
}

#[tokio::test]
async fn ssh_model_lease_follows_two_local_providers_and_rejects_unrelated_requests() {
    use crate::settings::{RelayMode, RelayProtocol};
    use serde_json::json;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

    // 设置供应商写进测试沙箱，单独的进程保证不和其他网关测试争用。
    const CHILD: &str = "CODEX_PLUS_TEST_SSH_LEASE";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "ssh_provider::tests::ssh_model_lease_follows_two_local_providers_and_rejects_unrelated_requests"])
            .env(CHILD, "1")
            .status().unwrap();
        assert!(result.success());
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let accept = tokio::spawn(async move {
        while let Ok((conn, _)) = listener.accept().await {
            crate::launcher::ssh_relay::handle(conn, "lease-id".into()).await;
        }
    });
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(6)).build().unwrap();
    let send = |path: &str, auth: &str| client.post(format!("{endpoint}{path}"))
        .bearer_auth(auth)
        .header("session-id", "same-remote-thread")
        .header("x-codex-untrusted", "not-forwarded")
        .json(&json!({"model":"remote-name","input":"hello","stream":false})).send();
    assert_eq!(send("/v1/responses", "expired").await.unwrap().status(), 403);
    assert_eq!(send("/settings/set", "lease-id").await.unwrap().status(), 403);
    let store = SettingsStore::default();
    let mut saved = store.load().unwrap_or_default();
    saved.relay_profiles_enabled = true;
    saved.relay_profiles.clear();
    let mut upstreams = Vec::new();
    for name in ["first", "second"] {
        let upstream = MockServer::start().await;
        Mock::given(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id":"response","object":"response","model":name,"status":"completed",
                "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":name}]}]
            })))
            .mount(&upstream).await;
        let base = format!("{}/v1", upstream.uri());
        saved.active_relay_id = name.into();
        saved.relay_profiles.push(RelayProfile {
            id: name.into(),
            name: name.into(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::Responses,
            model: name.into(),
            model_list: name.into(),
            api_key: format!("fixture-{name}"),
            base_url: base.clone(),
            auth_contents: json!({"OPENAI_API_KEY":format!("fixture-{name}")}).to_string(),
            config_contents: format!("model_provider = 'custom'\nmodel = '{name}'\n[model_providers.custom]\nbase_url = '{base}'\nwire_api = 'responses'\n"),
            ..Default::default()
        });
        saved.settings_revision = store.save_versioned(&saved).unwrap();
        let response = send("/v1/responses", "lease-id").await.unwrap();
        assert_eq!(response.status(), 200);
        let requests = upstream.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.body_json::<serde_json::Value>().unwrap()["model"], name);
        assert_eq!(request.headers["authorization"].to_str().unwrap(), format!("Bearer fixture-{name}"));
        assert!(request.headers.get("x-codex-untrusted").is_none());
        upstreams.push(upstream);
    }
    {
        use crate::gateway::store::{AgentBinding, GatewayProvider, GatewaySettings};
        let routed = MockServer::start().await;
        Mock::given(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id":"via-gateway","object":"response","model":"third","status":"completed","output":[]
            })))
            .mount(&routed).await;
        let mut gateway = GatewaySettings::default();
        gateway.providers.push(GatewayProvider::new(RelayProfile {
            id: "provider".into(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::Responses,
            base_url: format!("{}/v1", routed.uri()),
            api_key: "fixture-third".into(),
            name: "third provider".into(),
            auth_contents: json!({"OPENAI_API_KEY":"fixture-third"}).to_string(),
            config_contents: format!("model_provider = 'custom'\nmodel = 'third'\n[model_providers.custom]\nbase_url = '{}/v1'\nwire_api = 'responses'\n", routed.uri()),
            model_list: "third".into(),
            ..Default::default()
        }, "manual"));
        gateway.bindings.insert("codex".into(), AgentBinding {
            enabled: true,
            model: "third".into(),
            ..Default::default()
        });
        GatewayStore::default().save(&gateway).unwrap();
        saved.active_relay_id = apply::CODEX_GATEWAY_RELAY_ID.into();
        saved.relay_profiles.push(RelayProfile {
            id: saved.active_relay_id.clone(),
            ..Default::default()
        });
        saved.settings_revision = store.save_versioned(&saved).unwrap();
        let response = send("/v1/responses", "lease-id").await.unwrap();
        let status = response.status();
        let error = response.json::<serde_json::Value>().await.unwrap_or_default();
        assert_eq!(status, 200, "{}", error["error"]["message"]);
        let requests = routed.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].body_json::<serde_json::Value>().unwrap()["model"], "third");
        assert_eq!(requests[0].headers["authorization"], "Bearer fixture-third");
        upstreams.push(routed);
    }
    saved.relay_profiles_enabled = false;
    store.save(&saved).unwrap();
    assert_eq!(send("/v1/responses", "lease-id").await.unwrap().status(), 503);
    for upstream in upstreams {
        assert_eq!(upstream.received_requests().await.unwrap().len(), 1);
    }
    accept.abort();
}
