//! 直连开轮与微信送达分别落盘。恢复只读取原轮次，绝不再次派发用户输入。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

use super::app_server::{
    AppServerConfig, AppServerTurnResult, CodexAppServer, TurnFailed, agent_text,
};
use super::session_store::{ConnectSessionStore, ConnectState, DirectProgress};
use super::weixin::{MAX_REPLY_CHARS, WeixinClient};
use super::{
    WeixinConnectConfig, append_reply_footer, is_allowed_peer, outbound, wait_for_stop,
    weixin_failure_reply,
};

impl DirectProgress {
    pub(super) fn reply(remaining: String) -> Self {
        Self::Reply {
            remaining,
            client_id: Uuid::new_v4().to_string(),
        }
    }
}

pub(super) fn final_reply(
    result: &AppServerTurnResult,
    work_dir: &std::path::Path,
    warnings: &[String],
) -> String {
    let reply = if result.reply.trim().is_empty() {
        "Codex 已完成处理，但没有返回文字内容。"
    } else {
        result.reply.trim()
    };
    let reply = if warnings.is_empty() {
        reply.to_owned()
    } else {
        format!("微信附件接收提示：\n{}\n\n{reply}", warnings.join("\n"))
    };
    append_reply_footer(&reply, result, work_dir)
}

fn completed_turn(thread: &Value, thread_id: &str, turn_id: &str) -> anyhow::Result<String> {
    ensure!(thread["id"] == thread_id, "核对时读取到其他会话");
    let turn = thread["turns"]
        .as_array()
        .and_then(|turns| turns.iter().find(|turn| turn["id"] == turn_id))
        .context("原会话中尚未找到这轮请求")?;
    match turn["status"].as_str() {
        Some("completed") => {}
        Some("interrupted" | "failed") => return Err(TurnFailed::completed(turn).into()),
        _ => anyhow::bail!("这轮请求尚未确认完成"),
    }
    let mut parts = Vec::new();
    for item in turn["items"].as_array().into_iter().flatten() {
        if let Some(text) = agent_text(item)
            && !parts.contains(&text)
        {
            parts.push(text);
        }
    }
    Ok(parts.join("\n\n"))
}

async fn recover_reply(
    config: &AppServerConfig,
    progress: &DirectProgress,
) -> anyhow::Result<String> {
    let DirectProgress::Dispatched {
        thread_id,
        turn_id,
        model,
        work_dir,
        warnings,
    } = progress
    else {
        anyhow::bail!("缺少待核对的轮次");
    };
    let turn_id = turn_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .context("未取得轮次编号")?;
    let mut server = CodexAppServer::start(config.clone()).await?;
    let response = server
        .api_request(
            "thread/read",
            json!({
                "threadId": thread_id, "includeTurns": true,
            }),
        )
        .await;
    server.close().await;
    let reply = completed_turn(&response?["thread"], thread_id, turn_id)?;
    let result = AppServerTurnResult {
        reply,
        model: model.clone(),
        ..Default::default()
    };
    Ok(final_reply(&result, work_dir, warnings))
}

/// 开轮回执丢失时没有足够的信息认领任意一条历史回复。向原联系人说明，保留原线程供核对。
pub(super) async fn reconcile(
    config: &AppServerConfig,
    state: &mut ConnectState,
    store: &ConnectSessionStore,
    key: &str,
) -> anyhow::Result<()> {
    let pending = state
        .pending_direct
        .get_mut(key)
        .context("找不到待核对的微信请求")?;
    if matches!(pending.progress, DirectProgress::Dispatched { .. }) {
        let reply = match recover_reply(config, &pending.progress).await {
            Ok(reply) => reply,
            Err(error) if error.is::<TurnFailed>() => weixin_failure_reply(&error.to_string()),
            Err(_) => {
                "上次连接中断，Codex 请求可能已执行。请在原会话中核对结果，确认后再决定是否重试。"
                    .to_string()
            }
        };
        pending.progress = DirectProgress::reply(reply);
        store.save(state)?;
    }
    Ok(())
}

