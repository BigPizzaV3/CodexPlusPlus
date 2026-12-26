//! 新版桌面把会话管理器放在宿主进程。通过 Codex++ 已注入的本机页面请求固定动作，
//! 由管理器使用自己的 app-server 连接。外部设备不能指定调试端口、主机、脚本或 RPC 方法。
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, ensure};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::follower::{VIEW_TURN_LIMIT, build_view, history_turn};

pub(super) struct Desktop(String);

impl Desktop {
    pub async fn locate(port: u16) -> Option<Self> {
        if port == 0 { return None; }
        let targets = tokio::time::timeout(Duration::from_secs(2), crate::cdp::list_targets(port)).await.ok()?.ok()?;
        let target = crate::cdp::pick_injectable_codex_page_target(&targets).ok()?;
        let url = target.web_socket_debugger_url?;
        crate::cdp::validate_cdp_websocket_url(&url, port).ok()?;
        Some(Self(url))
    }

    /// None 只表示页面明确没有接手。超时、异常、协议错误一律返回 Err，禁止重复派发。
    pub async fn call(&self, action: &'static str, params: Value) -> anyhow::Result<Option<Value>> {
        let payload = serde_json::to_string(&params.to_string())?;
        let expression = format!(r#"(async () => {{
            const call = window.__codexPlusRemoteSession;
            if (typeof call !== 'function') return JSON.stringify({{unavailable:true}});
            return JSON.stringify(await call({action:?}, JSON.parse({payload})));
        }})()"#);
        let response = crate::bridge::evaluate_script_with_timeout(&self.0, &expression, Duration::from_secs(30)).await
            .map_err(|error| match error.downcast_ref::<crate::bridge::RuntimeEvaluateException>() {
                Some(exception) => anyhow::anyhow!("桌面会话：{}", exception.summary().chars().take(320).collect::<String>()),
                None => anyhow::anyhow!("桌面会话操作 {action} 未确认，请刷新检查，未自动重发"),
            })?;
        decode(&response)
    }

    pub async fn state(&self, id: &str) -> anyhow::Result<Option<Value>> {
        self.call("view", json!({"threadId":id,"limit":VIEW_TURN_LIMIT})).await
    }

    pub async fn earlier(&self, id: &str, before: &str, cursor: Option<&str>) -> anyhow::Result<Option<Value>> {
        let Some(page) = self.call("view", json!({"threadId":id,"before":before,"cursor":cursor,"limit":VIEW_TURN_LIMIT})).await? else { return Ok(None) };
        let turns = page["turns"].as_array().context("桌面历史页缺少轮次")?;
        let mut result = json!({"truncatedTurns":page["truncatedTurns"],"turns":turns.iter().map(history_turn).collect::<Vec<_>>()});
        copy_earlier_cursor(&page, &mut result);
        Ok(Some(result))
    }
}

