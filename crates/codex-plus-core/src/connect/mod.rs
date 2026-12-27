pub mod app_server;
pub mod controls;
pub mod desktop_sync;
mod direct_delivery;
mod inbox;
pub mod jiajia_bridge;
pub mod media;
pub mod outbound;
pub mod page;
pub mod projects;
pub mod session_store;
pub mod weixin;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use self::app_server::{
    AppServerConfig, AppServerTurnResult, CodexAppServer, SessionControlChannel,
};
use self::inbox::Inbox;
use self::media::{AttachmentKind, DownloadedAttachments};
use self::session_store::{ConnectSessionStore, ConnectState, DirectProgress, PendingDirect};
use self::weixin::{WeixinClient, WeixinMessage};

pub const DEFAULT_WEIXIN_BASE_URL: &str = "https://ilinkai.weixin.qq.com";
const MAX_INBOUND_MESSAGE_AGE_MS: u64 = 5 * 60 * 1_000;
const FALLBACK_WORKSPACE_NOTICE: &str =
    " 原项目目录不可用，当前为状态目录中的备用空目录，无法访问原项目文件。";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WeixinConnectConfig {
    #[serde(default = "default_weixin_base_url")]
    pub base_url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub allow_from: String,
    #[serde(default)]
    pub allow_outbound_attachments: bool,
    #[serde(default)]
    pub outbound_scope: outbound::OutboundScope,
    #[serde(default)]
    pub route_tag: String,
    #[serde(default)]
    pub work_dir: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub reasoning_effort: String,
    #[serde(default)]
    pub project_id: String,
    #[serde(default = "default_sandbox")]
    pub sandbox: String,
    #[serde(default)]
    pub codex_path: String,
    /// 扫码绑定的本人（只有本人能在微信里用加加）。
    #[serde(default)]
    pub linked_user_id: String,
    /// 联系人没自己选过时的模式：`jiajia`（默认）/ `direct`。
    #[serde(default = "default_mode")]
    pub default_mode: String,
    /// 加加的卡片和提醒在没在对话时也推到微信（默认关）。
    #[serde(default)]
    pub push_to_weixin: bool,
}

impl Default for WeixinConnectConfig {
    fn default() -> Self {
        Self {
            base_url: default_weixin_base_url(),
            token: String::new(),
            account_id: String::new(),
            allow_from: String::new(),
            allow_outbound_attachments: false,
            outbound_scope: Default::default(),
            route_tag: String::new(),
            work_dir: String::new(),
            model: String::new(),
            reasoning_effort: String::new(),
            project_id: String::new(),
            sandbox: default_sandbox(),
            codex_path: String::new(),
            linked_user_id: String::new(),
            default_mode: default_mode(),
            push_to_weixin: false,
        }
    }
}

impl WeixinConnectConfig {
    pub fn normalized(mut self) -> Self {
        self.base_url = self.base_url.trim().trim_end_matches('/').to_string();
        if self.base_url.is_empty() {
            self.base_url = default_weixin_base_url();
        }
        self.token = self.token.trim().to_string();
        self.account_id = self.account_id.trim().to_string();
        self.allow_from = self.allow_from.trim().to_string();
        self.route_tag = self.route_tag.trim().to_string();
        self.work_dir = self.work_dir.trim().to_string();
        self.model = self.model.trim().to_string();
        self.reasoning_effort = self.reasoning_effort.trim().to_string();
        self.project_id = self.project_id.trim().to_string();
        self.sandbox = normalize_sandbox(&self.sandbox);
        self.codex_path = self.codex_path.trim().to_string();
        self.linked_user_id = self.linked_user_id.trim().to_string();
        self.default_mode = jiajia_bridge::PeerMode::parse(&self.default_mode)
            .as_str()
            .to_string();
        self
    }

    fn bridge_settings(&self) -> jiajia_bridge::BridgeSettings {
        jiajia_bridge::BridgeSettings {
            default_mode: jiajia_bridge::PeerMode::parse(&self.default_mode),
            push: self.push_to_weixin,
        }
    }
}

/// 微信连接保留的最近失败消息记录上限（#3278）。
const MAX_RECENT_FAILURES: usize = 50;

/// 单条失败微信消息的脱敏摘要（绝不存储聊天正文）。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WeixinMessageFailure {
    pub peer_id: String,
    pub failed_at_ms: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WeixinConnectStatus {
    pub state: String,
    pub message: String,
    pub account_id: String,
    pub has_token: bool,
    pub last_peer_id: String,
    pub last_message_at_ms: u64,
    pub processed_messages: u64,
    pub failed_messages: u64,
    pub recent_failures: Vec<WeixinMessageFailure>,
}

impl WeixinConnectStatus {
    /// 记录一次处理失败：后续消息成功刷新 `message` 后，计数与失败记录仍保留供查看（#3278）。
    pub fn record_failure(&mut self, peer_id: String, failed_at_ms: u64, reason: String) {
        self.failed_messages = self.failed_messages.saturating_add(1);
        self.recent_failures.insert(
            0,
            WeixinMessageFailure {
                peer_id,
                failed_at_ms,
                reason,
            },
        );
        self.recent_failures.truncate(MAX_RECENT_FAILURES);
    }
}

impl Default for WeixinConnectStatus {
    fn default() -> Self {
        Self {
            state: "stopped".to_string(),
            message: "微信连接未启动。".to_string(),
            account_id: String::new(),
            has_token: false,
            last_peer_id: String::new(),
            last_message_at_ms: 0,
            processed_messages: 0,
            failed_messages: 0,
            recent_failures: Vec::new(),
        }
    }
}

pub type SharedWeixinConnectStatus = Arc<Mutex<WeixinConnectStatus>>;

/// 只在消息边界切换 CLI，避免中断正在执行的回合。
#[derive(Clone)]
pub struct WeixinCodexPath(Arc<Mutex<(String, Option<SessionDefaults>)>>);

#[derive(Clone)]
pub struct SessionDefaults {
    pub model: String,
    pub reasoning_effort: String,
    pub project_id: String,
    pub work_dir: String,
    pub sandbox: String,
    /// 微信默认模式（`jiajia` / `direct`）和「推送到微信」：管理器保存设置后即时生效。
    pub default_mode: String,
    pub push_to_weixin: bool,
}

impl WeixinCodexPath {
    pub fn new(path: &str) -> Self {
        Self(Arc::new(Mutex::new((path.trim().to_string(), None))))
    }

    pub fn set(&self, path: &str) {
        self.0.lock().unwrap_or_else(|error| error.into_inner()).0 = path.trim().to_string();
    }

    pub fn set_defaults(&self, defaults: SessionDefaults) {
        self.0.lock().unwrap_or_else(|error| error.into_inner()).1 = Some(defaults);
    }

    fn apply_defaults(&self, config: &mut WeixinConnectConfig) {
        let saved = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(defaults) = &saved.1 {
            config.model.clone_from(&defaults.model);
            config
                .reasoning_effort
                .clone_from(&defaults.reasoning_effort);
            config.project_id.clone_from(&defaults.project_id);
            config.work_dir.clone_from(&defaults.work_dir);
            config.sandbox = normalize_sandbox(&defaults.sandbox);
            config.default_mode = jiajia_bridge::PeerMode::parse(&defaults.default_mode)
                .as_str()
                .to_string();
            config.push_to_weixin = defaults.push_to_weixin;
        }
    }

    /// 管理器保存过的加加设置；还没保存过（刚启动）时 None，用启动时的配置。
    fn bridge_settings(&self) -> Option<jiajia_bridge::BridgeSettings> {
        let saved = self.0.lock().unwrap_or_else(|error| error.into_inner());
        saved
            .1
            .as_ref()
            .map(|defaults| jiajia_bridge::BridgeSettings {
                default_mode: jiajia_bridge::PeerMode::parse(&defaults.default_mode),
                push: defaults.push_to_weixin,
            })
    }

    /// 专注模式使用同一次保存的目录和项目归属；没保存过时用启动配置。
    fn focus_workspace(&self) -> Option<(String, String)> {
        let saved = self.0.lock().unwrap_or_else(|error| error.into_inner());
        saved.1.as_ref().map(|defaults| {
            (
                defaults.work_dir.trim().to_string(),
                defaults.project_id.clone(),
            )
        })
    }

    fn apply(&self, config: &mut AppServerConfig) -> bool {
        let path = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if config.executable == path.0 {
            return false;
        }
        config.executable.clone_from(&path.0);
        true
    }
}

pub async fn run_weixin_connect(
    config: WeixinConnectConfig,
    stop: Arc<AtomicBool>,
    status: SharedWeixinConnectStatus,
) -> anyhow::Result<()> {
    let codex_path = WeixinCodexPath::new(&config.codex_path);
    run_weixin_connect_with_codex_path(config, stop, status, codex_path).await
}

pub async fn run_weixin_connect_with_codex_path(
    config: WeixinConnectConfig,
    stop: Arc<AtomicBool>,
    status: SharedWeixinConnectStatus,
    codex_path: WeixinCodexPath,
) -> anyhow::Result<()> {
    let outbound = outbound::OutboundPolicy::with_scope(
        config.allow_outbound_attachments,
        &config.allow_from,
        &config.work_dir,
        config.outbound_scope,
        &config.linked_user_id,
    );
    run_weixin_connect_with_outbound(config, stop, status, codex_path, outbound).await
}