pub(super) async fn deliver(
    client: &WeixinClient,
    state: &mut ConnectState,
    store: &ConnectSessionStore,
    key: &str,
    stop: &AtomicBool,
    outbound: &outbound::OutboundPolicy,
    config: &mut WeixinConnectConfig,
) -> anyhow::Result<()> {
    loop {
        ensure!(!stop.load(Ordering::SeqCst), "微信连接已停止");
        outbound.refresh_contacts(config)?;
        let pending = state
            .pending_direct
            .get_mut(key)
            .context("找不到待发送的微信回复")?;
        if !is_allowed_peer(&config.allow_from, &config.linked_user_id, &pending.peer_id) {
            state.pending_direct.remove(key);
            state.mark_batch_processed(key);
            store.save(state)?;
            anyhow::bail!("该联系人已移出允许名单，已取消待发回复");
        }
        let DirectProgress::Reply {
            remaining,
            client_id,
        } = &mut pending.progress
        else {
            anyhow::bail!("正在核对微信直连轮次");
        };
        let end = remaining
            .char_indices()
            .nth(MAX_REPLY_CHARS)
            .map_or(remaining.len(), |(index, _)| index);
        {
            let send = client.send_text(
                &pending.peer_id,
                &remaining[..end],
                &pending.context_token,
                client_id,
            );
            tokio::pin!(send);
            // 停止时给已经发出的这一段短暂的确认窗口。未收到回执时保留原 client_id。
            tokio::select! {
                biased;
                result = &mut send => result?,
                _ = wait_for_stop(stop) => {
                    tokio::time::timeout(Duration::from_secs(2), send).await
                        .context("微信回复等待确认，重启连接后继续")??;
                }
            }
        }
        if end == remaining.len() {
            state.pending_direct.remove(key);
            state.mark_batch_processed(key);
            return store.save(state);
        }
        remaining.drain(..end);
        *client_id = Uuid::new_v4().to_string();
        store.save(state)?;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::{
        WeixinCodexPath, run_weixin_connect_with_store, session_store::PendingDirect,
        weixin::WeixinMessage,
    };
    use std::sync::{Arc, Mutex};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::path};

    #[test]
    fn recovery_reads_only_the_exact_completed_turn() {
        let thread = json!({"id": "bound", "turns": [
            {"id":"old", "status":"completed", "items":[{"type":"agentMessage","text":"old reply"}]},
            {"id":"current", "status":"completed", "items":[{"type":"agentMessage","text":"current reply"}]},
            {"id":"pending", "status":"inProgress", "items":[{"type":"agentMessage","text":"partial"}]},
            {"id":"failed", "status":"failed", "error":{"message":"fixture failure"}},
        ]});
        assert_eq!(
            completed_turn(&thread, "bound", "current").unwrap(),
            "current reply"
        );
        let error = completed_turn(&thread, "bound", "failed").unwrap_err();
        assert!(error.is::<TurnFailed>());
        assert!(error.to_string().contains("fixture failure"));
        for (thread_id, turn_id) in [
            ("other", "current"),
            ("bound", "missing"),
            ("bound", "pending"),
        ] {
            assert!(completed_turn(&thread, thread_id, turn_id).is_err());
        }
    }

    #[tokio::test]
    async fn restart_sends_only_unconfirmed_suffix_and_skips_replayed_input() {
        let root = tempfile::tempdir().unwrap();
        let store = ConnectSessionStore::new(root.path().join("state.json"));
        let api = MockServer::start().await;
        let stop = Arc::new(AtomicBool::new(false));
        let sends = Arc::new(Mutex::new(Vec::new()));
        let sent = sends.clone();
        Mock::given(path("/ilink/bot/sendmessage"))
            .respond_with(move |request: &Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let mut entries = sent.lock().unwrap();
                entries.push(body["msg"].clone());
                let code = if entries.len() == 2 { -1 } else { 0 };
                ResponseTemplate::new(200).set_body_json(json!({"ret": code}))
            })
            .mount(&api)
            .await;
        let raw = json!({
            "from_user_id":"peer", "message_id":42, "message_type":1, "message_state":2,
            "item_list":[{"type":1, "text_item":{"text":"synthetic request"}}],
            "context_token":"fixture",
        });
        let key = serde_json::from_value::<WeixinMessage>(raw.clone())
            .unwrap()
            .dedup_key();
        let finish = stop.clone();
        Mock::given(path("/ilink/bot/getupdates"))
            .respond_with(move |request: &Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                if body["get_updates_buf"] == "after" {
                    finish.store(true, Ordering::SeqCst);
                }
                ResponseTemplate::new(200)
                    .set_body_json(json!({"msgs":[raw], "get_updates_buf":"after"}))
            })
            .mount(&api)
            .await;
        let mut config = WeixinConnectConfig {
            base_url: api.uri(),
            account_id: "recovery".into(),
            token: "fixture".into(),
            allow_from: "peer".into(),
            default_mode: "direct".into(),
            work_dir: root.path().display().to_string(),
            codex_path: root.path().join("must-not-spawn").display().to_string(),
            ..Default::default()
        };
        let client = WeixinClient::new(&config.base_url, &config.token, "").unwrap();
        let outbound = outbound::OutboundPolicy::new(false, "peer", "");
        let mut state = ConnectState::default();
        let first = "段".repeat(MAX_REPLY_CHARS);
        state.pending_direct.insert(
            key.clone(),
            PendingDirect {
                peer_id: "peer".into(),
                context_token: "fixture".into(),
                progress: DirectProgress::reply(format!("{first}尾段")),
            },
        );
        store.save(&state).unwrap();
        assert!(
            deliver(
                &client,
                &mut state,
                &store,
                &key,
                &stop,
                &outbound,
                &mut config
            )
            .await
            .is_err()
        );
        let saved = store.load().unwrap();
        assert!(!saved.is_processed(&key));
        assert!(matches!(&saved.pending_direct[&key].progress,
            DirectProgress::Reply { remaining, .. } if remaining == "尾段"));
        let status = crate::connect::SharedWeixinConnectStatus::default();
        let cli = WeixinCodexPath::new(&config.codex_path);
        tokio::time::timeout(
            Duration::from_secs(30),
            run_weixin_connect_with_store(
                config,
                stop,
                status.clone(),
                cli,
                outbound,
                store.clone(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let saved = store.load().unwrap();
        assert_eq!(saved.get_updates_buf, "after");
        assert!(saved.is_processed(&key));
        assert!(saved.pending_direct.is_empty());
        assert_eq!(status.lock().unwrap().failed_messages, 0);
        let entries = sends.lock().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["item_list"][0]["text_item"]["text"], first);
        assert_eq!(entries[1]["item_list"][0]["text_item"]["text"], "尾段");
        assert_eq!(entries[1], entries[2]);
    }
}
