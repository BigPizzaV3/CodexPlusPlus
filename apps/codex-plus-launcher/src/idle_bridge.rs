//! 显式本机验收。真实墙钟、只读桥接和 SQLite 数据服务，仅使用本测试进程的沙箱。
use super::*;
use codex_plus_core::{
    resident_helper,
    routes::{CoreRuntimeService, handle_bridge_request},
    status::StatusStore,
};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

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
    let mut child = command
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/idle_bridge.mjs"))
        .arg(database)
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
    Ok(())
}
