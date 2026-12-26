//! 后台执行：让侧车 app-server 自己跑一轮，桌面窗口不用切过去。
//!
//! 桌面离线或旧版桌面没有持有会话时，用侧车 app-server（`thread/resume` + `turn/start`）在后台跑，
//! 桌面保持原样；审批、提问挂在视图的 `requests` 上，网页回答后经 `respond_server_request` 交回。
//!
//! 写锁只在跑的时候持有：开一轮前 `thread/resume` 拿锁，这一轮结束（且没有待处理的请求）后放锁，
//! 所以跑完之后桌面随时能打开这个会话、看到完整历史。
//!
//! 限制：`turn/start` 没有协作模式字段，后台执行不支持计划模式（网页提示先在桌面打开）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{Context, bail};
use serde_json::{Value, json};
use tokio::sync::{Mutex, watch};

use super::follower::{SettingsChange, normalize_service_tier, permission_mode_of, permission_preset, sandbox_level_of, history_turn, VIEW_TURN_LIMIT};
use super::sidecar::{RpcFailure, Sidecar};

/// 一轮跑完后等多久放锁：给网页留出读完最后几条推送的时间，也避免连发两条时反复拿锁放锁。
const RELEASE_AFTER_TURN: Duration = Duration::from_millis(800);
const TURN_START_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Default)]
struct SessionState {
    title: Option<String>,
    cwd: String,
    model: Option<String>,
    effort: Option<String>,
    service_tier: Option<String>,
    /// None：还没拿过锁，不知道会话当前的权限（网页显示「沿用会话设置」）。
    permission_mode: Option<String>,
    sandbox: Option<&'static str>,
    runtime: &'static str,
    revision: u64,
    turns: Vec<Value>,
    requests: Vec<Value>,
    turn_id: Option<String>,
    token_usage: Value,
    /// 网页改过、还没随 `turn/start` 发出去的设置。
    pending: SettingsChange,
    /// 开轮请求已发出，尚未收到回执或轮次通知。超时或调用方断开后仍要先核实。
    start_unconfirmed: bool,
    /// 退订返回失败或卸载结果未确认。重新开轮前先完成上一次释放。
    release_pending: bool,
}

impl SessionState {
    fn idle(&self) -> bool {
        !self.start_unconfirmed && self.runtime != "active" && self.turn_id.is_none() && self.requests.is_empty()
    }
}

fn preset_sandbox(mode: &str) -> Option<&'static str> {
    let preset = permission_preset(mode)?;
    sandbox_level_of(&json!({
        "permissions": preset.profile,
        "approvalPolicy": preset.approval_policy,
        "approvalsReviewer": preset.reviewer,
    }))
}

/// 一个会话的后台执行状态。
pub struct HeadlessSession {
    pub thread_id: String,
    sidecar: Weak<Sidecar>,
    state: Mutex<SessionState>,
    /// 串行化「拿锁 + 开一轮」与「放锁」，避免放锁正好撞上刚开的一轮。
    lifecycle: Mutex<()>,
    changed: watch::Sender<u64>,
    alive: AtomicBool,
    /// 侧车是否持有这个会话的写锁。
    holding: AtomicBool,
}

impl HeadlessSession {
    /// 由侧车读到的会话（`thread/read`）建一个后台会话。这一步不拿锁。
    pub fn new(sidecar: &Arc<Sidecar>, thread: &Value) -> anyhow::Result<Arc<Self>> {
        let thread_id = thread.get("id").and_then(Value::as_str).context("会话没有 ID")?.to_string();
        let (changed, _) = watch::channel(0);
        let mut state = SessionState { runtime: "idle", ..Default::default() };
        refresh_from_thread(&mut state, thread);
        Ok(Arc::new(Self {
            thread_id,
            sidecar: Arc::downgrade(sidecar),
            state: Mutex::new(state),
            lifecycle: Mutex::new(()),
            changed,
            alive: AtomicBool::new(true),
            holding: AtomicBool::new(false),
        }))
    }

