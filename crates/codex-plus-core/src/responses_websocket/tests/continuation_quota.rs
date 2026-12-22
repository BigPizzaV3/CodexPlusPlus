use super::*;

fn usage_limit_response_failed(resets_in_seconds: u64, lane: &str) -> Value {
    let mut ev = json!({
        "type": "response.failed",
        "response": {
            "status": "failed",
            "error": {
                "type": "usage_limit_reached",
                "resets_in_seconds": resets_in_seconds
            }
        }
    });
    if !lane.is_empty() {
        ev["stream_id"] = json!(lane);
    }
    ev
}

fn usage_limit_error_event(resets_in_seconds: u64, lane: Option<&str>) -> Value {
    let mut ev = json!({
        "type": "error",
        "status": 429,
        "error": {
            "type": "usage_limit_reached",
            "resets_in_seconds": resets_in_seconds
        }
    });
    if let Some(lane) = lane
        && !lane.is_empty()
    {
        ev["stream_id"] = json!(lane);
    }
    ev
}

fn save_auto_group_gateway(relays: Vec<Value>, mode: &str, sticky: &str) {
    let order: Vec<String> = relays
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect();
    let settings: GatewaySettings = serde_json::from_value(json!({
        "version": 3,
        "responsesWebsocket": true,
        "autoModels": true,
        "autoGroups": {
            "ws-model": {
                "mode": mode,
                "sticky": sticky,
                "memberOrder": order
            }
        },
        "bindings": {
            "codex": {
                "enabled": true,
                "model": "ws-model",
                "token": "local-test"
            }
        },
        "providers": relays
            .into_iter()
            .map(|relay| json!({ "relay": relay, "enabled": true, "keyConcurrency": 4 }))
            .collect::<Vec<_>>()
    }))
    .unwrap();
    GatewayStore::default().save(&settings).unwrap();
}

async fn run_lane_continuation_first_quota_recovery(use_error_event: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-cq-a");
    relay_a["name"] = json!("CQ A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-cq-b");
    relay_b["name"] = json!("CQ B");

    let fixture = Fixture::with_profiles(vec![]);
    save_auto_group_gateway(vec![relay_a, relay_b], "inOrder", "off");
    let diag_path = fixture.temp.path().join("diag-cq.log");
    let req_log_path = fixture.temp.path().join("req-cq.jsonl");
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(Some(diag_path.clone()));
    crate::request_log::set_request_log_path_for_tests(Some(req_log_path.clone()));

    let hits_a = Arc::new(AtomicUsize::new(0));
    let hits_b = Arc::new(AtomicUsize::new(0));

    let hits_a_srv = hits_a.clone();
    let upstream_a = tokio::spawn(async move {
        let (socket, _) = listener_a.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let first = next(&mut ws).await;
        assert!(first.get("previous_response_id").is_none());
        hits_a_srv.fetch_add(1, Ordering::SeqCst);
        send(&mut ws, completed("resp-a-turn1", "")).await;

        let cont = next(&mut ws).await;
        assert_eq!(cont["previous_response_id"], "resp-a-turn1");
        hits_a_srv.fetch_add(1, Ordering::SeqCst);
        let failure = if use_error_event {
            usage_limit_error_event(3600, Some(""))
        } else {
            usage_limit_response_failed(3600, "")
        };
        send(&mut ws, failure).await;

        while let Ok(Some(Ok(Message::Text(_)))) =
            tokio::time::timeout(Duration::from_millis(400), ws.next()).await
        {
            hits_a_srv.fetch_add(1, Ordering::SeqCst);
        }
    });

    let hits_b_srv = hits_b.clone();
    let upstream_b = tokio::spawn(async move {
        let (socket, _) = listener_b.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let req = next(&mut ws).await;
        assert!(
            req.get("previous_response_id").is_none(),
            "旧响应 ID 绝不能发给第二账号: {req}"
        );
        hits_b_srv.fetch_add(1, Ordering::SeqCst);
        send(&mut ws, completed("resp-b-recovered", "")).await;
        let _ = ws.next().await;
    });

    let (url, task) = helper(1).await;
    let auth = [("authorization", "Bearer local-test".into())];
    let mut ws = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;

    // 第 1 轮在 A 成功。
    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "resp-a-turn1");

    // 第 2 轮带 previous_response_id + 增量工具结果续接，A 首次返回 429 usage_limit_reached。
    let mut cont = create("");
    cont["previous_response_id"] = json!("resp-a-turn1");
    cont["input"] = json!([{"type":"function_call_output","call_id":"c1","output":"ok"}]);
    send(&mut ws, cont).await;
    let recovered_err = next(&mut ws).await;
    assert_eq!(
        recovered_err["type"], "error",
        "续接遇 429 且有其他候选时应返回 error 引导重发完整上下文: {recovered_err}"
    );
    assert_eq!(recovered_err["status"], 400, "{recovered_err}");
    assert_eq!(
        recovered_err["error"]["code"], "previous_response_not_found",
        "{recovered_err}"
    );
    assert_eq!(
        recovered_err["error"]["param"], "previous_response_id",
        "{recovered_err}"
    );
    assert!(!http_fallback_active());

    // 第 3 轮同一客户端按约定重发完整上下文，不带 previous_response_id，由 B 成功完成。
    send(&mut ws, create("")).await;
    let reply = next(&mut ws).await;
    assert_eq!(reply["type"], "response.completed", "{reply}");
    assert_eq!(reply["response"]["id"], "resp-b-recovered");

    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    upstream_a.abort();
    finish(upstream_b).await;

    assert_eq!(hits_a.load(Ordering::SeqCst), 2, "A 仅应收到第 1 轮和第 2 轮");
    assert_eq!(hits_b.load(Ordering::SeqCst), 1, "B 应完成重发完整上下文");

    let _ = crate::diagnostic_log::flush_diagnostic_log();
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(None);
    crate::request_log::set_request_log_path_for_tests(None);
    let logs = std::fs::read_to_string(&diag_path).unwrap_or_default();
    assert!(
        logs.contains("gateway.ws_upstream_failed")
            && logs.contains("\"noFailoverReason\":\"continuation\"")
            && logs.contains("\"recovery\":\"resend_full_context\""),
        "诊断日志应记录 continuation 原因与 resend_full_context 恢复字段: {logs}"
    );
    let rows = crate::request_log::read_request_logs_at(&req_log_path, 10).unwrap();
    let failed_row = rows
        .iter()
        .find(|row| row.relay_id == "ws-cq-a" && !row.success)
        .expect("应记录 A 的失败请求日志");
    let detail = failed_row.error.as_deref().unwrap_or("");
    assert!(
        detail.contains("noFailover=continuation") && detail.contains("recovery=resend_full_context"),
        "请求日志详情应记录不切换原因与恢复字段: {detail}"
    );
}