/// 只允许绑定到本机管理器记录的 Codex 桌面端。无需启用远控、配对设备或监听 HTTP。
/// 会话和实际请求编号留在页面内，管理器拿到的只是可展示字段和短期编号。
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ComputerUseRequest {
    id: String,
    app: String,
    pub bundle_id: String,
    // 旧版注入没有此字段，必须按手动处理。
    #[serde(default)]
    pub auto_eligible: bool,
    title: String,
    warning: String,
    high_risk: bool,
    can_always: bool,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComputerUseDecision {
    Decline,
    Session,
    Always,
}

async fn approval_desktop() -> Option<Desktop> {
    let port = crate::status::StatusStore::default().load_latest().ok().flatten()?.debug_port?;
    Desktop::locate(port).await
}

pub async fn pending_computer_use() -> anyhow::Result<Option<Vec<ComputerUseRequest>>> {
    let Some(desktop) = approval_desktop().await else { return Ok(None) };
    pending_from(&desktop).await
}

pub async fn pending_computer_use_at(port: u16) -> anyhow::Result<Option<Vec<ComputerUseRequest>>> {
    let Some(desktop) = Desktop::locate(port).await else { return Ok(None) };
    pending_from(&desktop).await
}

async fn pending_from(desktop: &Desktop) -> anyhow::Result<Option<Vec<ComputerUseRequest>>> {
    let response = tokio::time::timeout(Duration::from_secs(6), desktop.call("cuPending", json!({}))).await??;
    Ok(response.map(serde_json::from_value).transpose()?)
}

/// 后台只允许本次会话。使用独立动作，旧桌面端不认识它时不会降级成手动确认。
pub async fn approve_computer_use_session(port: u16, card: &ComputerUseRequest) -> anyhow::Result<bool> {
    ensure!(card.auto_eligible && !card.high_risk && card.warning.is_empty(), "仅可手动审批");
    let Some(desktop) = Desktop::locate(port).await else { return Ok(false) };
    let args = json!({"id": card.id, "bundleId": card.bundle_id});
    let result = desktop.call("cuAutoSession", args).await?;
    Ok(result.is_some_and(|value| value == json!({"ok": true})))
}

/// false 表示旧卡已失效。操作开始后不自动重发，也不回退到其他会话或侧车。
pub async fn reply_computer_use(id: &str, decision: ComputerUseDecision) -> anyhow::Result<bool> {
    let id = uuid::Uuid::parse_str(id)?.to_string();
    let Some(desktop) = approval_desktop().await else { return Ok(false) };
    let result = desktop.call("cuReply", json!({ "id": id, "decision": decision })).await?;
    match result {
        Some(value) if value == json!({"ok":true}) => Ok(true),
        Some(value) if value == json!({"stale":true}) => Ok(false),
        _ => anyhow::bail!("桌面端没有确认审批结果"),
    }
}

fn decode(response: &Value) -> anyhow::Result<Option<Value>> {
    let text = response.pointer("/result/result/value").and_then(Value::as_str).context("桌面未确认操作，未自动重发")?;
    let mut envelope: Value = serde_json::from_str(text).context("桌面返回格式错误，未自动重发")?;
    if envelope == json!({"unavailable":true}) { return Ok(None); }
    let value = envelope.get_mut("value").context("桌面操作结果缺失，未自动重发")?;
    Ok(Some(value.take()))
}

/// 缺少游标表示按首轮 ID 翻页，显式 null 才表示原生分页已读完。
fn copy_earlier_cursor(source: &Value, target: &mut Value) {
    if let Some(cursor) = source.get("earlierCursor") {
        target["earlierCursor"] = cursor.clone();
    } else if let Some(object) = target.as_object_mut() {
        object.remove("earlierCursor");
    }
}

pub(super) fn view(id: &str, state: &Value) -> anyhow::Result<Value> {
    ensure!(state["threadId"] == id && state["turns"].is_array(), "桌面返回的会话不匹配");
    let mut result = build_view(id, state, None);
    result["desktopManaged"] = json!(true);
    result["readState"] = super::operations::receipt(&state["readState"]);
    let extra_dropped = result["truncatedTurns"].as_u64().unwrap_or(0);
    if extra_dropped > 0 {
        // 裁剪后首轮已变化，省略错位的游标，让客户端按当前首轮 ID 翻页。
        let base = state["truncatedTurns"].as_u64().unwrap_or(0);
        result["truncatedTurns"] = json!(base + extra_dropped);
    } else {
        result["truncatedTurns"] = state["truncatedTurns"].clone();
        copy_earlier_cursor(state, &mut result);
    }
    Ok(result)
}

/// 只在流式输出的同一轮复用已读前缀。新轮次、历史回退或换源时必须重新获取快照。
fn merge_tail(previous: &Value, next: &mut Value) -> bool {
    let Some(tail) = next["turns"].as_array_mut().and_then(Vec::pop) else { return false };
    let Some(mut turns) = previous["turns"].as_array().cloned() else { return false };
    let Some(old) = turns.last_mut() else { return false };
    if tail["turnId"].is_null() || tail["turnId"] != old["turnId"] { return false; }
    *old = tail;
    next["turns"] = Value::Array(turns);
    for key in ["truncatedTurns", "readState"] { next[key] = previous[key].clone(); }
    copy_earlier_cursor(previous, next);
    if next["title"].as_str().unwrap_or_default().is_empty() { next["title"] = previous["title"].clone(); }
    true
}

/// CDP 轮询允许连续容忍的瞬态错误次数（显式 `unavailable: true` 仍立即退出）。
const MAX_TRANSIENT_POLL_ERRORS: u32 = 3;
const POLL_RETRY_BACKOFFS: [Duration; 3] = [
    Duration::from_millis(300),
    Duration::from_millis(600),
    Duration::from_millis(1000),
];

/// 持有者只有正在观看的设备；最后一个接收端离开，取消本机等待，不持有会话写锁。
pub struct NativeStream {
    current: Arc<Mutex<Option<Value>>>,
    updates: watch::Receiver<u64>,
}

async fn run_native_poll_loop<F, Fut>(
    id: String,
    target: Arc<Mutex<Option<Value>>>,
    changed: watch::Sender<u64>,
    poll_interval: Duration,
    retry_backoffs: &'static [Duration],
    mut poll_view: F,
) where
    F: FnMut(Value) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<Option<Value>>>,
{
    let mut stamp = Value::Null;
    let mut idle_checks = 0u32;
    let mut transient_errors = 0u32;
    let max_transient = retry_backoffs.len() as u32;
    loop {
        let active = target
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|v| v["runtime"] == "active");
        let params = json!({"threadId":id,"limit":VIEW_TURN_LIMIT,"wait":true,"active":active,"idleStamp":stamp});
        let result = tokio::select! {
            _ = changed.closed() => return,
            result = poll_view(params) => result,
        };
        let state = match result {
            Ok(Some(state)) => state,
            // 页面明确返回 unavailable: true（重注入/切换目标）时立即关闭，让客户端重连。
            Ok(None) => break,
            // 瞬态 CDP 抖动/单次超时做有限次退避重试，避免局域网长连接偶发断流（#3898）。
            Err(_) => {
                transient_errors += 1;
                if transient_errors > max_transient {
                    break;
                }
                stamp = Value::Null;
                let delay = retry_backoffs[(transient_errors - 1) as usize];
                tokio::select! {
                    _ = changed.closed() => return,
                    _ = tokio::time::sleep(delay) => continue,
                }
            }
        };
        if state["unchanged"] == true {
            idle_checks += 1;
            if idle_checks >= 5 {
                stamp = Value::Null;
            }
            continue;
        }
        idle_checks = 0;
        stamp = state["idleStamp"].clone();
        let Ok(mut next) = view(&id, &state) else { break };
        if state["tailOnly"] == true {
            let merged = target
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|v| merge_tail(v, &mut next));
            if !merged {
                let full_params = json!({"threadId":id,"limit":VIEW_TURN_LIMIT});
                let full_result = tokio::select! {
                    _ = changed.closed() => return,
                    result = poll_view(full_params) => result,
                };
                match full_result {
                    Ok(Some(full)) => {
                        let Ok(full) = view(&id, &full) else { break };
                        next = full;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        transient_errors += 1;
                        if transient_errors > max_transient {
                            break;
                        }
                        stamp = Value::Null;
                        let delay = retry_backoffs[(transient_errors - 1) as usize];
                        tokio::select! {
                            _ = changed.closed() => return,
                            _ = tokio::time::sleep(delay) => continue,
                        }
                    }
                }
            }
        }
        // 尾部跨轮次时还必须成功补齐全量历史，才能重置连续失败计数。
        transient_errors = 0;
        {
            let mut last = target.lock().unwrap_or_else(|e| e.into_inner());
            if last.as_ref() != Some(&next) {
                *last = Some(next);
                changed.send_modify(|rev| *rev += 1);
            }
        }
        tokio::select! {
            _ = changed.closed() => return,
            _ = tokio::time::sleep(poll_interval) => {}
        }
    }
    *target.lock().unwrap_or_else(|e| e.into_inner()) = None;
    changed.send_modify(|rev| *rev += 1);
}