    fn sidecar(&self) -> anyhow::Result<Arc<Sidecar>> {
        anyhow::ensure!(self.alive.load(Ordering::SeqCst), "后台会话已关闭，请重新连接");
        self.sidecar.upgrade().filter(|sidecar| sidecar.is_alive()).context("后台执行进程已退出")
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst) && self.sidecar.upgrade().is_some_and(|sidecar| sidecar.is_alive())
    }

    pub fn is_holding(&self) -> bool {
        self.holding.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    pub(super) fn invalidate(&self) {
        if self.alive.swap(false, Ordering::SeqCst) {
            self.holding.store(false, Ordering::SeqCst);
            self.changed.send_modify(|version| *version += 1);
        }
    }

    /// 侧车已有写锁、审批或尚未应用的选项时，不把同一会话交给另一个执行器。
    pub(super) async fn owns_work(&self) -> bool {
        let state = self.state.lock().await;
        self.is_alive() && (self.is_holding() || !state.idle() || state.pending != SettingsChange::default())
    }

    pub async fn is_running(&self) -> bool {
        self.state.lock().await.runtime == "active"
    }

    /// 放锁期间其他客户端可能已经续聊、改名或迁移了会话。保留尚未发送的设置。
    pub(super) async fn refresh_if_idle(&self) -> anyhow::Result<()> {
        if self.is_holding() {
            return Ok(());
        }
        let _lifecycle = self.lifecycle.lock().await;
        if self.is_holding() || !self.state.lock().await.idle() {
            return Ok(());
        }
        let thread = self.sidecar()?.read_thread(&self.thread_id).await?;
        anyhow::ensure!(thread["id"] == self.thread_id, "找不到这个会话");
        let mut state = self.state.lock().await;
        if state.idle() {
            refresh_from_thread(&mut state, &thread);
            self.touch(&mut state);
        }
        Ok(())
    }

    pub(super) async fn earlier(&self, before: &str) -> anyhow::Result<Value> {
        let state = self.state.lock().await;
        super::follower::earlier_page(&state.turns.iter().collect::<Vec<_>>(), before)
    }

    pub async fn view(&self) -> Value {
        let state = self.state.lock().await;
        let skip = state.turns.len().saturating_sub(VIEW_TURN_LIMIT);
        let turns: Vec<Value> = state.turns.iter().skip(skip).map(history_turn).collect();
        let (turns, truncated_turns, _) = super::follower::apply_turns_byte_budget(
            turns,
            skip,
            super::follower::VIEW_TURNS_BYTE_BUDGET,
        );
        json!({
            "threadId": self.thread_id,
            "live": true,
            "headless": true,
            "revision": state.revision,
            "title": state.title,
            "cwd": state.cwd,
            "model": state.model,
            "runtime": state.runtime,
            "controls": {
                "model": state.pending.model.clone().or_else(|| state.model.clone()),
                "effort": match &state.pending.effort { Some(effort) => effort.clone(), None => state.effort.clone() },
                "serviceTier": match &state.pending.service_tier { Some(tier) => tier.clone(), None => state.service_tier.clone() },
                "permissionMode": state.pending.permission_mode.clone().or_else(|| state.permission_mode.clone()),
                "sandbox": match &state.pending.permission_mode { Some(mode) => preset_sandbox(mode), None => state.sandbox },
                "collaborationMode": "default",
            },
            "truncatedTurns": truncated_turns,
            "tokenUsage": state.token_usage,
            "turns": turns,
            "requests": state.requests,
        })
    }

    /// 改设置：记下来，随下一次 `turn/start` 发出（app-server 会把它们沿用到后续轮次）。
    pub async fn apply_settings(&self, change: &SettingsChange) -> anyhow::Result<()> {
        if change.collaboration_mode.as_deref().is_some_and(|mode| !headless_supports(mode)) {
            bail!("后台运行不支持计划模式：先点「在桌面打开」，再在桌面里切到计划模式");
        }
        if let Some(mode) = &change.permission_mode {
            permission_preset(mode).context("未知的权限模式")?;
        }
        let mut state = self.state.lock().await;
        anyhow::ensure!(self.is_alive(), "后台会话已关闭，请重新连接");
        if let Some(model) = &change.model {
            state.pending.model = Some(model.clone());
        }
        if let Some(effort) = &change.effort {
            state.pending.effort = Some(effort.clone());
        }
        if let Some(service_tier) = &change.service_tier {
            state.pending.service_tier = Some(service_tier.clone());
        }
        if let Some(mode) = &change.permission_mode {
            state.pending.permission_mode = Some(mode.clone());
        }
        self.touch(&mut state);
        Ok(())
    }

    /// 拿写锁：`thread/resume`，顺带读回会话当前的模型 / 推理强度 / 权限和最新历史。
    async fn ensure_loaded(&self, sidecar: &Sidecar) -> anyhow::Result<()> {
        if self.is_holding() {
            if !self.state.lock().await.release_pending {
                return Ok(());
            }
            self.release().await.context("上一次后台会话卸载尚未确认")?;
        }
        // 只传当前记录里的工作目录，不能用上一次放锁前的缓存覆盖迁移后的目录。
        let metadata = sidecar.call("thread/read", json!({
            "threadId": self.thread_id, "includeTurns": false,
        })).await?;
        let current = &metadata["thread"];
        anyhow::ensure!(current["id"] == self.thread_id, "找不到这个会话");
        let cwd = current["cwd"].as_str().filter(|cwd| !cwd.is_empty());
        let mut params = json!({ "threadId": self.thread_id });
        if let Some(cwd) = cwd {
            params["cwd"] = json!(cwd);
        }
        let resumed = sidecar.call("thread/resume", params).await.map_err(|error| {
            if error.to_string().contains("active writer") {
                anyhow::anyhow!("桌面正占用这个会话，暂时不能在后台运行；稍后再试，或点「在桌面打开」")
            } else {
                error
            }
        })?;
        self.holding.store(true, Ordering::SeqCst);
        let history = sidecar.read_thread(&self.thread_id).await.ok().filter(|thread| thread["id"] == self.thread_id);
        let mut state = self.state.lock().await;
        if let Some(thread) = history {
            refresh_from_thread(&mut state, &thread);
        } else if let Some(cwd) = cwd {
            // 元数据读取返回的空数组不代表历史已清空。
            state.cwd = cwd.to_owned();
        }
        if let Some(model) = resumed.get("model").and_then(Value::as_str) {
            state.model = Some(model.to_string());
        }
        state.effort = resumed.get("reasoningEffort").and_then(Value::as_str).map(str::to_string).or(state.effort.take());
        state.service_tier = normalize_service_tier(resumed.get("serviceTier").and_then(Value::as_str)).or(state.service_tier.take());
        let settings = json!({
            "sandboxPolicy": resumed.get("sandbox"),
            "approvalPolicy": resumed.get("approvalPolicy"),
            "approvalsReviewer": resumed.get("approvalsReviewer"),
        });
        state.permission_mode = Some(permission_mode_of(&settings).to_string());
        state.sandbox = sandbox_level_of(&settings);
        self.touch(&mut state);
        Ok(())
    }

    /// 等到前一个发送拿到回执后，再决定本条是插话还是开新一轮。
    pub(super) async fn send(&self, input: Vec<Value>) -> anyhow::Result<Value> {
        let _lifecycle = self.lifecycle.lock().await;
        self.reconcile_start().await?;
        if self.is_running().await {
            return Ok(json!({ "kind": "steer", "result": self.steer(input).await? }));
        }
        Ok(json!({ "kind": "start", "background": true, "result": self.start_turn_locked(input).await? }))
    }

    /// 开一轮。网页改过的设置随这一轮发出。
    pub async fn start_turn(&self, input: Vec<Value>) -> anyhow::Result<Value> {
        let _lifecycle = self.lifecycle.lock().await;
        self.reconcile_start().await?;
        self.start_turn_locked(input).await
    }

    async fn start_turn_locked(&self, input: Vec<Value>) -> anyhow::Result<Value> {
        anyhow::ensure!(self.state.lock().await.idle(), "这个会话正在后台运行或等待审批");
        let sidecar = self.sidecar()?;
        self.ensure_loaded(&sidecar).await?;
        let mut params = json!({ "threadId": self.thread_id, "input": input });
        // 等待 RPC 时仍允许为下一轮改设置。只在成功后清除本轮确实采用、且其间未改变的字段。
        let (pending, current_model) = {
            let state = self.state.lock().await;
            (state.pending.clone(), state.model.clone())
        };
        if let Some(model) = &pending.model {
            params["model"] = json!(model);
        }
        let effort = match &pending.effort {
            Some(None) => {
                let model = pending.model.as_deref().or(current_model.as_deref());
                match default_effort(&sidecar, model).await {
                    Ok(effort) => Some(effort),
                    Err(error) => return Err(self.start_failed(error, true).await),
                }
            }
            Some(Some(effort)) => Some(effort.clone()),
            None => None,
        };
        if let Some(effort) = &effort {
            params["effort"] = json!(effort);
        }
        if let Some(service_tier) = &pending.service_tier {
            params["serviceTier"] = json!(service_tier);
        }
        if let Some(preset) = pending.permission_mode.as_deref().and_then(permission_preset) {
            params["approvalPolicy"] = json!(preset.approval_policy);
            params["approvalsReviewer"] = json!(preset.reviewer);
            params["sandboxPolicy"] = sandbox_policy_for(preset.profile);
        }
        self.state.lock().await.start_unconfirmed = true;
        let result = match tokio::time::timeout(TURN_START_TIMEOUT, sidecar.call("turn/start", params)).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                let rejected = error.is::<RpcFailure>();
                return Err(self.start_failed(error, rejected).await);
            }
            Err(_) => {
                let error = anyhow::anyhow!("后台开这一轮超时");
                return Err(self.start_failed(error, false).await);
            }
        };
        let mut state = self.state.lock().await;
        state.start_unconfirmed = false;
        // 先记下这一轮，免得 turn/started 还没到时插话、中断找不到轮次，或者放锁抢在前面。
        // 很快结束的一轮，turn/completed 可能已经先处理完：不能再改回运行中，否则下一条消息会被当成插话而失败。
        let turn_id = result.pointer("/turn/id").and_then(Value::as_str).map(str::to_string);
        let finished = turn_id.is_some() && state.turns.iter().any(|turn| {
            turn.get("id").and_then(Value::as_str) == turn_id.as_deref()
                && turn.get("status").and_then(Value::as_str).is_some_and(|status| status != "inProgress")
        });
        if !finished {
            state.runtime = "active";
            state.turn_id = turn_id;
        }
        if state.pending.model == pending.model {
            state.pending.model = None;
        }
        if state.pending.effort == pending.effort {
            state.pending.effort = None;
        }
        if state.pending.service_tier == pending.service_tier {
            state.pending.service_tier = None;
        }
        if state.pending.permission_mode == pending.permission_mode {
            state.pending.permission_mode = None;
        }
        if let Some(model) = pending.model {
            state.model = Some(model);
        }
        if let Some(effort) = effort {
            state.effort = Some(effort);
        }
        if let Some(service_tier) = pending.service_tier {
            state.service_tier = service_tier;
        }
        if let Some(mode) = pending.permission_mode {
            state.sandbox = preset_sandbox(&mode);
            state.permission_mode = Some(mode);
        }
        self.touch(&mut state);
        Ok(json!({ "turn": result.get("turn").cloned().unwrap_or(Value::Null) }))
    }

    /// 在 lifecycle 内核实上一次开轮，不能把未收到回执当成空闲而再次开轮或卸载。
    async fn reconcile_start(&self) -> anyhow::Result<()> {
        if !self.state.lock().await.start_unconfirmed {
            return Ok(());
        }
        let result = self.sidecar()?.read_thread(&self.thread_id).await;
        let mut state = self.state.lock().await;
        // 读取期间可能已经收到轮次通知，此时以通知为准。
        if !state.start_unconfirmed {
            return Ok(());
        }
        let thread = result.context("上一轮运行状态未确认，请稍后重试")?;
        anyhow::ensure!(thread["id"] == self.thread_id, "找不到这个会话");
        let active = thread["turns"].as_array().and_then(|turns| turns.iter().rev().find(|turn| turn["status"] == "inProgress"));
        if let Some(turn) = active {
            state.turn_id = Some(turn_id_of(turn).context("上一轮缺少轮次 ID")?.to_owned());
            state.runtime = "active";
        } else {
            let status = thread["status"]["type"].as_str();
            anyhow::ensure!(matches!(status, Some("idle" | "notLoaded")), "上一轮运行状态未确认，请稍后重试");
            if status == Some("notLoaded") {
                self.holding.store(false, Ordering::SeqCst);
            }
            state.runtime = "idle";
            state.turn_id = None;
        }
        refresh_from_thread(&mut state, &thread);
        state.start_unconfirmed = false;
        self.touch(&mut state);
        Ok(())
    }

    async fn start_failed(&self, error: anyhow::Error, rejected: bool) -> anyhow::Error {
        if rejected {
            self.state.lock().await.start_unconfirmed = false;
        } else if self.reconcile_start().await.is_err() {
            return error;
        }
        if self.state.lock().await.idle() {
            if let Err(release) = self.release().await {
                return error.context(format!("后台开轮失败，释放会话也失败：{release}"));
            }
        }
        error
    }

    pub async fn steer(&self, input: Vec<Value>) -> anyhow::Result<Value> {
        let turn_id = self.state.lock().await.turn_id.clone().context("这一轮已经结束")?;
        self.sidecar()?
            .call("turn/steer", json!({ "threadId": self.thread_id, "expectedTurnId": turn_id, "input": input }))
            .await
    }

    pub async fn interrupt(&self) -> anyhow::Result<Value> {
        let turn_id = self.state.lock().await.turn_id.clone().context("这一轮已经结束")?;
        self.sidecar()?.call("turn/interrupt", json!({ "threadId": self.thread_id, "turnId": turn_id })).await
    }

    /// 回答审批 / 提问：`body` 与桌面那条路一致（decision / answers / response）。
    pub async fn respond(&self, request_id: &Value, body: &Value) -> anyhow::Result<Value> {
        let sidecar = self.sidecar()?;
        let mut state = self.state.lock().await;
        let index = state
            .requests
            .iter()
            .position(|request| request.get("id") == Some(request_id))
            .context("这个请求已经处理过了")?;
        let method = state.requests[index].get("method").and_then(Value::as_str).unwrap_or_default().to_string();
        let result = app_server_result(&method, body)?;
        sidecar.respond_server_request(request_id, result).await?;
        state.requests.remove(index);
        self.touch(&mut state);
        Ok(json!({ "ok": true }))
    }

    /// 移交桌面时和发送互斥。卸载失败仍保留原会话，下一次移交可以重试。
    pub async fn stop(&self) -> anyhow::Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        self.reconcile_start().await?;
        anyhow::ensure!(self.state.lock().await.idle(), "这个会话正在后台运行，等它跑完再在桌面打开");
        self.release().await.context("后台会话尚未释放，请稍后重试")?;
        self.invalidate();
        Ok(())
    }

    /// 放掉写锁，桌面才能打开这个会话。
    async fn release(&self) -> anyhow::Result<()> {
        if !self.is_holding() {
            return Ok(());
        }
        // 先记为待确认，即使调用方在等待回执时断开，下一次发送也会先核实卸载。
        self.state.lock().await.release_pending = true;
        self.sidecar()?.release(&self.thread_id).await?;
        self.state.lock().await.release_pending = false;
        self.holding.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// 这一轮结束后放锁：等一小会儿，期间又开了新的一轮或还有没回答的请求就不放。
    fn schedule_release(self: &Arc<Self>) {
        let session = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(RELEASE_AFTER_TURN).await;
            let _lifecycle = session.lifecycle.lock().await;
            if session.state.lock().await.idle() {
                let _ = session.release().await;
            }
        });
    }

    fn touch(&self, state: &mut SessionState) {
        state.revision += 1;
        let _ = self.changed.send(state.revision);
    }

    /// 处理一条侧车消息（通知或请求）。`Hub` 已按 `threadId` 分好。
    async fn apply(self: &Arc<Self>, message: &Value) {
        let Some(method) = message.get("method").and_then(Value::as_str) else { return };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let mut state = self.state.lock().await;
        // 服务端请求：挂到 requests 上等网页回答。
        if let Some(id) = message.get("id") {
            if !state.requests.iter().any(|request| request.get("id") == Some(id)) {
                state.requests.push(json!({ "method": method, "id": id, "params": params }));
                self.touch(&mut state);
            }
            return;
        }
        let mut turn_finished = false;
        match method {
            "thread/status/changed" => {
                let kind = params.pointer("/status/type").and_then(Value::as_str).unwrap_or("idle");
                if kind == "active" {
                    state.runtime = "active";
                }
            }
            "turn/started" => {
                state.start_unconfirmed = false;
                let turn_id = params.pointer("/turn/id").and_then(Value::as_str).map(str::to_string);
                state.turn_id = turn_id.clone();
                state.runtime = "active";
                if !state.turns.iter().any(|turn| turn_id_of(turn) == turn_id.as_deref()) {
                    state.turns.push(json!({ "id": turn_id, "status": "inProgress", "items": [] }));
                }
            }
            "item/started" | "item/completed" => {
                let (Some(item), Some(turn_id)) = (params.get("item"), params.get("turnId").and_then(Value::as_str)) else { return };
                let Some(turn) = turn_mut(&mut state.turns, turn_id) else { return };
                upsert_item(turn, item.clone());
            }
            "item/agentMessage/delta" => {
                let (Some(item_id), Some(turn_id)) =
                    (params.get("itemId").and_then(Value::as_str), params.get("turnId").and_then(Value::as_str))
                else {
                    return;
                };
                let delta = params.get("delta").and_then(Value::as_str).unwrap_or_default();
                let Some(turn) = turn_mut(&mut state.turns, turn_id) else { return };
                let Some(items) = turn.get_mut("items").and_then(Value::as_array_mut) else { return };
                match items.iter_mut().find(|item| item.get("id").and_then(Value::as_str) == Some(item_id)) {
                    Some(item) => {
                        let text = format!("{}{delta}", item.get("text").and_then(Value::as_str).unwrap_or_default());
                        item["text"] = json!(text);
                    }
                    None => items.push(json!({ "type": "agentMessage", "id": item_id, "text": delta })),
                }
            }
            "turn/completed" => {
                state.start_unconfirmed = false;
                if let Some(turn) = params.get("turn") {
                    let id = turn.get("id").and_then(Value::as_str);
                    match state.turns.iter_mut().find(|existing| turn_id_of(existing) == id) {
                        Some(existing) => {
                            // 完成通知里的 items 可能只有最后几条：保留流式期间收集的完整列表。
                            let collected = existing.get("items").cloned();
                            *existing = turn.clone();
                            let final_items = turn.get("items").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
                            let collected_len = collected.as_ref().and_then(Value::as_array).map(Vec::len).unwrap_or(0);
                            if collected_len > final_items {
                                existing["items"] = collected.unwrap_or_default();
                            }
                        }
                        None => state.turns.push(turn.clone()),
                    }
                }
                state.runtime = "idle";
                state.turn_id = None;
                turn_finished = true;
            }
            "serverRequest/resolved" => {
                let id = params.get("requestId");
                state.requests.retain(|request| request.get("id") != id);
                turn_finished = state.idle() && self.is_holding();
            }
            "thread/tokenUsage/updated" => {
                state.token_usage = super::follower::token_usage(params.get("tokenUsage"));
            }
            "thread/name/updated" => {
                // Codex app-server v2 使用 `threadName`，旧路径可能使用 `name`，两者一并兼容。
                if let Some(name) = params
                    .get("threadName")
                    .or_else(|| params.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                {
                    state.title = Some(name.to_string());
                }
            }
            _ => return,
        }
        self.touch(&mut state);
        drop(state);
        if turn_finished {
            self.schedule_release();
        }
    }
}