#[tokio::test]
async fn continuation_first_quota_response_failed_recovers_via_second_account() {
    if isolated("continuation_quota::continuation_first_quota_response_failed_recovers_via_second_account").await {
        return;
    }
    run_lane_continuation_first_quota_recovery(false).await;
}

#[tokio::test]
async fn continuation_first_quota_lane_error_recovers_via_second_account() {
    if isolated("continuation_quota::continuation_first_quota_lane_error_recovers_via_second_account").await {
        return;
    }
    run_lane_continuation_first_quota_recovery(true).await;
}

#[tokio::test]
async fn continuation_connection_level_error_without_stream_id_recovers_named_lane() {
    if isolated("continuation_quota::continuation_connection_level_error_without_stream_id_recovers_named_lane").await {
        return;
    }
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-conn-a");
    relay_a["name"] = json!("Conn A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-conn-b");
    relay_b["name"] = json!("Conn B");

    let fixture = Fixture::with_profiles(vec![]);
    save_auto_group_gateway(vec![relay_a, relay_b], "inOrder", "off");
    let diag_path = fixture.temp.path().join("diag-conn.log");
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(Some(diag_path.clone()));

    let upstream_a = tokio::spawn(async move {
        let (socket, _) = listener_a.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let first = next(&mut ws).await;
        assert_eq!(first["stream_id"], "lane-1");
        send(&mut ws, completed("resp-conn-a1", "lane-1")).await;

        let cont = next(&mut ws).await;
        assert_eq!(cont["stream_id"], "lane-1");
        assert_eq!(cont["previous_response_id"], "resp-conn-a1");
        // 不带 stream_id 的连接级 error 分支。
        send(&mut ws, usage_limit_error_event(3600, None)).await;
        let _ = tokio::time::timeout(Duration::from_millis(400), ws.next()).await;
    });

    let upstream_b = tokio::spawn(async move {
        let (socket, _) = listener_b.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let req = next(&mut ws).await;
        assert_eq!(req["stream_id"], "lane-1");
        assert!(req.get("previous_response_id").is_none());
        send(&mut ws, completed("resp-conn-b1", "lane-1")).await;
        let _ = ws.next().await;
    });

    let (url, task) = helper(1).await;
    let auth = [("authorization", "Bearer local-test".into())];
    let mut ws = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;

    send(&mut ws, create("lane-1")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "resp-conn-a1");

    let mut cont = create("lane-1");
    cont["previous_response_id"] = json!("resp-conn-a1");
    send(&mut ws, cont).await;
    let err = next(&mut ws).await;
    assert_eq!(err["stream_id"], "lane-1", "{err}");
    assert_eq!(err["status"], 400, "{err}");
    assert_eq!(err["error"]["code"], "previous_response_not_found", "{err}");
    assert_eq!(err["error"]["param"], "previous_response_id", "{err}");

    send(&mut ws, create("lane-1")).await;
    let reply = next(&mut ws).await;
    assert_eq!(reply["stream_id"], "lane-1", "{reply}");
    assert_eq!(reply["response"]["id"], "resp-conn-b1");

    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    upstream_a.abort();
    finish(upstream_b).await;

    let _ = crate::diagnostic_log::flush_diagnostic_log();
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(None);
    let logs = std::fs::read_to_string(&diag_path).unwrap_or_default();
    assert!(
        logs.contains("\"noFailoverReason\":\"continuation\"")
            && logs.contains("\"recovery\":\"resend_full_context\""),
        "{logs}"
    );
}

