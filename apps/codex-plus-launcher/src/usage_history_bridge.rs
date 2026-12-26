//! 通过真实启动器路由验收用量索引。各阶段启动独立进程，共用同一份沙箱数据。
use super::*;
use codex_plus_core::{
    extension_curation::utc_iso,
    routes::{CoreRuntimeService, handle_bridge_request},
    status::StatusStore,
    test_sandbox,
};
use std::fs;
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

const SESSION: &str = "00000000-0000-4000-8000-000000000001";
const PHASE: &str = "CODEX_PLUS_TEST_USAGE_BRIDGE_PHASE";

async fn settled(ctx: &BridgeContext, query: Value) -> Result<Value> {
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            // 与启动器分发路由时一样，将完整桥接请求放到堆上，避免超时轮询嵌套大状态机。
            let result =
                Box::pin(handle_bridge_request(ctx.clone(), "/usage/history", query.clone())).await;
            assert_ne!(result["enabled"], false, "用量历史未获授权");
            if result["scan"]["processing"] == false && result["complete"] == true {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .context("未读到已完成的用量快照")
}

fn check_counts(result: &Value, count: u64) {
    assert_eq!(result["status"], "ok");
    assert_eq!(result["source"], "persistent-local-rollout");
    assert_eq!(result["accountingVersion"], 2);
    let days = result["days"].as_array().unwrap();
    assert_eq!(days.len(), 1);
    let day = &days[0];
    assert_eq!(day["recordCount"], count);
    assert_eq!(day["usage"]["inputTokens"], 100 * count);
    assert_eq!(day["usage"]["cachedInputTokens"], 20 * count);
    assert_eq!(day["usage"]["outputTokens"], 10 * count);
    assert_eq!(day["usage"]["totalTokens"], 110 * count);
}

#[tokio::test]
async fn persistent_history_round_trip() -> Result<()> {
    let root = test_sandbox::root().context("缺少家目录沙箱")?;
    let Some(phase) = std::env::var_os(PHASE) else {
        let workspace = tempfile::tempdir_in(root)?;
        let home = workspace.path().join("codex");
        let state = workspace.path().join("state");
        fs::create_dir_all(home.join("sessions"))?;
        fs::create_dir(&state)?;
        let time = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() / 60 * 60;
        for phase in ["cold", "reopen", "append", "archive"] {
            let mut command = std::process::Command::new(std::env::current_exe()?);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                command.creation_flags(codex_plus_core::windows_create_no_window());
            }
            let status = command
                .args(["--exact", "usage_history_bridge::persistent_history_round_trip"])
                .env(PHASE, phase)
                .env("CODEX_PLUS_TEST_USAGE_TIME", time.to_string())
                .env("CODEX_HOME", &home)
                .env("CODEX_PLUS_STATE_DIR", &state)
                .status()?;
            anyhow::ensure!(status.success(), "用量路由验收失败 {phase}");
        }
        // --exact 未匹配测试也会以 0 退出，必须看到子进程产出的最终账本和归档。
        let archived: Value = serde_json::from_slice(&fs::read(state.join("expected.json"))?)?;
        check_counts(&archived, 2);
        assert_eq!(fs::read_dir(home.join("archived_sessions"))?.count(), 1);
        return Ok(());
    };
    let phase = phase.to_str().context("无效阶段")?;
    let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
    let settings = codex_plus_core::paths::default_settings_path();
    anyhow::ensure!(home.starts_with(root) && settings.starts_with(root));
    let state = settings.parent().unwrap();
    let ctx = BridgeContext::core_with_data(
        Arc::new(CoreRuntimeService::new(
            0,
            StatusStore::new(state.join("status.json")),
        )),
        Arc::new(LauncherDataService::default()),
    );
    let t = std::env::var("CODEX_PLUS_TEST_USAGE_TIME")?.parse::<u64>()?;
    let name = format!("rollout-2026-01-01T00-00-00-{SESSION}.jsonl");
    let source = home.join("sessions").join(&name);
    let count = |n: u64| json!({
        "type":"event_msg", "timestamp":utc_iso(t + n),
        "payload":{"type":"token_count","info":{
            "total_token_usage":{"input_tokens":100*n,"cached_input_tokens":20*n,"output_tokens":10*n},
            "last_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":10}
        }}
    });
    let enable = async |enabled: bool| {
        let result = handle_bridge_request(
            ctx.clone(),
            "/settings/set",
            json!({"usageHistoryEnabled":enabled}),
        )
        .await;
        assert_eq!(result["usageHistoryEnabled"], enabled);
    };
    let index_bytes = async || {
        let result = handle_bridge_request(
            ctx.clone(),
            "/settings/usage-history-storage",
            json!({}),
        )
        .await;
        result["indexBytes"].as_u64().unwrap()
    };
    let disabled = async || {
        let result = handle_bridge_request(ctx.clone(), "/usage/history", json!({})).await;
        assert_eq!(result["status"], "unavailable");
        assert_eq!(result["enabled"], false);
        assert_eq!(result["complete"], false);
        assert!(result.get("days").is_none());
    };
    match phase {
        "cold" => {
            let head = json!({"type":"session_meta","timestamp":utc_iso(t),
                "payload":{"id":SESSION,"model_provider":"custom"}});
            fs::write(&source, format!("{head}\n{}\n", count(1)))?;
            disabled().await;
            // 旧授权没有包含工具原文，升级不能自动授予新权限。
            fs::write(&settings, br#"{"usageHistoryEnabled":true,"relayProfiles":[]}"#)?;
            disabled().await;
            assert_eq!(index_bytes().await, 0);
            enable(true).await;
        }
        "reopen" => {}
        "append" => {
            let mut file = fs::OpenOptions::new().append(true).open(&source)?;
            writeln!(file, "{}", count(2))?;
        }
        "archive" => {
            fs::create_dir(home.join("archived_sessions"))?;
            fs::rename(&source, home.join("archived_sessions").join(name))?;
        }
        _ => anyhow::bail!("无效验收阶段"),
    }

    let rows = if matches!(phase, "cold" | "reopen") { 1 } else { 2 };
    let full = settled(
        &ctx,
        json!({
            "scopeSessionId":SESSION,"includeFingerprints":true,
            "includeSessionCursors":true,"includeActivity":true
        }),
    )
    .await?;
    check_counts(&full, rows);
    assert_eq!(full["scopedUsage"]["days"], full["days"]);
    assert_eq!(full["sessionCursors"][0]["total"]["totalTokens"], rows * 110);
    assert!(full["activityRecords"].is_array());
    assert!(full["days"][0]["accountingFingerprint"].is_string());
    assert!(index_bytes().await > 0);

    let saved = state.join("expected.json");
    if phase != "cold" {
        let previous: Value = serde_json::from_slice(&fs::read(&saved)?)?;
        if phase == "append" {
            assert!(full["revision"].as_u64().unwrap() > previous["revision"].as_u64().unwrap());
        } else {
            assert_eq!(full["days"], previous["days"]);
            if phase == "reopen" {
                assert_eq!(full["revision"], previous["revision"]);
            }
        }
    }
    fs::write(saved, serde_json::to_vec(&full)?)?;

    let clipped = settled(
        &ctx,
        json!({"sessionId":SESSION,"startAt":(t + 1) * 1000,"endAt":(t + 2) * 1000}),
    )
    .await?;
    assert_eq!(clipped["rangeApplied"], true);
    check_counts(&clipped, 1);
    assert!(clipped.get("sessionCursors").is_none());
    if phase == "archive" {
        // 跨午夜的测试进程可能已进入下一天，固定半开范围仍在上方独立验收。
        for period in ["all", "today", "week", "month"] {
            let current = settled(&ctx, json!({"period":period})).await?;
            if period == "all" || SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() < t + 60 {
                check_counts(&current, rows);
            }
        }
        enable(false).await;
        disabled().await;
        assert!(index_bytes().await > 0);
        enable(true).await;
        let restored = settled(&ctx, json!({})).await?;
        assert_eq!(restored["days"], full["days"]);
        assert_eq!(restored["revision"], full["revision"]);
    }
    clear_usage_history();
    Ok(())
}