/// 部分 app-server 将空 effort 和省略字段同样解释为沿用上轮设置，需传目标模型的实际默认档位。
async fn default_effort(sidecar: &Sidecar, model: Option<&str>) -> anyhow::Result<String> {
    let mut cursor = Value::Null;
    for _ in 0..100 {
        let result = sidecar.call("model/list", json!({
            "cursor": cursor, "includeHidden": true, "limit": 100,
        })).await?;
        let models = result["data"].as_array().context("无法获取模型默认推理强度，请选择具体档位")?;
        if let Some(found) = models.iter().find(|row| match model {
            Some(id) => row["model"] == id || row["id"] == id,
            None => row["isDefault"] == true,
        }) {
            return found["defaultReasoningEffort"].as_str()
                .or_else(|| found["defaultEffort"].as_str())
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .context("模型未提供默认推理强度，请选择具体档位");
        }
        let next = &result["nextCursor"];
        if !next.is_string() || *next == cursor || models.is_empty() {
            break;
        }
        cursor = next.clone();
    }
    bail!("找不到目标模型的默认推理强度，请选择具体档位")
}

fn turn_id_of(turn: &Value) -> Option<&str> {
    turn.get("id").or_else(|| turn.get("turnId")).and_then(Value::as_str)
}

fn turn_mut<'a>(turns: &'a mut [Value], turn_id: &str) -> Option<&'a mut Value> {
    turns.iter_mut().rev().find(|turn| turn_id_of(turn) == Some(turn_id))
}