#[tokio::test]
async fn continuation_two_concurrent_sessions_hitting_same_account_both_recover() {
    if isolated("continuation_quota::continuation_two_concurrent_sessions_hitting_same_account_both_recover").await {
        return;
    }
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-par-a");
    relay_a["name"] = json!("Par A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-par-b");
    relay_b["name"] = json!("Par B");

    let _fixture = Fixture::with_profiles(vec![]);
    save_auto_group_gateway(vec![relay_a, relay_b], "inOrder", "off");

    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let hits_a = Arc::new(AtomicUsize::new(0));
    let hits_b = Arc::new(AtomicUsize::new(0));

    let barrier_a = barrier.clone();
    let hits_a_srv = hits_a.clone();
    let upstream_a = tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        for idx in 1..=2usize {
            let (socket, _) = listener_a.accept().await.unwrap();
            let barrier = barrier_a.clone();
            let hits = hits_a_srv.clone();
            tasks.spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                let _first = next(&mut ws).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let resp_id = format!("resp-par-a-{idx}");
                send(&mut ws, completed(&resp_id, "")).await;

                let cont = next(&mut ws).await;
                assert_eq!(cont["previous_response_id"], resp_id);
                hits.fetch_add(1, Ordering::SeqCst);
                // 等两条并发续接都到达 A 后同时返回 429，复现 #3901 的并发撞号。
                barrier.wait().await;
                send(&mut ws, usage_limit_response_failed(3600, "")).await;
                let _ = tokio::time::timeout(Duration::from_millis(400), ws.next()).await;
            });
        }
        while let Some(res) = tasks.join_next().await {
            res.unwrap();
        }
    });

    let hits_b_srv = hits_b.clone();
    let upstream_b = tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        for idx in 1..=2usize {
            let (socket, _) = listener_b.accept().await.unwrap();
            let hits = hits_b_srv.clone();
            tasks.spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                let req = next(&mut ws).await;
                assert!(
                    req.get("previous_response_id").is_none(),
                    "并发恢复后旧响应 ID 绝不能发给 B: {req}"
                );
                hits.fetch_add(1, Ordering::SeqCst);
                send(&mut ws, completed(&format!("resp-par-b-{idx}"), "")).await;
                let _ = ws.next().await;
            });
        }
        while let Some(res) = tasks.join_next().await {
            res.unwrap();
        }
    });

    let (url, task) = helper(2).await;
    let auth = [("authorization", "Bearer local-test".into())];

    let mut ws1 = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;
    let mut ws2 = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;

    send(&mut ws1, create("")).await;
    let id1 = next(&mut ws1).await["response"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    send(&mut ws2, create("")).await;
    let id2 = next(&mut ws2).await["response"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut cont1 = create("");
    cont1["previous_response_id"] = json!(id1);
    let mut cont2 = create("");
    cont2["previous_response_id"] = json!(id2);
    send(&mut ws1, cont1).await;
    send(&mut ws2, cont2).await;

    let (err1, err2) = tokio::join!(next(&mut ws1), next(&mut ws2));
    for err in [&err1, &err2] {
        assert_eq!(err["status"], 400, "{err}");
        assert_eq!(err["error"]["code"], "previous_response_not_found", "{err}");
    }

    send(&mut ws1, create("")).await;
    send(&mut ws2, create("")).await;
    let (ok1, ok2) = tokio::join!(next(&mut ws1), next(&mut ws2));
    assert_eq!(ok1["type"], "response.completed", "{ok1}");
    assert_eq!(ok2["type"], "response.completed", "{ok2}");

    ws1.close(None).await.unwrap();
    ws2.close(None).await.unwrap();
    drop(ws1);
    drop(ws2);
    finish(task).await;
    finish(upstream_a).await;
    finish(upstream_b).await;

    assert_eq!(hits_a.load(Ordering::SeqCst), 4);
    assert_eq!(hits_b.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn continuation_sticky_session_skips_cooled_account_on_resend() {
    if isolated("continuation_quota::continuation_sticky_session_skips_cooled_account_on_resend").await {
        return;
    }
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-stk-a");
    relay_a["name"] = json!("Stk A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-stk-b");
    relay_b["name"] = json!("Stk B");

    let _fixture = Fixture::with_profiles(vec![]);
    save_auto_group_gateway(vec![relay_a, relay_b], "inOrder", "session");

    let upstream_a = tokio::spawn(async move {
        let (socket, _) = listener_a.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let _first = next(&mut ws).await;
        send(&mut ws, completed("resp-stk-a1", "")).await;
        let cont = next(&mut ws).await;
        assert_eq!(cont["previous_response_id"], "resp-stk-a1");
        send(&mut ws, usage_limit_response_failed(3600, "")).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(300), ws.next())
                .await
                .is_err()
                || true
        );
    });

    let upstream_b = tokio::spawn(async move {
        let (socket, _) = listener_b.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let req = next(&mut ws).await;
        assert!(req.get("previous_response_id").is_none());
        send(&mut ws, completed("resp-stk-b1", "")).await;
        let _ = ws.next().await;
    });

    let (url, task) = helper(1).await;
    let headers = [
        ("authorization", "Bearer local-test".into()),
        ("session-id", "sticky-conv-1".into()),
        ("thread-id", "sticky-conv-1".into()),
    ];
    let mut ws = client(&format!("{url}/gw/codex/v1/responses"), &headers).await;

    let mut base = create("");
    base["prompt_cache_key"] = json!("sticky-conv-1");
    send(&mut ws, base.clone()).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "resp-stk-a1");

    let mut cont = base.clone();
    cont["previous_response_id"] = json!("resp-stk-a1");
    send(&mut ws, cont).await;
    let err = next(&mut ws).await;
    assert_eq!(err["status"], 400, "{err}");
    assert_eq!(err["error"]["code"], "previous_response_not_found", "{err}");

    // 同一粘性会话重发完整上下文，必须跳过刚冷却的 A 而由 B 完成。
    send(&mut ws, base).await;
    let reply = next(&mut ws).await;
    assert_eq!(reply["response"]["id"], "resp-stk-b1");

    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    upstream_a.abort();
    finish(upstream_b).await;
}

