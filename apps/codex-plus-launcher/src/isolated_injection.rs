//! 显式实机回归：只连接本测试启动的临时实例，不复用已登录的桌面或固定调试端口。
//! cargo test -p codex-plus-launcher --lib isolated_injection:: -- --ignored --nocapture
use super::*;
use codex_plus_core::{bridge, cdp, launcher};
use std::process::Stdio;
use tokio::time::{Instant, sleep, timeout};

async fn owned_page(port: u16, browser_id: &str) -> Result<String> {
    anyhow::ensure!(
        cdp::browser_identity(port).await?.browser_id()? == browser_id,
        "实例身份变更"
    );
    let page = cdp::pick_injectable_codex_page_target(&cdp::list_targets(port).await?)?;
    anyhow::ensure!(cdp::is_primary_codex_page_target(&page), "不是主窗口");
    let ws = page.web_socket_debugger_url.context("主窗口没有调试连接")?;
    cdp::validate_cdp_websocket_url(&ws, port)?;
    Ok(ws)
}

async fn assert_live(port: u16, browser_id: &str) -> Result<()> {
    let ws = owned_page(port, browser_id).await?;
    let ready = r#"typeof window.codexPlus?.extension === 'function'
        && window.__codexPlusUserScriptsBootstrap === true
        && window.__codexPlusHostBridgeReady === true
        && typeof window.__codexSessionDeleteBridge === 'function'"#;
    timeout(Duration::from_secs(10), async {
        loop {
            if bridge::evaluate_script(&ws, ready)
                .await?
                .pointer("/result/result/value")
                == Some(&json!(true))
            {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("拓展运行时没有就绪")??;
    anyhow::ensure!(launcher::bridge_health_ok(port).await?, "桥接健康检查失败");
    // 不只看挂载标志：验证一轮页面 → 绑定 → 当前 helper → 页面回调，绝不返回请求内容。
    let probe = "window.__codexSessionDeleteBridge('/proxy-status', {__codexPlusBridgeKind: 'host'}).then(() => false, () => true)";
    let result = bridge::evaluate_script_with_await_promise(&ws, probe, true).await?;
    anyhow::ensure!(
        result.pointer("/result/result/value") == Some(&json!(true)),
        "未阻止无授权的 renderer host 调用"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
fn isolated_desktop(
    app: &Path,
    base: &Path,
    profile: &Path,
    codex: &Path,
) -> std::io::Result<tokio::process::Child> {
    tokio::process::Command::new(app.join("Contents/MacOS/ChatGPT"))
        .env_clear()
        .env("HOME", base)
        .env("CODEX_HOME", codex)
        .env("CODEX_SQLITE_HOME", codex)
        .env("TMPDIR", base)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--remote-debugging-port=0")
        .arg("--no-first-run")
        .arg("--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE localhost, EXCLUDE 127.0.0.1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
}

#[tokio::test]
#[ignore = "需要 macOS 上的 ChatGPT.app；显式启动隔离的未登录窗口"]
async fn cold_inject_reload_and_repair_without_restarting_desktop() -> Result<()> {
    let home = codex_plus_core::test_sandbox::active_home().context("测试未进入沙箱")?;
    let dir = tempfile::tempdir_in(&home)?;
    let profile = dir.path().join("profile");
    let codex = dir.path().join("codex");
    std::fs::create_dir(&profile)?;
    std::fs::create_dir(&codex)?;
    let app = Path::new("/Applications/ChatGPT.app");
    let started = Instant::now();
    let mut child = isolated_desktop(app, dir.path(), &profile, &codex)?;
    let (port, id) = timeout(Duration::from_secs(40), async {
        loop {
            anyhow::ensure!(child.try_wait()?.is_none(), "隔离窗口启动失败");
            if let Ok(text) = std::fs::read_to_string(profile.join("DevToolsActivePort")) {
                let mut lines = text.lines();
                if let Some(port) = lines.next().and_then(|v| v.parse().ok())
                    && let Some(id) = lines
                        .next()
                        .and_then(|s| s.strip_prefix("/devtools/browser/"))
                    && !id.is_empty()
                    && owned_page(port, id).await.is_ok()
                {
                    return Ok::<_, anyhow::Error>((port, id.to_owned()));
                }
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("没有找到隔离主窗口")??;
    eprintln!("desktop-ready-ms={}", started.elapsed().as_millis());
    let hooks = LauncherHooks::default();
    let helper = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    hooks.start_helper(helper).await?;
    let result: Result<()> = async {
        let first = Instant::now();
        anyhow::ensure!(timeout(Duration::from_secs(31), hooks.ensure_injection(port, helper, app)).await?, "冷启动注入失败");
        assert_live(port, &id).await?;
        eprintln!("first-live-ms={}", first.elapsed().as_millis());
        // 没有需要预加载的拓展时，启动钩子可以直接返回。这里必须实际换一份文档，
        // 不能把 Page.reload 返回后、导航开始前仍然健康的旧页面误计为刷新成功。
        let ws = owned_page(port, &id).await?;
        let mark = "Object.defineProperty(document, '__cppBeforeReload', {value: true}).__cppBeforeReload";
        let marked = bridge::evaluate_script(&ws, mark).await?;
        anyhow::ensure!(marked.pointer("/result/result/value") == Some(&json!(true)), "未能标记旧文档");
        let reload = Instant::now();
        bridge::send_cdp_command(&ws, "Page.reload", json!({})).await?;
        timeout(Duration::from_secs(30), async {
            let fresh = "document.readyState === 'complete' && location.protocol === 'app:' && !document.__cppBeforeReload";
            loop {
                if let Ok(result) = bridge::evaluate_script(&ws, fresh).await
                    && result.pointer("/result/result/value") == Some(&json!(true))
                {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        }).await.context("隔离主窗口未加载新文档")?;
        anyhow::ensure!(owned_page(port, &id).await? == ws, "刷新后主窗口发生变化");
        assert_live(port, &id).await?;
        eprintln!("reload-live-ms={}", reload.elapsed().as_millis());
        let ws = owned_page(port, &id).await?;
        bridge::evaluate_script(&ws, "window.__codexSessionDeleteBridge = undefined").await?;
        anyhow::ensure!(!launcher::bridge_health_ok(port).await?, "未检出桥接中断");
        let repair = Instant::now();
        anyhow::ensure!(launcher::check_and_reinject_bridge(port, helper).await, "已有窗口未修复");
        assert_live(port, &id).await?;
        eprintln!("repair-live-ms={}", repair.elapsed().as_millis());
        Ok(())
    }.await;
    hooks.shutdown_helper(helper).await;
    if child.try_wait()?.is_none() {
        child.kill().await?;
    }
    result
}