fn upsert_item(turn: &mut Value, item: Value) {
    if !turn.get("items").is_some_and(Value::is_array) {
        turn["items"] = json!([]);
    }
    let Some(items) = turn.get_mut("items").and_then(Value::as_array_mut) else { return };
    let id = item.get("id").and_then(Value::as_str).map(str::to_string);
    match items.iter_mut().find(|existing| id.is_some() && existing.get("id").and_then(Value::as_str) == id.as_deref()) {
        Some(existing) => *existing = item,
        None => items.push(item),
    }
}

/// 用 `thread/read` 的结果刷新标题、目录、模型和历史。
fn refresh_from_thread(state: &mut SessionState, thread: &Value) {
    state.title = thread
        .get("name")
        .filter(|name| name.as_str().is_some_and(|s| !s.trim().is_empty()))
        .or_else(|| thread.get("preview"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(state.title.take());
    if let Some(cwd) = thread.get("cwd").and_then(Value::as_str) {
        state.cwd = cwd.to_string();
    }
    if let Some(model) = thread.get("model").and_then(Value::as_str) {
        state.model = Some(model.to_string());
    }
    if let Some(effort) = thread.get("reasoningEffort") {
        state.effort = effort.as_str().map(str::to_owned);
    }
    if let Some(service_tier) = thread.get("serviceTier") {
        state.service_tier = normalize_service_tier(service_tier.as_str());
    }
    if let Some(turns) = thread.get("turns").and_then(Value::as_array) {
        state.turns = turns.clone();
    }
}

/// 网页的回答（与桌面那条路同一套字段）转成 app-server 的回包。
pub fn app_server_result(method: &str, body: &Value) -> anyhow::Result<Value> {
    Ok(match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            json!({ "decision": body.get("decision").cloned().context("缺少 decision")? })
        }
        "item/tool/requestUserInput" => json!({ "answers": body.get("answers").cloned().context("缺少 answers")? }),
        "item/permissions/requestApproval" => body.get("response").cloned().context("缺少 response")?,
        method if method.starts_with("mcpServer/elicitation") => body.get("response").cloned().context("缺少 response")?,
        other => bail!("暂不支持远程处理这类请求：{other}"),
    })
}