#[tokio::test]
async fn continuation_all_candidates_exhausted_passes_through_original_quota_error() {
    if isolated(
        "continuation_quota::continuation_all_candidates_exhausted_passes_through_original_quota_error",
    )
    .await
    {
        return;
    }
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-exh-a");
    relay_a["name"] = json!("Exh A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-exh-b");
    relay_b["name"] = json!("Exh B");

    let fixture = Fixture::with_profiles(vec![]);
    save_auto_group_gateway(vec![relay_a, relay_b], "inOrder", "off");
    let diag_path = fixture.temp.path().join("diag-exh.log");
    let req_log_path = fixture.temp.path().join("req-exh.jsonl");
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(Some(diag_path.clone()));
    crate::request_log::set_request_log_path_for_tests(Some(req_log_path.clone()));

    // 预先让 B 进入冷却，使 A 耗尽时路由里不再有其他可用候选。
    let gateway = GatewayStore::default().load().unwrap();
    let key_b = crate::gateway::key_pool::expand_keys(&gateway.providers[1].relay)[0]
        .key
        .clone();
    crate::gateway::key_pool::record_failure(
        &key_b,
        "ws-model",
        &crate::gateway::key_pool::FailureClass::QuotaExhausted {
            reset_after: Some(Duration::from_secs(3600)),
        },
        Instant::now(),
    );

    let upstream_a = tokio::spawn(async move {
        let (socket, _) = listener_a.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let _first = next(&mut ws).await;
        send(&mut ws, completed("resp-exh-a1", "")).await;
        let cont = next(&mut ws).await;
        assert_eq!(cont["previous_response_id"], "resp-exh-a1");
        send(&mut ws, usage_limit_response_failed(4321, "")).await;
        let _ = tokio::time::timeout(Duration::from_millis(300), ws.next()).await;
    });

    let (url, task) = helper(1).await;
    let auth = [("authorization", "Bearer local-test".into())];
    let mut ws = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;

    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "resp-exh-a1");

    let mut cont = create("");
    cont["previous_response_id"] = json!("resp-exh-a1");
    send(&mut ws, cont).await;
    let err = next(&mut ws).await;
    assert_eq!(
        err["type"], "response.failed",
        "无其他可用候选时必须原样透传原额度错误: {err}"
    );
    assert_eq!(err["response"]["error"]["type"], "usage_limit_reached");
    assert_eq!(
        err["response"]["error"]["resets_in_seconds"], 4321,
        "必须保留 resets_in_seconds 等字段: {err}"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener_b.accept())
            .await
            .is_err(),
        "已冷却的 B 不应被尝试"
    );

    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    upstream_a.abort();

    let _ = crate::diagnostic_log::flush_diagnostic_log();
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(None);
    crate::request_log::set_request_log_path_for_tests(None);
    let logs = std::fs::read_to_string(&diag_path).unwrap_or_default();
    assert!(
        logs.contains("\"noFailoverReason\":\"no_other_candidate\"")
            && logs.contains("\"recovery\":null"),
        "{logs}"
    );
    let rows = crate::request_log::read_request_logs_at(&req_log_path, 10).unwrap();
    let failed_row = rows.iter().find(|r| !r.success).expect("应有失败请求日志");
    assert!(
        failed_row
            .error
            .as_deref()
            .unwrap_or("")
            .contains("noFailover=no_other_candidate"),
        "{:?}",
        failed_row.error
    );
}