pub async fn run_weixin_connect_with_outbound(
    config: WeixinConnectConfig,
    stop: Arc<AtomicBool>,
    status: SharedWeixinConnectStatus,
    codex_path: WeixinCodexPath,
    outbound: outbound::OutboundPolicy,
) -> anyhow::Result<()> {
    let store = ConnectSessionStore::default_for_account(&config.account_id);
    run_weixin_connect_with_store(config, stop, status, codex_path, outbound, store).await
}

async fn run_weixin_connect_with_store(
    config: WeixinConnectConfig,
    stop: Arc<AtomicBool>,
    status: SharedWeixinConnectStatus,
    codex_path: WeixinCodexPath,
    outbound: outbound::OutboundPolicy,
    store: ConnectSessionStore,
) -> anyhow::Result<()> {
    run_weixin_connect_with_jiajia(
        config,
        stop,
        status,
        codex_path,
        outbound,
        store,
        Arc::new(jiajia_bridge::LiveJiajia),
        jiajia_bridge::diagnostic_push_log(),
    )
    .await
}

/// 后台任务的句柄：连接循环不管怎么退出（含 `?` 提前返回）都把它停掉。
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_weixin_connect_with_jiajia(
    config: WeixinConnectConfig,
    stop: Arc<AtomicBool>,
    status: SharedWeixinConnectStatus,
    codex_path: WeixinCodexPath,
    outbound: outbound::OutboundPolicy,
    store: ConnectSessionStore,
    jiajia: Arc<dyn jiajia_bridge::JiajiaPort>,
    push_log: jiajia_bridge::PushLog,
) -> anyhow::Result<()> {
    let mut config = config.normalized();
    if config.token.is_empty() {
        bail!("请先扫码登录微信");
    }
    let work_dir = connection_work_dir(&config, &crate::paths::default_app_state_dir())?;
    let mut state = store.load()?;

    update_status(&status, &config, &state, |current| {
        current.state = "starting".to_string();
        current.message = "正在连接微信网关...".to_string();
        current.account_id = config.account_id.clone();
        current.has_token = true;
    });

    let client = WeixinClient::new(&config.base_url, &config.token, &config.route_tag)?;
    // 微信里的加加：模式、命令、审批在消息进直连流程前处理；加加的回复由后台任务转发。
    let bridge = Arc::new(
        jiajia_bridge::JiajiaBridge::new(
            jiajia,
            client.clone(),
            store.sibling_path("jiajia"),
            jiajia_bridge::owner_peer(&config.linked_user_id, &config.allow_from),
            codex_path.clone(),
            config.bridge_settings(),
            push_log,
        )
        .with_model_defaults(&config.account_id, &config.model, &config.reasoning_effort)
        .with_focus(
            Arc::new(jiajia_bridge::LiveSessions),
            &config.work_dir,
            &config.project_id,
            outbound.clone(),
        ),
    );
    bridge.seed_tokens(&state.context_tokens);
    // 转发器第一次轮询前先核对已保存的直连监听，不能等到下一条微信消息。
    bridge.sync_direct_thread(&state.thread_ids);
    let _forwarder = AbortOnDrop(tokio::spawn(
        Arc::clone(&bridge).run_forwarder(Arc::clone(&stop)),
    ));
    let mut app_config = AppServerConfig {
        executable: config.codex_path.clone(),
        work_dir,
        model: config.model.clone(),
        reasoning_effort: config.reasoning_effort.clone(),
        sandbox: config.sandbox.clone(),
    };
    let mut app_server: Option<CodexAppServer> = None;
    let mut long_poll_timeout_ms = 35_000;
    let mut poll_retrying = true;
    let mut unanswered_polls = 0;
    let mut retry_direct_at = tokio::time::Instant::now();

    while !stop.load(Ordering::SeqCst) {
        if !state.pending_direct.is_empty() && tokio::time::Instant::now() >= retry_direct_at {
            codex_path.apply_defaults(&mut config);
            codex_path.apply(&mut app_config);
            for key in state.pending_direct.keys().cloned().collect::<Vec<_>>() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let peer = state.pending_direct[&key].peer_id.clone();
                outbound.refresh_contacts(&mut config)?;
                if is_allowed_peer(&config.allow_from, &config.linked_user_id, &peer) {
                    tokio::select! {
                        result = direct_delivery::reconcile(&app_config, &mut state, &store, &key) => result?,
                        _ = wait_for_stop(&stop) => break,
                    }
                }
                let delivered = direct_delivery::deliver(
                    &client,
                    &mut state,
                    &store,
                    &key,
                    &stop,
                    &outbound,
                    &mut config,
                )
                .await;
                update_status(&status, &config, &state, |current| {
                    current.last_peer_id = peer.clone();
                    current.last_message_at_ms = now_ms();
                    match delivered {
                        Ok(()) => {
                            current.processed_messages =
                                current.processed_messages.saturating_add(1);
                            current.message = "已补发上次未确认的微信回复。".into();
                        }
                        Err(error) => {
                            let reason = sanitize_failure_reason(&error.to_string());
                            current.message = format!("微信回复补发失败：{reason}");
                            current.record_failure(peer, now_ms(), reason);
                        }
                    }
                });
            }
            retry_direct_at = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            if stop.load(Ordering::SeqCst) {
                break;
            }
        }
        update_status(&status, &config, &state, |_| {});
        let result = tokio::select! {
            biased;
            result = client.get_updates(&state.get_updates_buf, long_poll_timeout_ms) => result,
            _ = wait_for_stop(&stop) => break,
        };
        let (updates, received_at) = match result {
            Ok(Some(updates)) => {
                let received_at = now_ms();
                unanswered_polls = 0;
                if poll_retrying {
                    update_status(&status, &config, &state, |current| {
                        current.state = "running".to_string();
                        current.message = outbound.status_message("微信连接正在运行。");
                    });
                    poll_retrying = false;
                }
                (updates, received_at)
            }
            Ok(None) => {
                unanswered_polls += 1;
                if unanswered_polls >= 2 {
                    poll_retrying = true;
                    update_status(&status, &config, &state, |current| {
                        current.state = "retrying".to_string();
                        current.message = "微信网关暂未响应，正在继续检查连接。".to_string();
                    });
                }
                continue;
            }
            Err(error) => {
                unanswered_polls = 0;
                poll_retrying = true;
                update_status(&status, &config, &state, |current| {
                    current.state = "retrying".to_string();
                    current.message = format!("微信长轮询失败，稍后重试：{error:#}");
                });
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {},
                    _ = wait_for_stop(&stop) => break,
                }
                continue;
            }
        };

        if updates.longpolling_timeout_ms > 0 {
            long_poll_timeout_ms = updates.longpolling_timeout_ms;
        }

        // 同一批只按收件时刻判断一次。中途停止用旧游标重取时，已接收的尾部也不会因排队而过期。
        if accept_batch(&mut state, &updates.messages, received_at) {
            store.save(&state)?;
        }
        for message in updates.messages {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let message_key = message.dedup_key();
            if !message.is_finished_user_message()
                || !state.accepted_batch_keys.contains(&message_key)
                || state.is_processed(&message_key)
                || state.pending_direct.contains_key(&message_key)
            {
                continue;
            }
            codex_path.apply_defaults(&mut config);
            if let Err(error) = outbound.refresh_contacts(&mut config) {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                return Err(error).context("无法核验微信允许联系人");
            }
            // 白名单外的消息以前完全静默：不回复也没有任何提示，
            // 用户无法区分「消息没到」和「被过滤了」。
            if !is_allowed_peer(
                &config.allow_from,
                &config.linked_user_id,
                &message.from_user_id,
            ) {
                state.mark_batch_processed(&message_key);
                update_status(&status, &config, &state, |current| {
                    current.state = "running".to_string();
                    current.message =
                        format!("已忽略来自非白名单发送方的消息：{}", message.from_user_id);
                });
                continue;
            }
            let text = message.text().unwrap_or_default();
            if text.is_empty() && !message.has_attachments() {
                state.mark_batch_processed(&message_key);
                continue;
            }
            if message.context_token.trim().is_empty() {
                update_status(&status, &config, &state, |current| {
                    current.state = "running".to_string();
                    current.message = "收到缺少 context_token 的微信消息，已忽略。".to_string();
                });
                state.mark_batch_processed(&message_key);
                continue;
            }

            state
                .context_tokens
                .insert(message.from_user_id.clone(), message.context_token.clone());
            bridge.sync_direct_thread(&state.thread_ids);
            let routed = tokio::select! {
                routed = bridge.handle_inbound(&message, &text) => routed,
                _ = wait_for_stop(&stop) => break,
            };
            if routed == jiajia_bridge::Inbound::NewDirect {
                state.remove_thread(&message.from_user_id);
                bridge.sync_direct_thread(&state.thread_ids);
            }
            let direct_turn = routed == jiajia_bridge::Inbound::Direct
                && (message.has_attachments()
                    || !matches!(
                        text.trim(),
                        "/reset" | "/reset-session" | "/reset-attachments"
                    ));
            let restoring_workspace = state
                .thread_ids
                .get(&message.from_user_id)
                .and_then(|id| state.thread_work_dirs.get(id).map(|dir| (id, dir)))
                .and_then(|(id, dir)| fallback_target(&config, &state, Some(id), dir))
                .is_some_and(|target| target.is_dir());
            if routed != jiajia_bridge::Inbound::Direct
                || (direct_turn
                    && !restoring_workspace
                    && tokio::select! {
                        handled = bridge.continue_direct(&message, &text, &config, controls::SessionOptionsStore::for_peer(&config.account_id, &message.from_user_id)) => handled,
                        _ = wait_for_stop(&stop) => break,
                    })
            {
                state.mark_batch_processed(&message_key);
                update_status(&status, &config, &state, |current| {
                    current.state = "running".to_string();
                    current.message = outbound.status_message("最近一条微信消息已处理。");
                    current.last_peer_id = message.from_user_id.clone();
                    current.last_message_at_ms = now_ms();
                    current.processed_messages = current.processed_messages.saturating_add(1);
                });
                store.save(&state)?;
                continue;
            }
            if direct_turn {
                tokio::select! {
                    _ = bridge.settle_direct_watch(&message.from_user_id) => {},
                    _ = wait_for_stop(&stop) => break,
                }
            }
            app_config.model.clone_from(&config.model);
            app_config
                .reasoning_effort
                .clone_from(&config.reasoning_effort);
            app_config.sandbox.clone_from(&config.sandbox);
            let work_dir = connection_work_dir(&config, &crate::paths::default_app_state_dir())?;
            let changed_work_dir = app_config.work_dir != work_dir;
            app_config.work_dir = work_dir;
            if codex_path.apply(&mut app_config) || changed_work_dir {
                if let Some(mut server) = app_server.take() {
                    server.close().await;
                }
            }
            let mut typing_ticket = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                client.start_typing(&message.from_user_id, &message.context_token),
            )
            .await
            .ok()
            .and_then(|result| result.ok());
            let mut result = tokio::select! {
                result = process_weixin_message(
                    &client,
                    &app_config,
                    &mut app_server,
                    &mut state,
                    &message,
                    &text,
                    &stop,
                    &outbound,
                    &config,
                    &store,
                ) => result,
                _ = wait_for_stop(&stop) => Err(anyhow::anyhow!("微信连接已停止")),
            };

            if let Some(mut server) = app_server.take() {
                server.close().await;
            }

            let dispatched = state.pending_direct.contains_key(&message_key);
            if dispatched
                && (result.is_ok()
                    || result
                        .as_ref()
                        .is_err_and(|error| error.is::<app_server::TurnFailed>()))
            {
                let delivery = direct_delivery::deliver(
                    &client,
                    &mut state,
                    &store,
                    &message_key,
                    &stop,
                    &outbound,
                    &mut config,
                )
                .await;
                result = result.and(delivery);
            }

            let mut attempted_handoff = false;
            // 仅 resume 明确被拒绝时转交；turn/start 后的错误不能重发。
            if !stop.load(Ordering::SeqCst)
                && result
                    .as_ref()
                    .is_err_and(|error| error.is::<app_server::ActiveWriter>())
                && let Some(thread_id) = state.thread_ids.get(&message.from_user_id)
            {
                attempted_handoff = true;
                let handed_off = bridge
                    .forward_occupied(&message, &text, thread_id, &config)
                    .await;
                if matches!(handed_off, Ok(true)) {
                    // 转交专注成功后输入状态交由 bridge 接管，避免外层立刻熄灭。
                    typing_ticket = None;
                }
                result = handed_off.map(|_| ());
            }

            bridge.sync_direct_thread(&state.thread_ids);
            let stopping = stop.load(Ordering::SeqCst);
            if !stopping || result.is_ok() {
                if !state.pending_direct.contains_key(&message_key) {
                    state.mark_batch_processed(&message_key);
                }
                store.save(&state)?;
                match result {
                    Ok(()) => {
                        if !stopping
                            && direct_turn
                            && !attempted_handoff
                            && let Some(id) = state.thread_ids.get(&message.from_user_id)
                        {
                            bridge.watch_direct(&message.from_user_id, id).await;
                        }
                        update_status(&status, &config, &state, |current| {
                            current.state = "running".to_string();
                            current.message = outbound.status_message("最近一条微信消息已处理。");
                            current.last_peer_id = message.from_user_id.clone();
                            current.last_message_at_ms = now_ms();
                            current.processed_messages =
                                current.processed_messages.saturating_add(1);
                        });
                    }
                    Err(error) => {
                        app_server = None;
                        if !dispatched {
                            let _ = client
                                .send_text_chunks(
                                    &message.from_user_id,
                                    &weixin_failure_reply(&error.to_string()),
                                    &message.context_token,
                                )
                                .await;
                        }
                        let sanitized_reason = sanitize_failure_reason(&error.to_string());
                        update_status(&status, &config, &state, |current| {
                            let failed_at = now_ms();
                            current.state = "running".to_string();
                            current.message = format!("处理微信消息失败：{sanitized_reason}");
                            current.last_peer_id = message.from_user_id.clone();
                            current.last_message_at_ms = failed_at;
                            current.record_failure(
                                message.from_user_id.clone(),
                                failed_at,
                                if sanitized_reason.is_empty() {
                                    "处理失败".to_string()
                                } else {
                                    sanitized_reason.clone()
                                },
                            );
                        });
                    }
                }
            }
            if let Some(typing_ticket) = typing_ticket {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    client.stop_typing(&message.from_user_id, &typing_ticket),
                )
                .await;
            }
            if stop.load(Ordering::SeqCst) {
                app_server = None;
                break;
            }
        }
        // 逐条落盘只记录已处理的消息。中途停止时用旧游标重取整批，再按消息标识跳过已处理项。
        if !stop.load(Ordering::SeqCst) {
            state.complete_batch(updates.get_updates_buf);
        }
        store.save(&state)?;
    }

    if let Some(mut server) = app_server {
        server.close().await;
    }
    update_status(&status, &config, &state, |current| {
        current.state = "stopped".to_string();
        current.message = "微信连接已停止。".to_string();
    });
    Ok(())
}