/// 侧车只有一个事件流：按 `params.threadId` 分给对应的后台会话。没人认领的请求回绝，免得那一轮挂住。
pub struct Hub {
    sessions: Mutex<HashMap<String, Arc<HeadlessSession>>>,
}

impl Hub {
    pub fn new(sidecar: &Arc<Sidecar>) -> Arc<Self> {
        sidecar.headless.get_or_init(|| Self::start(sidecar)).clone()
    }

    fn start(sidecar: &Arc<Sidecar>) -> Arc<Self> {
        let hub = Arc::new(Self { sessions: Mutex::new(HashMap::new()) });
        let mut events = sidecar.events();
        let weak_hub = Arc::downgrade(&hub);
        let weak_sidecar = Arc::downgrade(sidecar);
        tokio::spawn(async move {
            loop {
                let message = match events.recv().await {
                    Ok(message) => message,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                let (Some(hub), Some(sidecar)) = (weak_hub.upgrade(), weak_sidecar.upgrade()) else { return };
                hub.dispatch(&sidecar, message).await;
            }
        });
        hub
    }

    /// 并发初始化可能都读到了历史，临界区内只发布一个有效对象和通知源。
    pub async fn insert(&self, session: Arc<HeadlessSession>) -> Arc<HeadlessSession> {
        let mut sessions = self.sessions.lock().await;
        if let Some(existing) = sessions.get(&session.thread_id).filter(|existing| existing.is_alive()) {
            return existing.clone();
        }
        sessions.insert(session.thread_id.clone(), session.clone());
        session
    }

    pub async fn get(&self, thread_id: &str) -> Option<Arc<HeadlessSession>> {
        self.sessions.lock().await.get(thread_id).cloned()
    }

    pub async fn remove(&self, thread_id: &str) -> Option<Arc<HeadlessSession>> {
        self.sessions.lock().await.remove(thread_id)
    }

    pub(super) async fn remove_if_current(&self, session: &Arc<HeadlessSession>) {
        let mut sessions = self.sessions.lock().await;
        if sessions.get(&session.thread_id).is_some_and(|current| Arc::ptr_eq(current, session)) {
            sessions.remove(&session.thread_id);
        }
    }

    pub async fn drain(&self) -> Vec<Arc<HeadlessSession>> {
        self.sessions.lock().await.drain().map(|(_, session)| session).collect()
    }

    async fn dispatch(&self, sidecar: &Arc<Sidecar>, message: Value) {
        let session = match message.pointer("/params/threadId").and_then(Value::as_str) {
            Some(thread_id) => self.get(thread_id).await,
            None => None,
        };
        match session {
            Some(session) => session.apply(&message).await,
            None => {
                if let Some(id) = message.get("id").filter(|_| message.get("method").is_some()) {
                    let _ = sidecar.reject_server_request(id, "no remote client is handling this thread").await;
                }
            }
        }
    }
}

/// 权限预设的 profile 名映射到 app-server 的 `sandboxPolicy`（与桌面预设一一对应）。
pub fn sandbox_policy_for(profile: &str) -> Value {
    match profile {
        ":read-only" => json!({ "type": "readOnly" }),
        ":danger-full-access" => json!({ "type": "dangerFullAccess" }),
        _ => json!({ "type": "workspaceWrite" }),
    }
}

/// 后台执行是否支持这种协作模式（`turn/start` 没有协作模式字段，不支持计划模式）。
pub fn headless_supports(collaboration_mode: &str) -> bool {
    collaboration_mode != "plan"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn thread_name_updated_notification_updates_view_title_from_thread_name_field() {
        let state = SessionState {
            title: Some("远程会话".to_string()),
            runtime: "idle",
            ..Default::default()
        };
        let (changed, _) = watch::channel(0);
        let session = Arc::new(HeadlessSession {
            thread_id: "11111111-1111-4111-8111-111111111111".to_string(),
            sidecar: Weak::new(),
            state: Mutex::new(state),
            lifecycle: Mutex::new(()),
            changed,
            alive: AtomicBool::new(true),
            holding: AtomicBool::new(false),
        });
        // Codex app-server v2 ThreadNameUpdatedNotification 使用 `threadName` 字段。
        session
            .apply(&json!({
                "method": "thread/name/updated",
                "params": {
                    "threadId": "11111111-1111-4111-8111-111111111111",
                    "threadName": "修复远程标题更新"
                }
            }))
            .await;
        assert_eq!(session.view().await["title"], "修复远程标题更新");
    }
}