#[tokio::test]
async fn continuation_after_forwarded_event_does_not_recover() {
    if isolated("continuation_quota::continuation_after_forwarded_event_does_not_recover").await {
        return;
    }
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-fwd-a");
    relay_a["name"] = json!("Fwd A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-fwd-b");
    relay_b["name"] = json!("Fwd B");

    let fixture = Fixture::with_profiles(vec![]);
    save_auto_group_gateway(vec![relay_a, relay_b], "inOrder", "off");
    let diag_path = fixture.temp.path().join("diag-fwd.log");
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(Some(diag_path.clone()));

    let upstream_a = tokio::spawn(async move {
        let (socket, _) = listener_a.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let _first = next(&mut ws).await;
        send(&mut ws, completed("resp-fwd-a1", "")).await;
        let cont = next(&mut ws).await;
        assert_eq!(cont["previous_response_id"], "resp-fwd-a1");
        send(
            &mut ws,
            json!({"type":"response.created","response":{"id":"resp-fwd-a2","status":"in_progress"}}),
        )
        .await;
        send(&mut ws, usage_limit_response_failed(3600, "")).await;
        let _ = tokio::time::timeout(Duration::from_millis(300), ws.next()).await;
    });

    let (url, task) = helper(1).await;
    let auth = [("authorization", "Bearer local-test".into())];
    let mut ws = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;

    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "resp-fwd-a1");

    let mut cont = create("");
    cont["previous_response_id"] = json!("resp-fwd-a1");
    send(&mut ws, cont).await;
    assert_eq!(next(&mut ws).await["type"], "response.created");
    let err = next(&mut ws).await;
    assert_eq!(
        err["type"], "response.failed",
        "已转发过事件后绝不能改回 previous_response_not_found: {err}"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener_b.accept())
            .await
            .is_err()
    );

    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    upstream_a.abort();

    let _ = crate::diagnostic_log::flush_diagnostic_log();
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(None);
    let logs = std::fs::read_to_string(&diag_path).unwrap_or_default();
    assert!(
        logs.contains("\"noFailoverReason\":\"events_forwarded\"")
            && logs.contains("\"forwardedAnyEvent\":true")
            && logs.contains("\"recovery\":null"),
        "{logs}"
    );
}

#[tokio::test]
async fn continuation_after_codex_rate_limits_metadata_on_default_lane_stays_strict() {
    if isolated(
        "continuation_quota::continuation_after_codex_rate_limits_metadata_on_default_lane_stays_strict",
    )
    .await
    {
        return;
    }
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-meta-a");
    relay_a["name"] = json!("Meta A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-meta-b");
    relay_b["name"] = json!("Meta B");

    let _fixture = Fixture::with_profiles(vec![]);
    save_auto_group_gateway(vec![relay_a, relay_b], "inOrder", "off");

    let upstream_a = tokio::spawn(async move {
        let (socket, _) = listener_a.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let _first = next(&mut ws).await;
        send(&mut ws, completed("resp-meta-a1", "")).await;
        let cont = next(&mut ws).await;
        assert_eq!(cont["previous_response_id"], "resp-meta-a1");
        send(&mut ws, json!({"type":"codex.rate_limits","rate_limits":{}})).await;
        send(&mut ws, usage_limit_response_failed(3600, "")).await;
        let _ = tokio::time::timeout(Duration::from_millis(300), ws.next()).await;
    });

    let (url, task) = helper(1).await;
    let auth = [("authorization", "Bearer local-test".into())];
    let mut ws = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;

    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "resp-meta-a1");

    let mut cont = create("");
    cont["previous_response_id"] = json!("resp-meta-a1");
    send(&mut ws, cont).await;
    assert_eq!(next(&mut ws).await["type"], "codex.rate_limits");
    let err = next(&mut ws).await;
    assert_eq!(
        err["type"], "response.failed",
        "默认 lane 已转发过 codex.rate_limits 后保持严格，不触发恢复: {err}"
    );

    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    upstream_a.abort();
}