fn accept_batch(state: &mut ConnectState, messages: &[WeixinMessage], received_at: u64) -> bool {
    let original = state.accepted_batch_keys.len();
    for message in messages {
        if message.is_finished_user_message()
            && !message.is_older_than(received_at, MAX_INBOUND_MESSAGE_AGE_MS)
        {
            let key = message.dedup_key();
            if !state.is_processed(&key) {
                state.accepted_batch_keys.insert(key);
            }
        }
    }
    state.accepted_batch_keys.len() != original
}

fn connection_work_dir(
    config: &WeixinConnectConfig,
    state_dir: &std::path::Path,
) -> anyhow::Result<PathBuf> {
    let work_dir = if config.work_dir.is_empty() {
        std::env::current_dir().context("无法读取当前工作目录")?
    } else {
        PathBuf::from(&config.work_dir)
    };
    if work_dir.is_dir() {
        return Ok(work_dir);
    }
    // 设置可能在连接启动后开启回传；目录降级不能依赖启动时的开关快照。
    let fallback = state_dir.join("weixin-text-workspace");
    std::fs::create_dir_all(&fallback).context("无法创建微信文字连接的临时工作目录")?;
    Ok(fallback)
}

fn fallback_target(
    config: &WeixinConnectConfig,
    state: &ConnectState,
    thread_id: Option<&str>,
    work_dir: &std::path::Path,
) -> Option<PathBuf> {
    let fallback = crate::paths::default_app_state_dir().join("weixin-text-workspace");
    if work_dir != fallback
        && (work_dir.file_name() != fallback.file_name()
            || work_dir.canonicalize().ok()? != fallback.canonicalize().ok()?)
    {
        return None;
    }
    if let Some(target) = thread_id.and_then(|id| state.fallback_targets.get(id)) {
        return Some(target.clone());
    }
    // 旧版只记下了备用目录，按连接设置补齐原目标。
    if config.work_dir.is_empty() {
        return None;
    }
    let target = std::path::absolute(&config.work_dir).ok()?;
    (target != fallback).then_some(target)
}

struct PreparedWeixinInput {
    prompt: String,
    image_paths: Vec<PathBuf>,
    warnings: Vec<String>,
    _inbox: Option<Inbox>,
}

fn attachment_turn_input(
    text: &str,
    downloaded: &DownloadedAttachments,
) -> anyhow::Result<(String, Vec<PathBuf>)> {
    if downloaded.attachments.is_empty() {
        if text.trim().is_empty() {
            bail!(
                "微信附件接收失败：{}",
                downloaded
                    .warnings
                    .first()
                    .map(String::as_str)
                    .unwrap_or("没有可用附件")
            );
        }
        return Ok((text.to_owned(), Vec::new()));
    }
    let mut prompt = if text.trim().is_empty() {
        "请查看本条微信消息中的附件。".to_string()
    } else {
        text.to_owned()
    };
    prompt.push_str("\n\n微信附件已保存到本地，附件路径如下：");
    let mut image_paths = Vec::new();
    for attachment in &downloaded.attachments {
        let label = match attachment.kind {
            AttachmentKind::Image => {
                image_paths.push(attachment.path.clone());
                "图片"
            }
            AttachmentKind::File => "文件",
        };
        // 引号和控制字符按 JSON 转义，文件名不能伪造额外的提示行。
        let path = serde_json::to_string(&attachment.path.to_string_lossy())?;
        prompt.push_str(&format!("\n- {label}：{path}"));
    }
    Ok((prompt, image_paths))
}

