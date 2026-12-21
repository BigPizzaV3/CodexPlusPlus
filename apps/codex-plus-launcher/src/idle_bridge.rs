//! 显式本机验收。真实墙钟、只读桥接和 SQLite 数据服务，仅使用本测试进程的沙箱。
use super::*;
use codex_plus_core::{
    resident_helper,
    routes::{CoreRuntimeService, handle_bridge_request},
    status::StatusStore,
};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
#[ignore = "10 minute idle polling acceptance run with Node 24 and a sandboxed launcher"]
async fn idle_bridge_request_budget() -> Result<()> {
    let root = codex_plus_core::test_sandbox::active_home().context("必须在家目录沙箱验收")?;
    let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
    let database = default_codex_db_path();
    anyhow::ensure!(
        home.starts_with(&root) && database.parent() == Some(&home) && !database.exists()
    );
    std::fs::create_dir_all(&home)?;
    let active = if std::env::var("CODEX_PLUS_IDLE_TEST_ACTIVE").as_deref() == Ok("1") {
        Some(start_fixture_upstream().await?)
    } else {
        None
    };
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    resident_helper::ensure_resident_helper(port)?;
    struct Stop;
    impl Drop for Stop {
        fn drop(&mut self) {
            resident_helper::stop_resident_helper();
        }
    }
    let _stop = Stop;
    let ctx = BridgeContext::core_with_data(
        Arc::new(CoreRuntimeService::new(
            0,
            StatusStore::new(root.join("status.json")),
        )),
        Arc::new(LauncherDataService::default()),
    )
    .with_helper_port(port);
    let mut command = tokio::process::Command::new("node");
    #[cfg(windows)]
    command.creation_flags(codex_plus_core::windows_create_no_window());
    command
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/idle_bridge.mjs"))
        .arg(database);
    if active.is_some() {
        command.arg(port.to_string());
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut input = child.stdin.take().unwrap();
    eprintln!("idle bridge fixture PID {}", std::process::id());
    while let Some(line) = tokio::time::timeout(Duration::from_secs(40), output.next_line()).await?? {
        let (id, path, payload): (u64, String, Value) = serde_json::from_str(&line)?;
        anyhow::ensure!(matches!(
            path.as_str(),
            "/backend/status"
                | "/proxy-status"
                | "/thread-usage-live"
                | "/request-log/recent"
                | "/extensions/history"
        ));
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            handle_bridge_request(ctx.clone(), &path, payload),
        ).await?;
        anyhow::ensure!(result["status"] != "failed", "read failed on {path}");
        let mut message = serde_json::to_vec(&(id, result))?;
        message.push(b'\n');
        input.write_all(&message).await?;
    }
    anyhow::ensure!(child.wait().await?.success(), "轮询验收失败");
    if let Some(task) = active {
        let upstream = tokio::time::timeout(Duration::from_secs(5), task).await?;
        upstream??;
    }
    Ok(())
}

/// 只有显式活动验收会启动。上游和客户端都在沙箱内，只接受两次合成请求。
async fn start_fixture_upstream() -> Result<tokio::task::JoinHandle<Result<()>>> {
    use codex_plus_core::settings::{
        BackendSettings, RelayMode, RelayProfile, RelayProtocol, SettingsStore,
    };
    let root = codex_plus_core::test_sandbox::root().context("缺少沙箱")?;
    let settings = codex_plus_core::paths::default_settings_path();
    anyhow::ensure!(settings.starts_with(root) && !settings.exists());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/fixture/v1", listener.local_addr()?);
    let relay = RelayProfile {
        id: "bridge-local".into(),
        name: "bridge-local".into(),
        relay_mode: RelayMode::PureApi,
        protocol: RelayProtocol::Responses,
        model: "fixture".into(),
        base_url: url.clone(),
        upstream_base_url: url.clone(),
        no_auth: true,
        ..RelayProfile::default()
    };
    SettingsStore::default().save(&BackendSettings {
        relay_profiles_enabled: true,
        active_relay_id: relay.id.clone(),
        relay_profiles: vec![relay],
        ..BackendSettings::default()
    })?;
    let selected = SettingsStore::default().load()?.active_relay_profile();
    anyhow::ensure!(selected.base_url == url && selected.no_auth);
    Ok(tokio::spawn(async move {
        for turn in 1..=2 {
            let (stream, _) = listener.accept().await?;
            let mut reader = BufReader::new(stream);
            let mut length = None;
            loop {
                let mut line = String::new();
                anyhow::ensure!(reader.read_line(&mut line).await? > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':')
                    && key.eq_ignore_ascii_case("content-length")
                {
                    length = Some(value.trim().parse::<usize>()?);
                }
            }
            let length = length.context("缺少请求长度")?;
            anyhow::ensure!((1_048_576..=2_097_152).contains(&length));
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await?;
            let request: Value = serde_json::from_slice(&body)?;
            anyhow::ensure!(request["model"] == "fixture" && request["stream"] == true);
            let output = &request["input"][1];
            anyhow::ensure!(output["type"] == "function_call_output");
            anyhow::ensure!(output["output"].as_str().unwrap_or_default().len() == 1_048_576);
            let mut socket = reader.into_inner();
            let first = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ready\"}\n\n";
            let done = json!({"type":"response.completed","response":{
                "id":format!("resp_{turn}"),"object":"response","status":"completed","output":[]
            }});
            let end = format!("data: {done}\n\n");
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                first.len() + end.len()
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
            socket.write_all(headers.as_bytes()).await?;
            socket.write_all(first.as_bytes()).await?;
            tokio::time::sleep(Duration::from_secs(2)).await;
            socket.write_all(end.as_bytes()).await?;
            socket.shutdown().await?;
        }
        Ok(())
    }))
}