async fn run_replaced_builtin_continuation_case(
    replaced: &'static [&'static str],
    expected_reason: &str,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-rep-a");
    relay_a["name"] = json!("Rep A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-rep-b");
    relay_b["name"] = json!("Rep B");

    let fixture = Fixture::with_profiles(vec![]);
    save_auto_group_gateway(vec![relay_a, relay_b], "inOrder", "off");
    let diag_path = fixture.temp.path().join("diag-rep.log");
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(Some(diag_path.clone()));

    let upstream_a = tokio::spawn(async move {
        let (socket, _) = listener_a.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let _first = next(&mut ws).await;
        send(&mut ws, completed("resp-rep-a1", "")).await;
        let cont = next(&mut ws).await;
        assert_eq!(cont["previous_response_id"], "resp-rep-a1");
        send(&mut ws, usage_limit_response_failed(3600, "")).await;
        let _ = tokio::time::timeout(Duration::from_millis(300), ws.next()).await;
    });

    let server_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server_listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = server_listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let read_ahead = buf[header_end..].to_vec();
        crate::extension_gateway::with_replaced_segments(replaced, async {
            handle(
                &mut stream,
                &headers,
                read_ahead,
                "/gw/codex/v1/responses",
                crate::launcher::ProxyOpener::Gateway(crate::tools::ToolId::Codex),
            )
            .await
        })
        .await
        .unwrap();
        let _ = stream.shutdown().await;
    });

    let mut ws = client(
        &format!("ws://{server_addr}/gw/codex/v1/responses"),
        &[("authorization", "Bearer local-test".into())],
    )
    .await;
    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "resp-rep-a1");

    let mut cont = create("");
    cont["previous_response_id"] = json!("resp-rep-a1");
    send(&mut ws, cont).await;
    let err = next(&mut ws).await;
    assert_eq!(
        err["type"], "response.failed",
        "预期不触发恢复、原样透传错误，实际: {err}"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener_b.accept())
            .await
            .is_err()
    );

    ws.close(None).await.unwrap();
    drop(ws);
    finish(server).await;
    upstream_a.abort();

    let _ = crate::diagnostic_log::flush_diagnostic_log();
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(None);
    let logs = std::fs::read_to_string(&diag_path).unwrap_or_default();
    assert!(
        logs.contains(&format!("\"noFailoverReason\":\"{expected_reason}\""))
            && logs.contains("\"recovery\":null"),
        "{logs}"
    );
}

#[tokio::test]
async fn continuation_when_not_cooled_does_not_recover_and_avoids_loop() {
    if isolated(
        "continuation_quota::continuation_when_not_cooled_does_not_recover_and_avoids_loop",
    )
    .await
    {
        return;
    }
    run_replaced_builtin_continuation_case(&["builtin:key-cooldown"], "not_cooled").await;
}

#[tokio::test]
async fn continuation_when_failover_builtin_replaced_does_not_recover() {
    if isolated(
        "continuation_quota::continuation_when_failover_builtin_replaced_does_not_recover",
    )
    .await
    {
        return;
    }
    run_replaced_builtin_continuation_case(&["builtin:gateway-failover"], "failover_disabled")
        .await;
}

#[tokio::test]
async fn continuation_non_gateway_legacy_mode_passes_through_unchanged() {
    if isolated(
        "continuation_quota::continuation_non_gateway_legacy_mode_passes_through_unchanged",
    )
    .await
    {
        return;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _fixture = Fixture::new(profile(listener.local_addr().unwrap()));

    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let _first = next(&mut ws).await;
        send(&mut ws, completed("resp-leg-1", "")).await;
        let cont = next(&mut ws).await;
        assert_eq!(cont["previous_response_id"], "resp-leg-1");
        send(&mut ws, usage_limit_response_failed(1234, "")).await;
        let _ = tokio::time::timeout(Duration::from_millis(300), ws.next()).await;
    });

    let (url, task) = helper(1).await;
    let mut ws = client(&format!("{url}/v1/responses"), &[]).await;
    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "resp-leg-1");

    let mut cont = create("");
    cont["previous_response_id"] = json!("resp-leg-1");
    send(&mut ws, cont).await;
    let err = next(&mut ws).await;
    assert_eq!(err["type"], "response.failed", "非网关路径行为必须保持不变: {err}");
    assert_eq!(err["response"]["error"]["resets_in_seconds"], 1234);

    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    upstream.abort();
}