async fn prepare_weixin_input(
    client: &WeixinClient,
    work_dir: &std::path::Path,
    message: &WeixinMessage,
    text: &str,
) -> anyhow::Result<PreparedWeixinInput> {
    let (inbox, downloaded) = if message.has_attachments() {
        match Inbox::create(work_dir) {
            Ok(inbox) => {
                let downloaded = client.download_attachments(message, &inbox).await;
                (Some(inbox), downloaded)
            }
            Err(_) => (
                None,
                DownloadedAttachments {
                    warnings: vec!["无法准备微信附件收件目录".into()],
                    ..Default::default()
                },
            ),
        }
    } else {
        (None, DownloadedAttachments::default())
    };
    let (prompt, image_paths) = attachment_turn_input(text, &downloaded)?;
    Ok(PreparedWeixinInput {
        prompt,
        image_paths,
        warnings: downloaded.warnings,
        _inbox: inbox,
    })
}

async fn wait_for_stop(stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

// 目录可被管理器显式迁移。每次恢复都核对原生线程，连接默认目录只影响新会话。
async fn read_thread_work_dir(
    server: &mut CodexAppServer,
    thread_id: &str,
) -> anyhow::Result<PathBuf> {
    let result = server
        .api_request(
            "thread/read",
            serde_json::json!({"threadId":thread_id,"includeTurns":false}),
        )
        .await
        .context("无法读取原会话工作目录，未发送消息。请稍后重试或发送 /reset 新开直连会话")?;
    let thread = &result["thread"];
    if thread["id"] != thread_id {
        bail!("读取的会话与原会话不匹配，未发送消息。请重试或发送 /reset 新开直连会话");
    }
    let path = PathBuf::from(thread["cwd"].as_str().unwrap_or_default());
    if !path.is_absolute() {
        bail!("原会话工作目录不可用，未发送消息。请恢复该目录或发送 /reset 新开直连会话");
    }
    Ok(path)
}

async fn process_weixin_message(
    client: &WeixinClient,
    app_config: &AppServerConfig,
    app_server: &mut Option<CodexAppServer>,
    state: &mut ConnectState,
    message: &WeixinMessage,
    text: &str,
    stop: &AtomicBool,
    outbound: &outbound::OutboundPolicy,
    connection: &WeixinConnectConfig,
    store: &ConnectSessionStore,
) -> anyhow::Result<()> {
    let options_store =
        controls::SessionOptionsStore::for_peer(&connection.account_id, &message.from_user_id);
    if !message.has_attachments() && matches!(text.trim(), "/reset" | "/reset-session") {
        options_store.request_reset()?;
        state.remove_thread(&message.from_user_id);
        state.completed_resets.remove(&message.from_user_id);
        store.save(state)?;
        if let Some(mut server) = app_server.take() {
            server.close().await;
        }
        return client
            .send_text_chunks(
                &message.from_user_id,
                "已重置直连会话，原会话历史保留。\n模型和推理强度已恢复为微信连接的默认设置。\n下次直连时将新开会话。",
                &message.context_token,
            )
            .await;
    }
    let permit_for = |work_dir: &std::path::Path| {
        outbound
            .permit(&message.from_user_id)
            .ok()
            .filter(|permit| {
                permit.all_files()
                    || work_dir.canonicalize().ok().as_ref() == Some(&permit.workspace)
            })
    };
    if !message.has_attachments() && text.trim() == "/reset-attachments" {
        let reply = if permit_for(&app_config.work_dir).is_some() {
            state.remove_thread(&message.from_user_id);
            "已重置直连会话，原会话历史保留。\n下次直连时将新开支持附件回传的会话。"
        } else {
            "请先开启 AI 附件回传，确认允许的微信用户和回传范围，再发送 /reset-attachments。"
        };
        return client
            .send_text_chunks(&message.from_user_id, reply, &message.context_token)
            .await;
    }
    let options = options_store.load()?;
    let mut app_config = app_config.clone();
    let reset_pending = options
        .reset_request
        .as_ref()
        .is_some_and(|request| state.completed_resets.get(&message.from_user_id) != Some(request));
    let mut saved_thread_id = (!reset_pending)
        .then(|| saved_thread_id(state, &message.from_user_id))
        .flatten();
    if let Some(reason) = local_model_endpoint_unreachable_reason().await {
        bail!("{reason}");
    }
    if app_server
        .as_ref()
        .map(|server| !server.is_running())
        .unwrap_or(true)
    {
        *app_server = Some(CodexAppServer::start(app_config.clone()).await?);
    }
    let server = app_server.as_mut().context("Codex app-server 未启动")?;
    if let Some(thread_id) = saved_thread_id.as_deref() {
        app_config.work_dir = read_thread_work_dir(server, thread_id).await?;
    }
    let mut temporary_target = fallback_target(
        connection,
        state,
        saved_thread_id.as_deref(),
        &app_config.work_dir,
    );
    let restored_target = temporary_target.take_if(|target| target.is_dir());
    let restored_other_project = restored_target
        .as_ref()
        .is_some_and(|target| target != std::path::Path::new(&connection.work_dir));
    if let Some(target) = restored_target {
        // 临时线程没有项目附件工具。保留它的历史，在原目录新建具备当前授权的会话。
        app_config.work_dir = target;
        saved_thread_id = None;
    }
    let project =
        if saved_thread_id.is_some() || temporary_target.is_some() || restored_other_project {
            None
        } else {
            projects::resolve_project(server, &connection.project_id)
                .await
                .context("读取所选工作项目失败，未创建会话；请检查项目选择后重试")?
        };
    if connection.work_dir.is_empty()
        && let Some(path) = project.as_ref().and_then(|project| {
            project["roots"]
                .as_array()
                .and_then(|roots| roots.first())
                .and_then(|root| root["path"].as_str())
        })
    {
        app_config.work_dir = PathBuf::from(path);
    }
    if !app_config.work_dir.is_dir() {
        if saved_thread_id.is_some() {
            bail!("原会话工作目录不可用，未发送消息。请恢复该目录或发送 /reset 新开直连会话");
        }
        bail!("工作项目目录不可用");
    }
    app_config.work_dir = std::path::absolute(&app_config.work_dir)?;
    let permit = if temporary_target.is_some() {
        None
    } else {
        permit_for(&app_config.work_dir)
    };
    let allow_attachments = permit.as_ref().is_some_and(|permit| permit.check().is_ok());
    let config_response = server
        .api_request(
            "config/read",
            serde_json::json!({"includeLayers":false,"cwd":app_config.work_dir}),
        )
        .await
        .unwrap_or_default();
    let native = &config_response["config"];
    let mut defaults = controls::SessionOptions {
        model: if app_config.model.is_empty() {
            native["model"].as_str().unwrap_or_default().to_string()
        } else {
            app_config.model.clone()
        },
        reasoning_effort: if app_config.reasoning_effort.is_empty() {
            native["model_reasoning_effort"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        } else {
            app_config.reasoning_effort.clone()
        },
        reset_request: None,
    };
    let mut catalog = server.model_catalog().await;
    let unresolved = options.resolve(&defaults, &catalog);
    if defaults.model.is_empty()
        || unresolved.model.is_empty()
        || unresolved.reasoning_effort.is_empty()
    {
        let models = server
            .api_request("model/list", serde_json::json!({"includeHidden":true}))
            .await
            .unwrap_or_default();
        controls::apply_native_model_defaults(&mut defaults, &mut catalog, &models);
    }
    let (effective, recovered_options) = options.resolve_for_turn(&defaults, &catalog);
    if recovered_options {
        client
            .send_text_chunks(
                &message.from_user_id,
                "已保存的模型或推理强度在当前配置下不可用，本条消息改用连接默认设置。发送 /reset 可清除覆盖值并重置当前微信会话。",
                &message.context_token,
            )
            .await?;
    }
    app_config.model = effective.model;
    app_config.reasoning_effort = effective.reasoning_effort;
    server.set_session_config(&app_config);
    let thread_id = server
        .prepare_thread_in_project_with_attachments(
            saved_thread_id.as_deref(),
            project.as_ref().and_then(|value| value["id"].as_str()),
            allow_attachments,
        )
        .await
        .map_err(|error| {
            if error.is::<app_server::ActiveWriter>() {
                return error;
            }
            anyhow::anyhow!(
                "无法准备微信会话，原映射已保留：{error}；可发送 /reset 重置当前微信会话后重试"
            )
        })?;
    state.bind_thread(&message.from_user_id, &thread_id, &app_config.work_dir);
    if let Some(target) = temporary_target {
        state.fallback_targets.insert(thread_id.clone(), target);
    }
    if let Some(request) = &options.reset_request {
        state
            .completed_resets
            .insert(message.from_user_id.clone(), request.clone());
    }
    store.save(state)?;
    if let Some(request) = &options.reset_request {
        options_store.complete_reset(request)?;
    }
    if let Some(project) = &project {
        let _ = server
            .api_request(
                "thread/metadata/update",
                serde_json::json!({
                    "threadId":thread_id,"projectId":project["id"]
                }),
            )
            .await;
    }
    let _ = desktop_sync::record(&thread_id, project.as_ref());

    let input = tokio::select! {
        input = prepare_weixin_input(client, &app_config.work_dir, message, text) => input?,
        _ = wait_for_stop(stop) => bail!("微信连接已停止"),
    };
    if stop.load(Ordering::SeqCst) {
        bail!("微信连接已停止");
    }
    let key = message.dedup_key();
    state.pending_direct.insert(
        key.clone(),
        PendingDirect {
            peer_id: message.from_user_id.clone(),
            context_token: message.context_token.clone(),
            progress: DirectProgress::Dispatched {
                thread_id: thread_id.clone(),
                turn_id: None,
                model: app_config.model.clone(),
                work_dir: app_config.work_dir.clone(),
                warnings: input.warnings.clone(),
            },
        },
    );
    store.save(state)?;
    let turn_result = {
        let mut on_started = |id: &str| {
            let pending = state
                .pending_direct
                .get_mut(&key)
                .context("找不到已派发的微信请求")?;
            if let DirectProgress::Dispatched { turn_id, .. } = &mut pending.progress {
                *turn_id = Some(id.to_owned());
                store.save(state)?;
            }
            Ok(())
        };
        let turn = server.run_turn_with_reply_and_controls(
            &thread_id,
            &input.prompt,
            &input.image_paths,
            Some(app_server::WeixinReplyChannel {
                client,
                peer: &message.from_user_id,
                context_token: &message.context_token,
                permit,
                on_started: Some(&mut on_started),
            }),
            Some(SessionControlChannel {
                options_store: &options_store,
                defaults: &defaults,
            }),
        );
        tokio::select! {
            result = turn => result,
            _ = wait_for_stop(stop) => bail!("微信连接已停止"),
        }
    };
    let (reply, result) = match turn_result {
        Ok(turn) => (
            direct_delivery::final_reply(&turn, &app_config.work_dir, &input.warnings),
            Ok(()),
        ),
        Err(error) if error.is::<app_server::TurnFailed>() => {
            (weixin_failure_reply(&error.to_string()), Err(error))
        }
        Err(error) => return Err(error),
    };
    state
        .pending_direct
        .get_mut(&key)
        .context("找不到已完成的微信请求")?
        .progress = DirectProgress::reply(reply);
    store.save(state)?;
    let _ = desktop_sync::record(&thread_id, project.as_ref());
    result
}

fn saved_thread_id(state: &ConnectState, peer: &str) -> Option<String> {
    state.thread_ids.get(peer).cloned()
}

fn append_reply_footer(
    reply: &str,
    turn: &AppServerTurnResult,
    work_dir: &std::path::Path,
) -> String {
    let model = if turn.model.trim().is_empty() {
        "Codex"
    } else {
        turn.model.trim()
    };
    let context = match (turn.usage.context_used, turn.usage.context_window) {
        (Some(used), Some(window)) if window > 0 => {
            let percent = ((used as f64 / window as f64) * 100.0).round() as u64;
            format!("ctx {}%", percent.min(100))
        }
        _ => "ctx --".to_string(),
    };
    format!(
        "{}\n\n{} · {}\n{}",
        reply.trim(),
        model,
        context,
        compact_work_dir(work_dir)
    )
}

fn compact_work_dir(work_dir: &std::path::Path) -> String {
    let work_dir = crate::paths::strip_verbatim_prefix(work_dir);
    if let Some(dirs) = crate::user_dirs::BaseDirs::new() {
        let home = dirs.home_dir();
        if work_dir == home {
            return "~".to_string();
        }
        if let Ok(relative) = work_dir.strip_prefix(home) {
            return format!("~/{}", relative.to_string_lossy().replace('\\', "/"));
        }
    }
    work_dir.to_string_lossy().into_owned()
}

/// 提取脱敏后的单行失败原因：隐去用户家目录并截断，不包含聊天正文或长堆栈（#2349、#3278）。
fn sanitize_failure_reason(error: &str) -> String {
    const MAX_REASON_CHARS: usize = 160;
    let mut reason = error
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string();
    for key in ["USERPROFILE", "HOME"] {
        if let Some(home) = std::env::var_os(key) {
            let home = home.to_string_lossy().to_string();
            if home.len() > 1 {
                reason = reason.replace(&home, "~");
            }
        }
    }
    if reason.chars().count() > MAX_REASON_CHARS {
        reason = reason.chars().take(MAX_REASON_CHARS).collect::<String>() + "…";
    }
    reason
}

/// 微信端收到的失败回复要带上原因：过去只有一句「处理失败」，用户必须回到电脑上
/// 打开管理器才知道是 CLI 路径、登录态还是上游错误（#2349）。
/// 只取首行、隐去用户目录并截断，避免把长堆栈或本机路径整段发到聊天里。
fn weixin_failure_reply(error: &str) -> String {
    let reason = sanitize_failure_reason(error);
    if reason.is_empty() {
        "Codex 处理失败，请在 Codex++ 管理器中查看连接状态。".to_string()
    } else {
        format!("Codex 处理失败：{reason}\n详情请在 Codex++ 管理器中查看连接状态。")
    }
}

fn is_allowed_peer(allow_from: &str, linked_user_id: &str, peer: &str) -> bool {
    let peer = peer.trim();
    if peer.is_empty() {
        return false;
    }
    let allow_from = allow_from.trim();
    if allow_from.is_empty() {
        let linked = linked_user_id.trim();
        return !linked.is_empty() && linked == peer;
    }
    allow_from == "*"
        || allow_from
            .split(',')
            .map(str::trim)
            .any(|allowed| !allowed.is_empty() && allowed == peer)
}

/// 模型流量若走本地代理（config.toml 的 openai_base_url 指向 127.0.0.1，
/// 由 Codex++ 的单模型路由写入），该代理只随从 Codex++ 启动的桌面版存在。
/// 提前探测，避免 turn 失败后只剩一句模糊的「处理失败」。
async fn local_model_endpoint_unreachable_reason() -> Option<String> {
    let base_url =
        std::fs::read_to_string(crate::relay_config::default_codex_home_dir().join("config.toml"))
            .ok()
            .and_then(|contents| {
                crate::relay_config::root_key_string(&contents, "openai_base_url")
            })?;
    let (host, port) = localhost_endpoint(&base_url)?;
    let connect = tokio::net::TcpStream::connect((host.as_str(), port));
    if tokio::time::timeout(std::time::Duration::from_millis(300), connect)
        .await
        .is_ok_and(|result| result.is_ok())
    {
        return None;
    }
    Some(
        "Codex 桌面版当前未运行，微信连接暂时无法调用模型。\
         请先从 Codex++ 启动 Codex 桌面版后重试。"
            .to_string(),
    )
}

/// 只对「本地回环 + 显式端口」的 base_url 预检；
/// 直连中转站或未带端口的地址不属于桌面版代理，返回 None 表示跳过。
fn localhost_endpoint(base_url: &str) -> Option<(String, u16)> {
    let url = reqwest::Url::parse(base_url.trim()).ok()?;
    let host = url.host_str()?;
    if host != "127.0.0.1" && host != "localhost" {
        return None;
    }
    Some((host.to_string(), url.port()?))
}

fn normalize_sandbox(value: &str) -> String {
    match value.trim() {
        "workspace-write" => "workspace-write",
        "danger-full-access" => "danger-full-access",
        _ => "read-only",
    }
    .to_string()
}

fn default_weixin_base_url() -> String {
    DEFAULT_WEIXIN_BASE_URL.to_string()
}

fn default_sandbox() -> String {
    "read-only".to_string()
}

fn default_mode() -> String {
    "jiajia".to_string()
}

fn update_status(
    status: &SharedWeixinConnectStatus,
    config: &WeixinConnectConfig,
    state: &ConnectState,
    update: impl FnOnce(&mut WeixinConnectStatus),
) {
    if let Ok(mut current) = status.lock() {
        update(&mut current);
        current.message = current
            .message
            .trim_end_matches(FALLBACK_WORKSPACE_NOTICE)
            .to_string();
        let using_fallback = match state.thread_ids.get(&current.last_peer_id) {
            Some(id) => state.fallback_targets.contains_key(id),
            None => !config.work_dir.is_empty() && !std::path::Path::new(&config.work_dir).is_dir(),
        };
        if current.state != "stopped" && using_fallback {
            current.message.push_str(FALLBACK_WORKSPACE_NOTICE);
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_input_keeps_caption_and_file_paths_with_only_images_in_local_image_input() {
        let image = PathBuf::from("workspace/inbox/image.png");
        let file = PathBuf::from("workspace/inbox/report.txt");
        let downloaded = DownloadedAttachments {
            text_files: Vec::new(),
            unreadable_text_files: Vec::new(),
            attachments: vec![
                media::LocalAttachment {
                    path: image.clone(),
                    kind: AttachmentKind::Image,
                },
                media::LocalAttachment {
                    path: file.clone(),
                    kind: AttachmentKind::File,
                },
            ],
            warnings: vec!["one attachment failed".into()],
        };
        let (prompt, images) = attachment_turn_input("keep caption", &downloaded).unwrap();
        assert!(prompt.starts_with("keep caption\n"));
        assert!(prompt.contains(&serde_json::to_string(&file.to_string_lossy()).unwrap()));
        assert!(prompt.contains(&serde_json::to_string(&image.to_string_lossy()).unwrap()));
        assert!(!prompt.contains("one attachment failed"));
        assert_eq!(images, [image]);
        assert!(
            attachment_turn_input("", &downloaded)
                .unwrap()
                .0
                .contains("请查看")
        );
        let failed = DownloadedAttachments {
            warnings: vec!["附件 1：下载失败".into()],
            ..Default::default()
        };
        assert_eq!(
            attachment_turn_input("original text", &failed).unwrap(),
            ("original text".into(), vec![])
        );
        assert!(
            attachment_turn_input("", &failed)
                .unwrap_err()
                .to_string()
                .contains("下载失败")
        );
    }

    #[tokio::test]
    async fn prepare_inbound_handles_media_only_partial_failure_and_text_without_starting_a_server()
    {
        use serde_json::json;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

        let cdn = MockServer::start().await;
        Mock::given(path("/image"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"\x89PNG\r\n\x1a\nfixture"))
            .mount(&cdn)
            .await;
        let client = WeixinClient::new(&cdn.uri(), "test-token", "test-route")
            .unwrap()
            .with_media_base_url(&cdn.uri())
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let message: WeixinMessage = serde_json::from_value(json!({
            "item_list":[{"type":2,"image_item":{"url":format!("{}/image",cdn.uri())}}]
        }))
        .unwrap();
        assert!(message.text().is_none() && message.has_attachments());
        let input = prepare_weixin_input(&client, root.path(), &message, "")
            .await
            .unwrap();
        assert_eq!(input.image_paths.len(), 1);
        assert_eq!(
            std::fs::read(&input.image_paths[0]).unwrap(),
            b"\x89PNG\r\n\x1a\nfixture"
        );
        assert!(input.warnings.is_empty());
        assert!(input._inbox.is_some());

        let message: WeixinMessage = serde_json::from_value(json!({
            "item_list":[
                {"type":2,"image_item":{"url":format!("{}/image",cdn.uri())}},
                {"type":4,"file_item":{}}
            ]
        }))
        .unwrap();
        let partial = prepare_weixin_input(&client, root.path(), &message, "caption")
            .await
            .unwrap();
        assert!(partial.prompt.starts_with("caption\n"));
        assert_eq!(partial.image_paths.len(), 1);
        assert_eq!(partial.warnings.len(), 1);

        let invalid = root.path().join("not-a-directory");
        std::fs::write(&invalid, b"keep").unwrap();
        let failed = prepare_weixin_input(&client, &invalid, &message, "keep text")
            .await
            .unwrap();
        assert_eq!(failed.prompt, "keep text");
        assert_eq!(failed.warnings, ["无法准备微信附件收件目录"]);
        assert!(failed.image_paths.is_empty());
        assert!(
            prepare_weixin_input(&client, &invalid, &message, "")
                .await
                .is_err()
        );

        let plain: WeixinMessage = serde_json::from_value(json!({"item_list":[]})).unwrap();
        let text_only = prepare_weixin_input(&client, root.path(), &plain, "plain text")
            .await
            .unwrap();
        assert_eq!(text_only.prompt, "plain text");
        assert!(text_only._inbox.is_none());
        assert!(text_only.image_paths.is_empty());
    }

    #[test]
    fn defaults_are_reloaded_only_at_message_boundaries_and_original_thread_wins() {
        let runtime = WeixinCodexPath::new("codex");
        let mut config = WeixinConnectConfig::default();
        runtime.set_defaults(SessionDefaults {
            model: "next-model".into(),
            reasoning_effort: "low".into(),
            project_id: "project-2".into(),
            work_dir: "next-workspace".into(),
            sandbox: "workspace-write".into(),
            default_mode: "direct".into(),
            push_to_weixin: true,
        });
        assert!(config.model.is_empty());
        runtime.apply_defaults(&mut config);
        assert_eq!(config.model, "next-model");
        assert_eq!(config.reasoning_effort, "low");
        assert_eq!(config.project_id, "project-2");
        assert_eq!(config.work_dir, "next-workspace");
        assert_eq!(config.sandbox, "workspace-write");
        assert_eq!(config.default_mode, "direct");
        assert!(config.push_to_weixin);
        let mut state = ConnectState::default();
        state.thread_ids.insert("peer".into(), "original".into());
        assert_eq!(saved_thread_id(&state, "peer").as_deref(), Some("original"));
        assert_eq!(saved_thread_id(&state, "other"), None);
    }

    #[test]
    fn saved_cli_path_replaces_startup_path_at_next_message() {
        let path = WeixinCodexPath::new("missing-codex");
        let runtime_path = path.clone();
        let mut config = AppServerConfig {
            executable: "missing-codex".to_string(),
            work_dir: PathBuf::from("."),
            model: "test-model".to_string(),
            reasoning_effort: String::new(),
            sandbox: "read-only".to_string(),
        };
        assert!(!runtime_path.apply(&mut config));
        path.set(" C:/new/codex.exe ");
        assert_eq!(config.executable, "missing-codex");
        assert!(runtime_path.apply(&mut config));
        assert_eq!(config.executable, "C:/new/codex.exe");
        assert_eq!(config.model, "test-model");
        assert!(!runtime_path.apply(&mut config));
        path.set("   ");
        assert!(runtime_path.apply(&mut config));
        assert_eq!(config.executable, "");
    }

    #[tokio::test]
    async fn unavailable_attachment_workspace_keeps_text_input_and_recovers_when_restored() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let config = WeixinConnectConfig {
            allow_outbound_attachments: false,
            allow_from: "peer".into(),
            work_dir: workspace.to_str().unwrap().into(),
            ..Default::default()
        };
        let state_dir = root.path().join("state");
        assert_eq!(connection_work_dir(&config, &state_dir).unwrap(), workspace);
        let policy = outbound::OutboundPolicy::new(false, "peer", &config.work_dir);
        assert!(policy.permit("peer").is_err());
        policy.set(true, "peer", &config.work_dir);
        assert!(policy.permit("peer").is_ok());
        std::fs::rename(&workspace, root.path().join("moved-workspace")).unwrap();
        let fallback = connection_work_dir(&config, &state_dir).unwrap();
        assert_eq!(fallback, state_dir.join("weixin-text-workspace"));
        assert!(fallback.is_dir());
        assert!(
            !workspace.exists(),
            "the unavailable workspace must not be recreated"
        );
        assert!(
            !config.allow_outbound_attachments,
            "runtime permission must not rewrite the startup snapshot"
        );
        assert!(policy.permit("peer").is_err());
        assert!(
            policy
                .status_message("running")
                .contains("附件回传暂不可用")
        );
        let client = WeixinClient::new("http://127.0.0.1:1", "test", "").unwrap();
        let message: WeixinMessage =
            serde_json::from_value(serde_json::json!({"item_list":[]})).unwrap();
        let input = prepare_weixin_input(&client, &fallback, &message, "still text")
            .await
            .unwrap();
        assert_eq!(input.prompt, "still text");
        assert!(input._inbox.is_none());
        std::fs::create_dir(&workspace).unwrap();
        assert_eq!(connection_work_dir(&config, &state_dir).unwrap(), workspace);
        assert!(policy.permit("peer").is_ok());
        assert_eq!(policy.status_message("running"), "running");
    }

    #[test]
    fn fallback_workspace_status_without_attachments_clears_when_directory_recovers() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("unavailable-workspace");
        let config = WeixinConnectConfig {
            work_dir: workspace.to_str().unwrap().into(),
            ..Default::default()
        };
        assert!(!config.allow_outbound_attachments);
        let fallback = connection_work_dir(&config, &root.path().join("state")).unwrap();
        assert!(fallback.is_dir());
        assert!(!workspace.exists());
        let status = Arc::new(Mutex::new(WeixinConnectStatus::default()));
        for state in ["starting", "running", "retrying"] {
            update_status(&status, &config, &ConnectState::default(), |current| {
                current.state = state.into();
                current.message = "text-ready".into();
            });
            let message = status.lock().unwrap().message.clone();
            assert!(message.starts_with("text-ready"));
            assert!(message.contains("原项目目录不可用"));
            assert!(message.contains("备用空目录"));
            update_status(&status, &config, &ConnectState::default(), |_| {});
            assert_eq!(status.lock().unwrap().message, message);
        }
        std::fs::create_dir(&workspace).unwrap();
        assert_eq!(
            connection_work_dir(&config, &root.path().join("state")).unwrap(),
            workspace,
        );
        update_status(&status, &config, &ConnectState::default(), |_| {});
        assert_eq!(status.lock().unwrap().message, "text-ready");
    }

    #[tokio::test]
    async fn outbound_reset_is_explicit_authorized_and_keeps_other_contact_history() {
        use serde_json::json;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
        let api = MockServer::start().await;
        Mock::given(path("/ilink/bot/sendmessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ret":0})))
            .mount(&api)
            .await;
        let client = WeixinClient::new(&api.uri(), "fixture", "").unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let config = AppServerConfig {
            executable: "unused".into(),
            work_dir: workspace.path().to_path_buf(),
            model: String::new(),
            reasoning_effort: String::new(),
            sandbox: "read-only".into(),
        };
        let policy =
            outbound::OutboundPolicy::new(false, "peer", workspace.path().to_str().unwrap());
        let connection = WeixinConnectConfig {
            account_id: "fixture".into(),
            work_dir: workspace.path().display().to_string(),
            ..Default::default()
        };
        let store = ConnectSessionStore::new(workspace.path().join("connect-state.json"));
        let mut state = ConnectState::default();
        state.bind_thread("peer", "original", workspace.path());
        state.bind_thread("other", "other-history", workspace.path());
        let message: WeixinMessage = serde_json::from_value(json!({
            "from_user_id":"peer", "context_token":"context"
        }))
        .unwrap();
        let stop = AtomicBool::new(false);
        let mut server = None;
        process_weixin_message(
            &client,
            &config,
            &mut server,
            &mut state,
            &message,
            "/reset-attachments",
            &stop,
            &policy,
            &connection,
            &store,
        )
        .await
        .unwrap();
        assert_eq!(state.thread_ids["peer"], "original");
        assert_eq!(state.thread_work_dirs["original"], workspace.path());
        policy.set(true, "peer", workspace.path().to_str().unwrap());
        process_weixin_message(
            &client,
            &config,
            &mut server,
            &mut state,
            &message,
            "/reset-attachments",
            &stop,
            &policy,
            &connection,
            &store,
        )
        .await
        .unwrap();
        assert!(!state.thread_ids.contains_key("peer"));
        assert!(!state.thread_work_dirs.contains_key("original"));
        assert_eq!(state.thread_ids["other"], "other-history");
        assert_eq!(state.thread_work_dirs["other-history"], workspace.path());
        assert!(server.is_none());
        let requests = api.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let denied: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        let accepted: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert!(
            denied["msg"]["item_list"][0]["text_item"]["text"]
                .as_str()
                .unwrap()
                .contains("请先开启")
        );
        assert!(
            accepted["msg"]["item_list"][0]["text_item"]["text"]
                .as_str()
                .unwrap()
                .contains("原会话历史保留")
        );
    }

    #[test]
    fn weixin_failure_reply_carries_a_short_first_line_reason() {
        let reply =
            weixin_failure_reply("app-server 启动失败：拒绝访问\nstack line 1\nstack line 2");
        assert!(reply.contains("app-server 启动失败：拒绝访问"), "{reply}");
        assert!(!reply.contains("stack line"), "{reply}");
        let long = "x".repeat(500);
        let reply = weixin_failure_reply(&long);
        assert!(reply.chars().count() < 260, "{reply}");
        assert!(reply.contains('…'));
        assert_eq!(
            weixin_failure_reply("  \n "),
            "Codex 处理失败，请在 Codex++ 管理器中查看连接状态。"
        );
    }

    #[test]
    fn allow_from_supports_wildcard_and_comma_separated_ids() {
        assert!(!is_allowed_peer("", "", "a@im.wechat"));
        assert!(is_allowed_peer("", "a@im.wechat", "a@im.wechat"));
        assert!(!is_allowed_peer("", "a@im.wechat", "b@im.wechat"));
        assert!(is_allowed_peer("*", "", "a@im.wechat"));
        assert!(is_allowed_peer(
            "a@im.wechat, b@im.wechat",
            "",
            "b@im.wechat"
        ));
        assert!(!is_allowed_peer("a@im.wechat", "", "b@im.wechat"));
    }

    #[test]
    fn admitted_batch_tail_survives_queue_delay_and_restart() {
        let root = tempfile::tempdir().unwrap();
        let store = ConnectSessionStore::new(root.path().join("state.json"));
        let received = MAX_INBOUND_MESSAGE_AGE_MS + 100;
        let messages: Vec<WeixinMessage> = [101, 100, 99].into_iter().map(|created| {
            serde_json::from_value(serde_json::json!({
                "from_user_id":"peer", "message_type":1, "message_state":2, "create_time_ms":created,
            })).unwrap()
        }).collect();
        let mut state = ConnectState::default();
        assert!(accept_batch(&mut state, &messages, received));
        state.mark_batch_processed(messages[0].dedup_key());
        store.save(&state).unwrap();
        let mut resumed = store.load().unwrap();
        assert!(!accept_batch(&mut resumed, &messages, received + 600_000));
        assert!(
            resumed
                .accepted_batch_keys
                .contains(&messages[1].dedup_key())
        );
        assert!(
            !resumed
                .accepted_batch_keys
                .contains(&messages[2].dedup_key())
        );
        resumed.complete_batch("after".into());
        assert!(resumed.accepted_batch_keys.is_empty());
    }

    #[tokio::test]
    async fn committed_contact_changes_apply_before_filtering_the_next_message() {
        use crate::settings::{BackendSettings, SettingsStore};
        use serde_json::{Value, json};
        use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::path};

        let root = tempfile::tempdir().unwrap();
        let settings = SettingsStore::new(root.path().join("settings.json"));
        let api = MockServer::start().await;
        let stop = Arc::new(AtomicBool::new(false));
        let config = WeixinConnectConfig {
            token: "fixture".into(),
            base_url: api.uri(),
            account_id: "test-account".into(),
            linked_user_id: "owner".into(),
            allow_from: "owner".into(),
            work_dir: root.path().display().to_string(),
            codex_path: root.path().join("must-not-spawn").display().to_string(),
            ..Default::default()
        };
        settings
            .save(&BackendSettings {
                weixin_connect_enabled: true,
                weixin_connect_token: config.token.clone(),
                weixin_connect_base_url: config.base_url.clone(),
                weixin_connect_account_id: config.account_id.clone(),
                weixin_connect_linked_user_id: config.linked_user_id.clone(),
                weixin_connect_allow_from: config.allow_from.clone(),
                ..Default::default()
            })
            .unwrap();
        let outbound = settings
            .weixin_outbound_policy(&config, stop.clone())
            .unwrap();
        let finish = stop.clone();
        Mock::given(path("/ilink/bot/getupdates"))
            .respond_with(move |req: &Request| {
                let body: Value = serde_json::from_slice(&req.body).unwrap();
                let (next, allowed) = match body["get_updates_buf"].as_str().unwrap() {
                    "" => ("one", "owner,peer"),
                    "one" => ("two", "owner"),
                    _ => {
                        finish.store(true, Ordering::SeqCst);
                        return ResponseTemplate::new(200).set_body_json(json!({}));
                    }
                };
                settings
                    .update(json!({"weixinConnectAllowFrom":allowed}))
                    .unwrap();
                ResponseTemplate::new(200).set_body_json(json!({
                    "get_updates_buf":next, "msgs":[{
                        "from_user_id":"peer", "client_id":next, "context_token":next,
                        "message_type":1, "message_state":2,
                        "item_list":[{"type":1,"text_item":{"text":"/help"}}],
                    }],
                }))
            })
            .mount(&api)
            .await;
        Mock::given(path("/ilink/bot/sendmessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ret":0})))
            .expect(1)
            .mount(&api)
            .await;
        let store = ConnectSessionStore::new(root.path().join("connect.json"));
        let cli = WeixinCodexPath::new(&config.codex_path);
        tokio::time::timeout(
            std::time::Duration::from_secs(8),
            run_weixin_connect_with_store(
                config,
                stop,
                Default::default(),
                cli,
                outbound,
                store.clone(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let saved = store.load().unwrap();
        assert_eq!(saved.get_updates_buf, "two");
        assert_eq!(saved.context_tokens["peer"], "one");
    }

    /// 白名单外的消息不再无声消失：状态栏要能看到「已忽略」，
    /// 否则用户无法区分「消息没到」和「被过滤」（群内真实发生过）。
    /// 用 wiremock 假微信网关驱动真实消息循环验证。
    #[tokio::test]
    async fn non_allowlisted_message_updates_status_and_is_dropped() {
        let server = wiremock::MockServer::start().await;
        let message = serde_json::json!({
            "seq": 1,
            "message_id": (now_ms() % 1_000_000) as i64,
            "from_user_id": "stranger@im.wechat",
            "client_id": "unit-test",
            "create_time_ms": now_ms() as i64,
            "message_type": 1,
            "message_state": 2,
            "item_list": [{ "type": 1, "text_item": { "text": "hi" } }],
            "context_token": "ctx"
        });
        let updates = serde_json::json!({
            "ret": 0,
            "errcode": 0,
            "errmsg": "",
            "msgs": [message],
            "get_updates_buf": "YnVm",
            "longpolling_timeout_ms": 1000
        });
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/ilink/bot/getupdates"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(updates)
                    .set_delay(std::time::Duration::from_millis(300)),
            )
            .mount(&server)
            .await;

        let work_dir = tempfile::tempdir().unwrap();
        let config = WeixinConnectConfig {
            base_url: server.uri(),
            token: "tok".to_string(),
            account_id: "unit-test-ignore".to_string(),
            allow_from: "only-me@im.wechat".to_string(),
            allow_outbound_attachments: false,
            outbound_scope: Default::default(),
            route_tag: String::new(),
            work_dir: work_dir.path().display().to_string(),
            model: String::new(),
            reasoning_effort: String::new(),
            project_id: String::new(),
            sandbox: "read-only".to_string(),
            codex_path: String::new(),
            linked_user_id: String::new(),
            default_mode: "jiajia".to_string(),
            push_to_weixin: false,
        };
        let status: SharedWeixinConnectStatus = Arc::new(Mutex::new(Default::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let store = ConnectSessionStore::new(work_dir.path().join("connect-state.json"));
        let task = tokio::spawn(run_weixin_connect_with_store(
            config,
            Arc::clone(&stop),
            Arc::clone(&status),
            WeixinCodexPath::new(""),
            outbound::OutboundPolicy::new(false, "", ""),
            store,
        ));
        // 轮询等待「已忽略」状态出现：固定 sleep 在并行测试负载下会抖动（CI/本地实测偶发）。
        // 循环正常退出时会写「微信连接已停止」，所以要在 stop 之前拿到快照。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        let mut message = String::new();
        while std::time::Instant::now() < deadline {
            message = status
                .lock()
                .map(|current| current.message.clone())
                .unwrap_or_default();
            if message.contains("已忽略来自非白名单发送方的消息") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        stop.store(true, Ordering::SeqCst);
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        assert!(
            message.contains("已忽略来自非白名单发送方的消息"),
            "状态栏应提示已忽略，实际：{message}"
        );
    }

    #[tokio::test]
    async fn polling_failure_recovers_after_an_empty_gateway_response() {
        let server = wiremock::MockServer::start().await;
        let healthy = Arc::new(AtomicBool::new(false));
        let response_healthy = Arc::clone(&healthy);
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/ilink/bot/getupdates"))
            .respond_with(move |_request: &wiremock::Request| {
                if response_healthy.load(Ordering::SeqCst) {
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"ret": 0, "msgs": []}))
                        .set_delay(std::time::Duration::from_millis(50))
                } else {
                    wiremock::ResponseTemplate::new(503)
                }
            })
            .mount(&server)
            .await;

        let directory = tempfile::tempdir().unwrap();
        let config = WeixinConnectConfig {
            base_url: server.uri(),
            token: "test-token".into(),
            work_dir: directory.path().display().to_string(),
            ..WeixinConnectConfig::default()
        };
        let status: SharedWeixinConnectStatus = Arc::new(Mutex::new(Default::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(run_weixin_connect_with_store(
            config,
            Arc::clone(&stop),
            Arc::clone(&status),
            WeixinCodexPath::new(""),
            outbound::OutboundPolicy::new(false, "", ""),
            ConnectSessionStore::new(directory.path().join("connect-state.json")),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while status.lock().unwrap().state != "retrying" {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(status.lock().unwrap().message.contains("503"));
        healthy.store(true, Ordering::SeqCst);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while status.lock().unwrap().state != "running" {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        stop.store(true, Ordering::SeqCst);
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn pending_first_poll_stays_starting_and_can_be_stopped() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/ilink/bot/getupdates"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ret": 0, "msgs": []}))
                    .set_delay(std::time::Duration::from_secs(30)),
            )
            .mount(&server)
            .await;

        let directory = tempfile::tempdir().unwrap();
        let config = WeixinConnectConfig {
            base_url: server.uri(),
            token: "test-token".into(),
            work_dir: directory.path().display().to_string(),
            ..WeixinConnectConfig::default()
        };
        let status: SharedWeixinConnectStatus = Arc::new(Mutex::new(Default::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(run_weixin_connect_with_store(
            config,
            Arc::clone(&stop),
            Arc::clone(&status),
            WeixinCodexPath::new(""),
            outbound::OutboundPolicy::new(false, "", ""),
            ConnectSessionStore::new(directory.path().join("connect-state.json")),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while server.received_requests().await.unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(status.lock().unwrap().state, "starting");
        stop.store(true, Ordering::SeqCst);
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(status.lock().unwrap().state, "stopped");
    }

    #[tokio::test]
    async fn unanswered_polls_trigger_health_retry_and_recover() {
        use std::sync::atomic::AtomicUsize;

        let server = wiremock::MockServer::start().await;
        let requests = Arc::new(AtomicUsize::new(0));
        let responding = Arc::new(AtomicBool::new(false));
        let response_requests = Arc::clone(&requests);
        let response_enabled = Arc::clone(&responding);
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/ilink/bot/getupdates"))
            .respond_with(move |_request: &wiremock::Request| {
                let first = response_requests.fetch_add(1, Ordering::SeqCst) == 0;
                let response =
                    wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "ret": 0,
                        "msgs": [],
                        "longpolling_timeout_ms": 1000
                    }));
                if first || response_enabled.load(Ordering::SeqCst) {
                    response.set_delay(std::time::Duration::from_millis(50))
                } else {
                    response.set_delay(std::time::Duration::from_secs(7))
                }
            })
            .mount(&server)
            .await;

        let directory = tempfile::tempdir().unwrap();
        let config = WeixinConnectConfig {
            base_url: server.uri(),
            token: "test-token".into(),
            work_dir: directory.path().display().to_string(),
            ..WeixinConnectConfig::default()
        };
        let status: SharedWeixinConnectStatus = Arc::new(Mutex::new(Default::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(run_weixin_connect_with_store(
            config,
            Arc::clone(&stop),
            Arc::clone(&status),
            WeixinCodexPath::new(""),
            outbound::OutboundPolicy::new(false, "", ""),
            ConnectSessionStore::new(directory.path().join("connect-state.json")),
        ));
        let started = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while status.lock().unwrap().state != "running" {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(started.is_ok(), "status: {:?}", status.lock().unwrap());
        tokio::time::timeout(std::time::Duration::from_secs(16), async {
            while status.lock().unwrap().state != "retrying" {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let message = status.lock().unwrap().message.clone();
        assert!(message.contains("网关暂未响应"), "{message}");
        responding.store(true, Ordering::SeqCst);
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            while status.lock().unwrap().state != "running" {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        stop.store(true, Ordering::SeqCst);
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[test]
    fn localhost_endpoint_only_matches_explicit_local_ports() {
        assert_eq!(
            localhost_endpoint("http://127.0.0.1:57321/v1"),
            Some(("127.0.0.1".to_string(), 57321))
        );
        assert_eq!(
            localhost_endpoint("http://localhost:8080/v1"),
            Some(("localhost".to_string(), 8080))
        );
        // 直连中转站不属于桌面版代理，不预检
        assert_eq!(localhost_endpoint("https://api.example.com/v1"), None);
        // 无显式端口的本地地址也不预检，避免误判成「桌面版未运行」
        assert_eq!(localhost_endpoint("http://127.0.0.1/v1"), None);
    }

    #[test]
    fn config_normalizes_base_url_and_sandbox() {
        let config = WeixinConnectConfig {
            base_url: " https://example.test/ ".to_string(),
            sandbox: "unknown".to_string(),
            ..WeixinConnectConfig::default()
        }
        .normalized();
        assert_eq!(config.base_url, "https://example.test");
        assert_eq!(config.sandbox, "read-only");
    }

    #[test]
    fn reply_footer_contains_model_context_and_compact_work_dir() {
        let turn = AppServerTurnResult {
            reply: "完成了".to_string(),
            model: "gpt-5.5".to_string(),
            usage: app_server::TurnUsage {
                context_used: Some(41772),
                context_window: Some(1_000_000),
            },
        };
        let footer = append_reply_footer(
            "完成了",
            &turn,
            std::path::Path::new("/Users/tester/project"),
        );
        assert!(footer.contains("gpt-5.5 · ctx 4%"));
        assert!(footer.ends_with("/Users/tester/project"));
        let home = crate::user_dirs::BaseDirs::new()
            .unwrap()
            .home_dir()
            .to_path_buf();
        assert_eq!(compact_work_dir(&home), "~");
        assert_eq!(compact_work_dir(&home.join("work/demo")), "~/work/demo");
    }

    #[test]
    fn reply_footer_does_not_invent_context_when_usage_is_missing() {
        let turn = AppServerTurnResult {
            reply: "done".to_string(),
            model: String::new(),
            usage: app_server::TurnUsage::default(),
        };
        let footer = append_reply_footer("done", &turn, std::path::Path::new("/tmp/work"));
        assert!(footer.contains("Codex · ctx --"));
        assert!(footer.ends_with("/tmp/work"));
    }

    #[test]
    fn failure_records_survive_subsequent_success_and_stay_bounded() {
        let mut status = WeixinConnectStatus::default();
        status.record_failure(
            "peer-a".to_string(),
            1_700_000_000_000,
            sanitize_failure_reason("app-server 启动超时\nstack trace line 2"),
        );
        // 后续另一条消息处理成功覆盖了 status.message，失败计数与记录必须保留（#3278）。
        status.processed_messages += 1;
        status.message = "最近一条微信消息已处理。".to_string();
        assert_eq!(status.processed_messages, 1);
        assert_eq!(status.failed_messages, 1);
        assert_eq!(status.recent_failures.len(), 1);
        assert_eq!(status.recent_failures[0].peer_id, "peer-a");
        assert_eq!(status.recent_failures[0].reason, "app-server 启动超时");

        // 超过上限时仅保留最新 MAX_RECENT_FAILURES 条，但累计失败计数准确。
        for index in 0..(MAX_RECENT_FAILURES + 5) {
            status.record_failure(
                format!("peer-{index}"),
                1_700_000_000_001 + index as u64,
                "err".to_string(),
            );
        }
        assert_eq!(status.failed_messages as usize, MAX_RECENT_FAILURES + 6);
        assert_eq!(status.recent_failures.len(), MAX_RECENT_FAILURES);
        assert_eq!(
            status.recent_failures[0].peer_id,
            format!("peer-{}", MAX_RECENT_FAILURES + 4)
        );
    }
}