impl NativeStream {
    pub(super) fn start(desktop: Desktop, id: String, first: Value) -> Self {
        let current = Arc::new(Mutex::new(Some(first)));
        let (changed, updates) = watch::channel(0);
        let target = current.clone();
        let desktop = Arc::new(desktop);
        debug_assert_eq!(POLL_RETRY_BACKOFFS.len(), MAX_TRANSIENT_POLL_ERRORS as usize);
        tokio::spawn(async move {
            run_native_poll_loop(
                id,
                target,
                changed,
                Duration::from_millis(75),
                &POLL_RETRY_BACKOFFS,
                move |params| {
                    let desktop = desktop.clone();
                    async move { desktop.call("view", params).await }
                },
            )
            .await;
        });
        Self { current, updates }
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<u64> { self.updates.clone() }
    pub(super) fn snapshot(&self) -> Option<Value> { self.current.lock().unwrap_or_else(|e| e.into_inner()).clone() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_pre_dispatch_unavailability_allows_fallback() {
        let reply = |v: Value| json!({"result":{"result":{"value":v.to_string()}}});
        assert_eq!(decode(&reply(json!({"unavailable":true}))).unwrap(), None);
        assert_eq!(decode(&reply(json!({"value":null}))).unwrap(), Some(Value::Null));
        assert_eq!(decode(&reply(json!({"value":{"kind":"steer"}}))).unwrap().unwrap()["kind"], "steer");
        assert!(decode(&json!({"error":"connection closed"})).is_err());
        assert!(decode(&reply(json!({"unavailable":true,"error":"unknown outcome"}))).is_err());
        assert!(decode(&json!({"result":{"result":{"value":"not-json"}}})).is_err());
    }

    #[test]
    fn computer_use_accepts_only_scoped_decisions_and_display_fields() {
        for choice in ["session", "always", "decline"] {
            let decision: ComputerUseDecision = serde_json::from_value(json!(choice)).unwrap();
            assert_eq!(json!(decision), choice);
        }
        for other in [json!("allow"), json!(""), json!({"action":"accept"})] {
            assert!(serde_json::from_value::<ComputerUseDecision>(other).is_err());
        }
        let mut card = json!({
            "id":uuid::Uuid::new_v4().to_string(), "title":"Test", "app":"Calculator",
            "bundleId":"com.apple.calculator", "warning":"", "canAlways":false, "highRisk":false
        });
        let legacy = serde_json::from_value::<ComputerUseRequest>(card.clone()).unwrap();
        assert!(!legacy.auto_eligible);
        card["turns"] = json!(["private"]);
        assert!(serde_json::from_value::<ComputerUseRequest>(card).is_err());
    }

    #[test]
    fn streaming_tail_preserves_earlier_turns_and_requires_the_same_turn_id() {
        let state = json!({"threadId":"t","threadRuntimeStatus":{"type":"active"},"truncatedTurns":7,
            "turns":[{"turnId":"a","status":"completed"},{"turnId":"b","status":"inProgress"}]});
        assert!(view("other", &state).is_err());
        let first = view("t", &state).unwrap();
        assert_eq!(first["desktopManaged"], true);
        assert!(first.get("earlierCursor").is_none());
        let mut next = json!({"earlierCursor":null,"turns":[{"turnId":"b","items":[{"text":"新内容"}]}]});
        assert!(merge_tail(&first, &mut next));
        assert_eq!(next["turns"][0], first["turns"][0]);
        assert_eq!(next["turns"][1]["items"][0]["text"], "新内容");
        assert_eq!(next["truncatedTurns"], 7);
        assert!(next.get("earlierCursor").is_none());
        assert!(!merge_tail(&first, &mut json!({"turns":[{"turnId":"c"}]})));
        assert!(!merge_tail(&first, &mut json!({"turns":[]})));
    }

    #[test]
    fn earlier_cursor_distinguishes_end_from_anchor_fallback_after_clipping() {
        let mut state = json!({"threadId":"t","turns":[{"turnId":"a"}],"truncatedTurns":0,"earlierCursor":null});
        assert_eq!(view("t", &state).unwrap().get("earlierCursor"), Some(&Value::Null));
        state["earlierCursor"] = json!("bound-to-a");
        assert_eq!(view("t", &state).unwrap()["earlierCursor"], "bound-to-a");
        state["turns"] = json!((0..=VIEW_TURN_LIMIT).map(|i| json!({"turnId":i.to_string()})).collect::<Vec<_>>());
        let clipped = view("t", &state).unwrap();
        assert_eq!(clipped["truncatedTurns"], 1);
        assert!(clipped.get("earlierCursor").is_none());
    }

    #[tokio::test]
    async fn cross_turn_tail_does_not_reset_failed_full_snapshot_retries() {
        let active = |id: &str| json!({
            "threadId":"t", "threadRuntimeStatus":{"type":"active"}, "tailOnly":true,
            "turns":[{"turnId":id,"status":"inProgress","items":[]}],
        });
        let target = Arc::new(Mutex::new(Some(view("t", &active("old")).unwrap())));
        let (changed, _rx) = watch::channel(0);
        let mut failures = 0;
        const RETRIES: &[Duration] = &[Duration::ZERO; 3];
        run_native_poll_loop("t".into(), target.clone(), changed, Duration::ZERO, RETRIES, |params| {
            let result = if params["wait"] == true {
                Ok(Some(active("next")))
            } else {
                failures += 1;
                assert!(failures <= RETRIES.len() + 1);
                Err(anyhow::anyhow!("full read failed"))
            };
            std::future::ready(result)
        }).await;
        assert_eq!(failures, RETRIES.len() + 1);
        assert!(target.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn native_poll_loop_survives_transient_errors_and_exits_immediately_on_unavailable() {
        use std::collections::VecDeque;
        let initial = view("t", &json!({
            "threadId": "t",
            "threadRuntimeStatus": { "type": "idle" },
            "turns": [{ "turnId": "1", "status": "completed", "items": [{ "type": "agentMessage", "text": "v0" }] }]
        }))
        .unwrap();
        let target = Arc::new(Mutex::new(Some(initial)));
        let (changed, mut rx) = watch::channel(0);
        let responses = Arc::new(Mutex::new(VecDeque::from([
            Err(anyhow::anyhow!("transient cdp reset 1")),
            Err(anyhow::anyhow!("transient cdp reset 2")),
            Ok(Some(json!({
                "threadId": "t",
                "threadRuntimeStatus": { "type": "idle" },
                "idleStamp": "s2",
                "turns": [{ "turnId": "1", "status": "completed", "items": [{ "type": "agentMessage", "text": "v1" }] }]
            }))),
            Ok(None),
        ])));
        let seen_stamps = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen_stamps.clone();
        let resp_clone = responses.clone();
        const BACKOFFS: &[Duration] = &[Duration::from_millis(5), Duration::from_millis(5), Duration::from_millis(5)];
        let task = tokio::spawn(run_native_poll_loop(
            "t".to_string(),
            target.clone(),
            changed,
            Duration::from_millis(5),
            BACKOFFS,
            move |params| {
                seen_clone.lock().unwrap().push(params["idleStamp"].clone());
                let next = resp_clone.lock().unwrap().pop_front().unwrap_or(Ok(None));
                async move { next }
            },
        ));
        rx.changed().await.unwrap();
        let snap = target.lock().unwrap().clone().expect("transient errors must not close stream");
        assert_eq!(snap["turns"][0]["items"][0]["text"], "v1");
        rx.changed().await.unwrap();
        assert!(target.lock().unwrap().is_none(), "Ok(None) must close stream immediately");
        task.await.unwrap();
        assert_eq!(seen_stamps.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn native_poll_loop_closes_after_exceeding_max_transient_errors() {
        let initial = view("t", &json!({
            "threadId": "t",
            "threadRuntimeStatus": { "type": "idle" },
            "turns": []
        }))
        .unwrap();
        let target = Arc::new(Mutex::new(Some(initial)));
        let (changed, mut rx) = watch::channel(0);
        let calls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let calls_clone = calls.clone();
        const BACKOFFS: &[Duration] = &[Duration::from_millis(5), Duration::from_millis(5)];
        let task = tokio::spawn(run_native_poll_loop(
            "t".to_string(),
            target.clone(),
            changed,
            Duration::from_millis(5),
            BACKOFFS,
            move |_| {
                calls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Err(anyhow::anyhow!("persistent cdp failure")) }
            },
        ));
        rx.changed().await.unwrap();
        assert!(target.lock().unwrap().is_none());
        task.await.unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    }
}