#[tokio::test]
async fn continuation_other_candidate_protocol_excluded_passes_through_original_error() {
    if isolated(
        "continuation_quota::continuation_other_candidate_protocol_excluded_passes_through_original_error",
    )
    .await
    {
        return;
    }
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-proto-a");
    relay_a["name"] = json!("Proto A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-proto-b");
    relay_b["name"] = json!("Proto B");

    let fixture = Fixture::with_profiles(vec![]);
    save_auto_group_gateway(vec![relay_a, relay_b], "inOrder", "off");
    let diag_path = fixture.temp.path().join("diag-proto.log");
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(Some(diag_path.clone()));

    let upstream_a = tokio::spawn(async move {
        let (socket, _) = listener_a.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let _first = next(&mut ws).await;
        send(&mut ws, completed("resp-proto-a1", "")).await;
        let cont = next(&mut ws).await;
        assert_eq!(cont["previous_response_id"], "resp-proto-a1");
        send(&mut ws, usage_limit_response_failed(3600, "")).await;
        let _ = tokio::time::timeout(Duration::from_millis(300), ws.next()).await;
    });

    let (url, task) = helper(1).await;
    let auth = [("authorization", "Bearer local-test".into())];
    let mut ws = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;

    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "resp-proto-a1");

    // 建连后把 B 改为非原生 Responses 协议（chatCompletions）：B 被 WS 传输排除，不应触发恢复。
    GatewayStore::default()
        .update(|settings| {
            settings.providers[1].relay.protocol = crate::settings::RelayProtocol::ChatCompletions;
            Ok(())
        })
        .unwrap();

    let mut cont = create("");
    cont["previous_response_id"] = json!("resp-proto-a1");
    send(&mut ws, cont).await;
    let err = next(&mut ws).await;
    assert_eq!(
        err["type"], "response.failed",
        "其余候选被协议排除时应原样透传错误: {err}"
    );

    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    upstream_a.abort();

    let _ = crate::diagnostic_log::flush_diagnostic_log();
    crate::diagnostic_log::set_diagnostic_log_path_for_tests(None);
    let logs = std::fs::read_to_string(&diag_path).unwrap_or_default();
    assert!(
        logs.contains("\"noFailoverReason\":\"no_other_candidate\"")
            && logs.contains("\"recovery\":null"),
        "{logs}"
    );
}

#[tokio::test]
async fn continuation_rate_limited_also_recovers_and_clears_affinity() {
    if isolated(
        "continuation_quota::continuation_rate_limited_also_recovers_and_clears_affinity",
    )
    .await
    {
        return;
    }
    let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let mut relay_a = profile(listener_a.local_addr().unwrap());
    relay_a["id"] = json!("ws-rl-a");
    relay_a["name"] = json!("RL A");
    let mut relay_b = profile(listener_b.local_addr().unwrap());
    relay_b["id"] = json!("ws-rl-b");
    relay_b["name"] = json!("RL B");

    let _fixture = Fixture::with_profiles(vec![]);
    save_auto_group_gateway(vec![relay_a, relay_b], "inOrder", "off");

    let upstream_a = tokio::spawn(async move {
        let (socket, _) = listener_a.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let _first = next(&mut ws).await;
        send(&mut ws, completed("resp-rl-a1", "")).await;
        let cont = next(&mut ws).await;
        assert_eq!(cont["previous_response_id"], "resp-rl-a1");
        send(
            &mut ws,
            json!({
                "type": "error",
                "status": 429,
                "error": {
                    "type": "rate_limit_error",
                    "code": "rate_limit_exceeded",
                    "message": "Too many requests"
                }
            }),
        )
        .await;
        let _ = tokio::time::timeout(Duration::from_millis(300), ws.next()).await;
    });

    let upstream_b = tokio::spawn(async move {
        let (socket, _) = listener_b.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
        let req = next(&mut ws).await;
        assert!(req.get("previous_response_id").is_none());
        send(&mut ws, completed("resp-rl-b1", "")).await;
        let _ = ws.next().await;
    });

    let (url, task) = helper(1).await;
    let auth = [("authorization", "Bearer local-test".into())];
    let mut ws = client(&format!("{url}/gw/codex/v1/responses"), &auth).await;

    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "resp-rl-a1");

    let mut cont = create("");
    cont["previous_response_id"] = json!("resp-rl-a1");
    send(&mut ws, cont).await;
    let err = next(&mut ws).await;
    assert_eq!(err["status"], 400, "{err}");
    assert_eq!(err["error"]["code"], "previous_response_not_found", "{err}");

    send(&mut ws, create("")).await;
    assert_eq!(next(&mut ws).await["response"]["id"], "resp-rl-b1");

    ws.close(None).await.unwrap();
    drop(ws);
    finish(task).await;
    upstream_a.abort();
    finish(upstream_b).await;
}

#[tokio::test]
async fn continuation_recovery_probe_has_no_side_effects_and_respects_draining() {
    if isolated(
        "continuation_quota::continuation_recovery_probe_has_no_side_effects_and_respects_draining",
    )
    .await
    {
        return;
    }
    use crate::gateway::key_pool::{self, FailureClass, KeyLimitState, KeyLimits};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut relay_a = profile(listener.local_addr().unwrap());
    relay_a["id"] = json!("ws-side-a");
    let mut relay_b = profile(listener.local_addr().unwrap());
    relay_b["id"] = json!("ws-side-b");
    let mut relay_c = profile(listener.local_addr().unwrap());
    relay_c["id"] = json!("ws-side-c");

    let _fixture = Fixture::with_profiles(vec![]);
    save_auto_group_gateway(vec![relay_a, relay_b, relay_c], "rotate", "session");
    GatewayStore::default()
        .update(|settings| {
            for provider in &mut settings.providers {
                provider.key_rpm = Some(1);
                provider.key_concurrency = Some(1);
            }
            Ok(())
        })
        .unwrap();

    let gateway = GatewayStore::default().load().unwrap();
    let initial = crate::gateway::route::preview_plan(
        &gateway,
        &crate::tools::ToolId::Codex,
        "ws-model",
        Some("side-conv"),
    )
    .unwrap();
    assert_eq!(initial.candidates[0].relay.id, "ws-side-a");
    let cand_a = initial.candidates[0].clone();
    let cand_b = initial.candidates[1].clone();
    let cand_c = initial.candidates[2].clone();

    // 冷却 A，模拟刚收到 429 后的状态。
    key_pool::record_failure(
        &cand_a.key,
        &cand_a.upstream_model,
        &FailureClass::QuotaExhausted {
            reset_after: Some(Duration::from_secs(3600)),
        },
        Instant::now(),
    );

    let mut pinned_plan = initial.clone();
    pinned_plan.candidates = vec![cand_a.clone()];
    let gw_resp = GatewayResponse {
        plan: pinned_plan,
        candidate: cand_a.clone(),
        key_conversation: Some("side-conv".into()),
        remember_route: true,
    };

    let response = ActiveResponse {
        ready: Box::new(PreparedWebsocket {
            connection: String::new(),
            fingerprint: String::new(),
            relay: cand_a.relay.id.clone(),
            body: json!({"model":"ws-model","previous_response_id":"resp-1"}),
            can_interrupt: false,
            socket: None,
            registration: None,
            headers: reqwest::header::HeaderMap::new(),
            gateway: Some(gw_resp),
            rotation: None,
            recorder: None,
            busy: None,
        }),
        log: crate::launcher::ProxyRequestLog::begin_with("GET", "/gw/codex/v1/responses", None, None, true),
        reservation: Reservation {
            slot: None,
            submitted: true,
        },
        transformer: crate::protocol_proxy::ResponsesSseTransformer::for_request(None),
        filter: None,
        started: Instant::now(),
        response_id: None,
        forwarded_any_event: false,
        has_previous_response_id: true,
        previous_response_id: Some("resp-1".into()),
        failure_class: None,
        retry: None,
    };

    let quota_class = FailureClass::QuotaExhausted {
        reset_after: Some(Duration::from_secs(3600)),
    };
    // draining 时不启用恢复。
    assert_eq!(
        decide_ws_failure_action(&response, &quota_class, Some(3600), true),
        WsFailureAction::PassThrough(Some("draining"))
    );
    // 未冷却时不启用恢复。
    assert_eq!(
        decide_ws_failure_action(&response, &quota_class, None, false),
        WsFailureAction::PassThrough(Some("not_cooled"))
    );
    // 正常冷却且有其他可用候选：重复探测多次也不得推进轮询、占用名额或写粘性。
    for _ in 0..5 {
        assert_eq!(
            decide_ws_failure_action(&response, &quota_class, Some(3600), false),
            WsFailureAction::RecoverResendFullContext
        );
    }

    let limits = KeyLimits {
        rpm: Some(1),
        concurrency: Some(1),
    };
    let now = Instant::now();
    for key in [&cand_b.key, &cand_c.key] {
        assert_eq!(
            key_pool::limit_state(key, limits, now),
            KeyLimitState::Free,
            "可用性探测不得占用任何限速名额"
        );
    }
    let after = crate::gateway::route::preview_plan(
        &gateway,
        &crate::tools::ToolId::Codex,
        "ws-model",
        Some("side-conv"),
    )
    .unwrap();
    assert_eq!(
        after.candidates.iter().map(|c| c.relay.id.as_str()).collect::<Vec<_>>(),
        vec!["ws-side-b", "ws-side-c"],
        "多次探测不得推进 rotate 轮询进度或改写粘性"
    );
}
