//! 微信里使用加加（#1809）。
//!
//! 每个微信联系人有两种模式：
//! - `direct`（直连）：原来的行为，消息直接交给这个联系人自己的 Codex 会话；
//! - `jiajia`（加加）：消息交给远程控制里的加加，和网页上是同一份聊天记录。
//!
//! 没自己选过的联系人按设置里的「微信默认模式」（默认加加）；加加不可用（远程控制没开、
//! 加加还没选模型）时自动退回直连，并在这次不可用期间第一次退回时说一句。
//! 只有扫码绑定的本人能用加加（按网页端「本人」的完全控制权限发给加加），其他联系人只能直连。
//!
//! 加加的回复是异步的：后台转发任务（[`JiajiaBridge::run_forwarder`]）盯着加加的聊天记录，
//! 把新的回复和审批卡片用本人最近一次的 `context_token` 发回微信；网页端用户自己发的话不回显。
//! 审批卡片转成文字（带编号 `#n`），回复数字或「同意 / 拒绝」即可审批，发出前先核对请求还挂着。
//! 「推送到微信」打开后，没在对话时加加的卡片和提醒也会推过来（专注期间除外）；
//! 发送失败（token 失效等）就先存起来，本人下次发消息时补发「你不在时：…」。
//!
//! 微信连接和远程控制在同一个进程：经 [`crate::remote_control::hosted_service`] 直接调用，不走 HTTP。
//! 对加加的调用都隔着 [`JiajiaPort`]，测试里换成假的。
//!
//! 另有「专注模式」（[`focus`]）：本人钉住桌面上的一个会话，消息原样发给它、回复原样转回来，不经过加加。

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::WeixinCodexPath;
use super::weixin::{MAX_REPLY_CHARS, WeixinClient, WeixinMessage, chunk_text};
use crate::remote_control::devices::Role;
use crate::remote_control::jiajia::events;
use crate::remote_control::jiajia::store::ChatMessage;
use crate::remote_control::service::RemoteService;

/// 微信里发给加加时记的发送方（网页上显示「微信」），转发时也靠它认出「本人在微信里说的话」。
pub const SENDER_NAME: &str = crate::remote_control::jiajia::WEIXIN_SENDER;
/// 本人在微信里和加加说过话后，多长时间内算「正在对话」：这段时间里网页上和加加的对话、卡片也同步到微信。
const CONVERSATION_WINDOW_MS: i64 = 10 * 60 * 1000;
/// 发不出去的推送最多存多少个微信分片。
const PENDING_LIMIT: usize = 30;
const BACKLOG_HEADER: &str = "你不在时：\n\n";
/// 「正在输入」最多挂多久（加加一直不回也要收起来）。
const TYPING_LIMIT_MS: i64 = 90_000;
/// 转发任务等加加新消息的最长间隔（也是加加不可用时重新检查的间隔）。
const FORWARD_POLL: Duration = Duration::from_millis(1500);

// ---------- 模式与设置 ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PeerMode {
    Direct,
    Jiajia,
}

impl PeerMode {
    /// 只认 `direct`，其它（含空值、旧版本没有这个字段）都按默认的加加。
    pub fn parse(text: &str) -> Self {
        match text.trim() {
            "direct" => Self::Direct,
            _ => Self::Jiajia,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Jiajia => "jiajia",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Direct => "直连",
            Self::Jiajia => "加加",
        }
    }
}

/// 管理器里能改、改了即时生效的两项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeSettings {
    pub default_mode: PeerMode,
    pub push: bool,
}

/// 扫码绑定的本人：优先用扫码时记下的用户 ID；老版本没记的，白名单里只有一个人时就是他。
/// 认不出来时谁都不能用加加（会提示重新扫码）。
pub fn owner_peer(linked_user_id: &str, allow_from: &str) -> Option<String> {
    let linked = linked_user_id.trim();
    if !linked.is_empty() {
        return Some(linked.to_string());
    }
    let ids: Vec<&str> = allow_from
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .collect();
    match ids.as_slice() {
        [only] if *only != "*" => Some((*only).to_string()),
        _ => None,
    }
}

// ---------- 命令与审批回复 ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    Jiajia,
    Direct,
    Status,
    /// 专注模式：列最近的会话。
    Sessions,
    /// 专注到列表里的第 N 个（或会话 ID 前几位）。参数可能为空（回用法）。
    Focus(String),
    /// 换到另一个会话（同 Focus）。
    Switch(String),
    /// 新开会话并专注：`[项目] 任务`。
    NewSession(String),
    Discuss(String),
    StopDiscussion,
    /// 退出专注。
    Exit,
}

/// 命令字 → 是否带参数。中文命令带数字参数时可以不加空格（`/进入3`）。
const COMMANDS: &[(&str, bool)] = &[
    ("帮助", false),
    ("help", false),
    ("加加", false),
    ("jiajia", false),
    ("直连", false),
    ("direct", false),
    ("状态", false),
    ("status", false),
    ("会话", false),
    ("sessions", false),
    ("进入", true),
    ("focus", true),
    ("切换", true),
    ("switch", true),
    ("swicth", true),
    ("新会话", true),
    ("new", true),
    ("讨论", true),
    ("discuss", true),
    ("停止讨论", false),
    ("stop-discussion", false),
    ("退出", false),
    ("exit", false),
];

/// `/help` `/加加` `/直连` `/状态` `/会话` `/进入 N` `/切换 N` `/新会话 [项目] 任务` `/退出`
/// （也认英文 `/jiajia` `/direct` `/status` `/sessions` `/focus` `/switch` `/new` `/exit` 和全角斜杠）。命令不发给模型。
/// 多模型讨论用 `/讨论`、`/停止讨论` 或 `/discuss`、`/stop-discussion`。讨论只对绑定本人开放。
/// 不带参数的命令后面跟了别的字就不算命令（「/加加 帮我看看」照常当消息）。
pub fn parse_command(text: &str) -> Option<Command> {
    let text = text.trim();
    let rest = text
        .strip_prefix('/')
        .or_else(|| text.strip_prefix('／'))?
        .trim();
    for (word, takes_arg) in COMMANDS {
        // 命令字按 ASCII 忽略大小写比较；参数保留原文。
        let Some(head) = rest
            .get(..word.len())
            .filter(|head| head.eq_ignore_ascii_case(word))
        else {
            continue;
        };
        let after = &rest[head.len()..];
        let arg = if after.is_empty() {
            ""
        } else if after.starts_with(char::is_whitespace)
            || (*takes_arg && !word.is_ascii() && after.starts_with(|c: char| c.is_ascii_digit()))
        {
            after.trim()
        } else {
            continue;
        };
        if !takes_arg && !arg.is_empty() {
            return None;
        }
        let arg = arg.to_string();
        return Some(match *word {
            "帮助" | "help" => Command::Help,
            "加加" | "jiajia" => Command::Jiajia,
            "直连" | "direct" => Command::Direct,
            "状态" | "status" => Command::Status,
            "会话" | "sessions" => Command::Sessions,
            "进入" | "focus" => Command::Focus(arg),
            "切换" | "switch" | "swicth" => Command::Switch(arg),
            "新会话" | "new" => Command::NewSession(arg),
            "讨论" | "discuss" => Command::Discuss(arg),
            "停止讨论" | "stop-discussion" => Command::StopDiscussion,
            _ => Command::Exit,
        });
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// 卡片上列出的第几个选项（从 1 起）。
    Index(usize),
    Accept,
    AcceptForSession,
    Decline,
}

/// 对审批卡片的回复：选项 + 可选的卡片编号。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalReply {
    pub choice: Choice,
    pub card: Option<u32>,
}

/// 认这几种写法：`1`、`1 #2`、`#2 1`、`1#2`、`同意`、`拒绝 #3`、`本会话都同意`。整条消息只能是这些，
/// 夹在句子里的数字不算（免得把正常聊天当成审批）。
pub fn parse_approval(text: &str) -> Option<ApprovalReply> {
    let text = text.trim().replace('＃', "#");
    let mut card = None;
    let mut rest = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '#' {
            rest.push(c);
            continue;
        }
        let mut digits = String::new();
        while let Some(digit) = chars.peek().copied().filter(char::is_ascii_digit) {
            digits.push(digit);
            chars.next();
        }
        if digits.is_empty() || card.is_some() {
            return None;
        }
        card = Some(digits.parse().ok()?);
    }
    let choice = match rest.trim() {
        "同意" | "批准" | "允许" => Choice::Accept,
        "本会话都同意" | "都同意" => Choice::AcceptForSession,
        "拒绝" | "不同意" => Choice::Decline,
        digits if (1..=2).contains(&digits.len()) && digits.chars().all(|c| c.is_ascii_digit()) => {
            Choice::Index(digits.parse().ok().filter(|index| *index > 0)?)
        }
        _ => return None,
    };
    Some(ApprovalReply { choice, card })
}

// ---------- 审批卡片 ----------

/// 卡片上的一个选项：显示的字和回给 Codex 的内容（和网页端点按钮时发的一样）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardOption {
    pub label: String,
    pub body: Value,
    /// 审批类请求的决定（accept / acceptForSession / decline / cancel），按字回复「同意」时用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
}

/// 已经发到微信、还没处理的一张卡片。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardRef {
    /// 微信里显示的编号 `#n`：取当前没被占用的最小正整数，处理完就空出来。
    pub no: u32,
    /// 加加聊天记录里这张卡片的 id（处理后在网页上标成已处理）。
    pub message_id: u64,
    pub thread_id: String,
    #[serde(default)]
    pub title: String,
    pub request_id: Value,
    pub options: Vec<CardOption>,
    /// 专注会话的卡片：微信里不显示编号（回个数字就是答它），也不在加加的聊天记录里（`message_id` 为 0）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub focus: bool,
    /// 还没真正发到过微信的卡片（如专注期间静默登记、或入队待补发）：不能用光秃秃的数字批准，必须带编号。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unseen: bool,
}

fn decision_label(decision: &str) -> &str {
    match decision {
        "accept" => "同意",
        "acceptForSession" => "本会话都同意",
        "decline" => "拒绝",
        "cancel" => "拒绝并停止",
        other => other,
    }
}

/// 按请求实际支持的选项生成卡片选项；微信里答不了的（多个问题、权限申请等）返回空。
pub fn card_options(request: &Value) -> Vec<CardOption> {
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            // 和网页端的审批卡片一致：只认字符串选项，没有拒绝就补一个，最多三个。
            let mut decisions: Vec<String> =
                match params.get("availableDecisions").and_then(Value::as_array) {
                    Some(list) => list
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect(),
                    None => vec!["accept".into(), "decline".into()],
                };
            if !decisions
                .iter()
                .any(|decision| decision == "decline" || decision == "cancel")
            {
                decisions.push("decline".into());
            }
            decisions.truncate(3);
            decisions
                .into_iter()
                .map(|decision| CardOption {
                    label: decision_label(&decision).to_string(),
                    body: json!({ "decision": decision }),
                    decision: Some(decision),
                })
                .collect()
        }
        "item/tool/requestUserInput" => {
            // 只有一个带选项的问题时能在微信里答：回答格式同网页端 `{ answers: { 问题id: { answers: [选项] } } }`。
            let questions = params
                .get("questions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let [question] = questions.as_slice() else {
                return Vec::new();
            };
            let Some(id) = question.get("id").and_then(Value::as_str) else {
                return Vec::new();
            };
            question
                .get("options")
                .and_then(Value::as_array)
                .map(|options| {
                    options
                        .iter()
                        .filter_map(|option| option.get("label").and_then(Value::as_str))
                        .map(|label| CardOption {
                            label: events::clip(label, 40),
                            body: json!({ "answers": { id: { "answers": [label] } } }),
                            decision: None,
                        })
                        .collect()
                })
                .unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

/// 卡片转成微信里的一段文字。`others` 是同时还有几张待处理（大于 0 时提示带编号回复）。
pub fn card_text(card: &CardRef, request: &Value, others: usize) -> String {
    let title = if card.title.is_empty() {
        "未命名会话"
    } else {
        card.title.as_str()
    };
    let summary = events::request_summary(request);
    let is_question =
        request.get("method").and_then(Value::as_str) == Some("item/tool/requestUserInput");
    let tag = if card.focus && others == 0 {
        String::new()
    } else {
        format!("#{} ", card.no)
    };
    let mut text = if is_question {
        format!("❓ {tag}会话「{title}」{summary}")
    } else {
        format!("⚠️ {tag}会话「{title}」等你审批：{summary}")
    };
    if card.options.is_empty() {
        text.push_str("\n这类请求要在桌面或远程控制网页上处理。");
        return text;
    }
    text.push_str("\n回复 ");
    text.push_str(&options_line(&card.options));
    if others > 0 {
        text.push_str(&format!(
            "\n同时还有 {others} 张待处理，回复时带上编号，如「1 #{}」",
            card.no
        ));
    }
    text
}

fn options_line(options: &[CardOption]) -> String {
    options
        .iter()
        .enumerate()
        .map(|(index, option)| format!("{} {}", index + 1, option.label))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn next_card_no(cards: &[CardRef]) -> u32 {
    (1..)
        .find(|no| !cards.iter().any(|card| card.no == *no))
        .unwrap_or(1)
}

// ---------- 持久化 ----------

/// 发不出去、等本人下次发消息时补发的一条推送。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingPush {
    pub at: i64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    /// 属于某个会话时记下会话标题，未专注补发时让人看出是哪个会话。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 是审批卡片时记下它在加加聊天记录里的 id：补发前已经处理掉的卡片就不发了。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<u64>,
    /// 专注卡片没有加加聊天记录 id，用卡片编号关联（处理掉后失效）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_no: Option<u32>,
    /// 专注卡片对应的审批请求 id。编号会被后来的审批复用，认卡片以它为准；旧版本存的条目没有，退回按编号认。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<Value>,
}

/// 指向某个会话里的一张专注卡片：编号给人看，请求 id 用来认是不是同一个审批。
#[derive(Debug, Clone, PartialEq)]
struct CardKey {
    no: u32,
    request_id: Value,
}

impl PendingPush {
    /// 这条补发是不是 `card` 这张卡片。
    fn is_card(&self, card: &CardRef) -> bool {
        if let Some(id) = self.card {
            return card.message_id == id;
        }
        card.thread_id.as_str() == self.thread_id.as_deref().unwrap_or_default()
            && match &self.request_id {
                Some(request_id) => card.request_id == *request_id,
                None => self.card_no == Some(card.no),
            }
    }

    fn has_card(&self) -> bool {
        self.card.is_some() || self.card_no.is_some()
    }
}

/// 存在微信连接状态旁边的 `<账号>-jiajia.json`，和原来的连接状态分开，直连模式的文件不受影响。
/// 不存 context_token（它在原来的连接状态里）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BridgeState {
    /// 联系人自己选过的模式（发过 /加加 或 /直连）。
    pub peer_modes: BTreeMap<String, PeerMode>,
    /// 这次加加不可用期间已经说明过「先按直连处理」的联系人；加加恢复可用后清掉，下次不可用再说一次。
    pub fallback_noticed: BTreeSet<String>,
    /// 发不出去、等本人下次发消息时补发的推送（最多 [`PENDING_LIMIT`] 条）。
    pub pending: VecDeque<PendingPush>,
    /// 已发到微信、还没处理的卡片。
    pub cards: Vec<CardRef>,
    /// 专注模式：联系人钉住的会话。
    pub focus: BTreeMap<String, focus::FocusState>,
    /// 直连完成后继续同步的桌面会话。与显式专注分开，避免重启后改变消息路由。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub direct_watch: BTreeMap<String, focus::FocusState>,
    /// 专注模式：联系人最近一次 /会话 列出的编号（/进入 N 用）。
    pub session_lists: BTreeMap<String, focus::SessionList>,
}

// ---------- 加加的接口 ----------

/// 微信这边要用到的加加能力。真实实现是 [`LiveJiajia`]，测试里换成假的。
#[async_trait]
pub trait JiajiaPort: Send + Sync {
    fn needs_model(&self) -> bool;
    async fn new_chat(&self) -> anyhow::Result<()>;
    async fn model_settings(&self, change: &Value) -> anyhow::Result<Value>;
    /// 现在能不能用：None 是能用，否则是给用户看的原因。
    async fn unavailable_reason(&self) -> Option<String>;
    /// 聊天记录当前位置：(实例标识, 变更序号, 最后一条 id)。不可用时 None。
    /// 实例标识在远程控制重启（换了一个加加）时会变。
    fn cursor(&self) -> Option<(usize, u64, u64)>;
    /// 变更序号比 `rev` 新的记录（新消息和被改动的旧消息）。
    fn changed_since(&self, rev: u64) -> Vec<ChatMessage>;
    /// 等聊天记录有变化，最多等 `timeout`。
    async fn wait_changed(&self, timeout: Duration);
    async fn send(
        &self,
        text: &str,
        by: Option<String>,
        role: Role,
        attachments: Vec<crate::remote_control::uploads::Attachment>,
        documents: Vec<(String, String)>,
        guard: Option<crate::remote_control::jiajia::AttachmentGuard>,
    ) -> anyhow::Result<()>;
    /// 会话当前还挂着的请求（请求 id 的 JSON 文本）。
    async fn live_requests(&self, thread_id: &str) -> anyhow::Result<Vec<String>>;
    async fn respond(
        &self,
        thread_id: &str,
        request_id: &Value,
        body: &Value,
    ) -> anyhow::Result<()>;
    /// 把聊天记录里的卡片标成已处理。
    fn resolve_card(&self, message_id: u64);
    /// 加加（`focus_thread` 工具）要微信进入专注的请求，取一次就没了。
    fn take_focus_request(&self) -> Option<crate::remote_control::jiajia::FocusRequest> {
        None
    }
}

/// 同进程里正在跑的远程控制服务上的加加。
pub struct LiveJiajia;

impl LiveJiajia {
    fn jiajia() -> Option<Arc<crate::remote_control::jiajia::Jiajia>> {
        crate::remote_control::hosted_service().map(|(service, _)| service.jiajia())
    }

    /// 在远程控制自己的运行时上跑：加加会 `tokio::spawn` 后台任务，不能落在微信连接的运行时里。
    async fn on_service<T, F, Fut>(work: F) -> anyhow::Result<T>
    where
        F: FnOnce(Arc<RemoteService>) -> Fut,
        Fut: Future<Output = anyhow::Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let (service, runtime) = crate::remote_control::hosted_service().context("远程控制没开")?;
        runtime
            .spawn(work(service))
            .await
            .context("远程控制服务已停止")?
    }
}

#[async_trait]
impl JiajiaPort for LiveJiajia {
    fn needs_model(&self) -> bool {
        Self::jiajia().is_some_and(|jiajia| !jiajia.is_configured())
    }

    async fn new_chat(&self) -> anyhow::Result<()> {
        Self::on_service(|service| async move { service.jiajia().new_chat().await }).await
    }

    async fn model_settings(&self, change: &Value) -> anyhow::Result<Value> {
        let change = change.clone();
        Self::on_service(move |service| async move {
            let jiajia = service.jiajia();
            let summary = if change == json!({}) {
                jiajia.summary()
            } else {
                jiajia.update_settings(&change).await?
            };
            Ok(summary["settings"].clone())
        })
        .await
    }

    async fn unavailable_reason(&self) -> Option<String> {
        let Some(jiajia) = Self::jiajia() else {
            return Some("远程控制没开".into());
        };
        if !jiajia.is_configured() {
            return Some("加加还没选模型，请发 /model 模型名 或在微信连接中选择模型".into());
        }
        None
    }

    fn cursor(&self) -> Option<(usize, u64, u64)> {
        let jiajia = Self::jiajia()?;
        let (rev, last) = jiajia.cursor();
        Some((Arc::as_ptr(&jiajia) as usize, rev, last))
    }

    fn changed_since(&self, rev: u64) -> Vec<ChatMessage> {
        Self::jiajia()
            .map(|jiajia| jiajia.changed_since(rev))
            .unwrap_or_default()
    }

    async fn wait_changed(&self, timeout: Duration) {
        match Self::jiajia() {
            Some(jiajia) => {
                let mut updates = jiajia.subscribe();
                drop(jiajia);
                if let Ok(Err(_)) = tokio::time::timeout(timeout, updates.changed()).await {
                    // 加加已经释放（远程控制停了）：别空转。
                    tokio::time::sleep(timeout).await;
                }
            }
            None => tokio::time::sleep(timeout).await,
        }
    }

    async fn send(
        &self,
        text: &str,
        by: Option<String>,
        role: Role,
        attachments: Vec<crate::remote_control::uploads::Attachment>,
        documents: Vec<(String, String)>,
        guard: Option<crate::remote_control::jiajia::AttachmentGuard>,
    ) -> anyhow::Result<()> {
        let text = text.to_string();
        Self::on_service(move |service| async move {
            service
                .jiajia()
                .send_with_attachments(&text, by, role, attachments, documents, guard)
                .await
                .map(|_| ())
        })
        .await
    }

    async fn live_requests(&self, thread_id: &str) -> anyhow::Result<Vec<String>> {
        let thread_id = thread_id.to_string();
        Self::on_service(move |service| async move {
            let view = service.thread_view(&thread_id).await?;
            Ok(events::snapshot(&view)
                .requests
                .into_iter()
                .map(|(key, _)| key)
                .collect())
        })
        .await
    }

    async fn respond(
        &self,
        thread_id: &str,
        request_id: &Value,
        body: &Value,
    ) -> anyhow::Result<()> {
        let (thread_id, request_id, body) =
            (thread_id.to_string(), request_id.clone(), body.clone());
        Self::on_service(move |service| async move {
            service
                .respond(&thread_id, &request_id, &body)
                .await
                .map(|_| ())
        })
        .await
    }

    fn resolve_card(&self, message_id: u64) {
        if let Some(jiajia) = Self::jiajia() {
            jiajia.resolve_card(message_id);
        }
    }

    fn take_focus_request(&self) -> Option<crate::remote_control::jiajia::FocusRequest> {
        Self::jiajia()?.take_focus_request()
    }
}

// ---------- 桥 ----------

/// 推送结果写诊断日志（不记 token 和正文）。测试里换成收集器。
pub type PushLog = Arc<dyn Fn(&str, Value) + Send + Sync>;

pub fn diagnostic_push_log() -> PushLog {
    Arc::new(|event, detail| {
        let _ = crate::diagnostic_log::append_diagnostic_log(event, detail);
    })
}

/// 一条微信消息交给桥之后的去向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inbound {
    /// 桥已经处理完（命令、审批、交给了加加），不再走直连。
    Handled,
    /// 已回复新建命令，只解除旧的直连绑定，保留模型设置。
    NewDirect,
    /// 照原来的直连流程处理。
    Direct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Reply,
    Card,
    Notice,
}

impl Kind {
    fn id(self) -> &'static str {
        match self {
            Kind::Reply => "reply",
            Kind::Card => "card",
            Kind::Notice => "notice",
        }
    }
}

/// 加加最近一次收到的输入是谁给的：决定它接下来的回复要不要发到微信。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastInput {
    None,
    Weixin,
    Web,
    Event,
}

struct TokenInfo {
    token: String,
    /// 收到这个 token 的时间（启动时从连接状态带过来的不知道时间）。
    at: Option<i64>,
    /// 用它推送失败过：等本人发来新消息换了 token 再试，期间的推送直接存起来。
    failed: bool,
}

#[derive(Clone, Copy)]
struct Cursor {
    instance: usize,
    rev: u64,
    max_id: u64,
}

#[path = "jiajia_discussion.rs"]
mod discussion;

struct Inner {
    discussion: Option<super::AbortOnDrop>,
    state: BridgeState,
    tokens: HashMap<String, TokenInfo>,
    /// 本人最近一次在微信里发给加加的时间（判断「正在对话」）。
    last_weixin_at: Option<i64>,
    last_input: LastInput,
    cursor: Option<Cursor>,
    /// 正在显示的「正在输入」：(联系人, typing_ticket, 开始时间)。
    typing: Option<(String, String, i64)>,
    /// 微信里最近显示的是审批卡片（之后本人还没说别的）：这时回个光秃秃的数字才算审批。
    /// 加加回了话、本人发了别的消息之后，数字可能是在回答别的问题，要带 `#编号` 才算。
    card_prompt: bool,
    /// 专注会话上次查看的时间、上次本人发消息的时间、上次看到时它是不是在忙（决定多久看一次）。
    focus_polled_at: i64,
    focus_sent_at: i64,
    focus_busy: bool,
    focus_exports: VecDeque<focus::FocusExport>,
    pending_media: VecDeque<focus::PendingMedia>,
    /// 微信发送的 (客户端消息 ID, 原文)。桌面直发通道不返回客户端 ID。
    focus_sent_inputs: VecDeque<(String, String)>,
    direct_thread: Option<(String, super::controls::SessionOptionsStore)>,
}

impl Inner {
    fn clear_watch_messages(&mut self) {
        self.focus_sent_inputs.clear();
        self.focus_exports.clear();
        self.pending_media.clear();
        self.card_prompt = false;
    }

    /// 当前同步的会话：有显式专注用 focus，否则用直连跟随 direct_watch。
    fn synced_thread(&self, peer: &str) -> Option<&focus::FocusState> {
        self.state
            .focus
            .get(peer)
            .or_else(|| self.state.direct_watch.get(peer))
    }

    fn visible_cards(&self, peer: &str) -> impl Iterator<Item = &CardRef> {
        let focus = self.state.focus.get(peer);
        self.state
            .cards
            .iter()
            .filter(move |card| focus.is_none_or(|f| card.thread_id == f.thread_id))
    }

    /// 当前状态下是否允许发送/补发属于 `thread` 的推送：
    /// - 专注中：只允许当前专注会话（`Some(focus.thread_id)`），屏蔽全局（`None`）和其他会话；
    /// - 未专注：允许全局（`None`）及未专注态下的会话推送（如直连跟随 `direct_watch` 也会带 `thread`）。
    fn matches_push(&self, peer: &str, thread: Option<&str>) -> bool {
        match self.state.focus.get(peer) {
            Some(focus) => thread == Some(focus.thread_id.as_str()),
            None => true,
        }
    }

    fn thread_title(&self, thread_id: &str) -> Option<String> {
        self.state
            .focus
            .values()
            .chain(self.state.direct_watch.values())
            .find(|focus| focus.thread_id == thread_id && !focus.title.trim().is_empty())
            .map(|focus| focus.title.clone())
            .or_else(|| {
                self.state
                    .cards
                    .iter()
                    .find(|card| card.thread_id == thread_id && !card.title.trim().is_empty())
                    .map(|card| card.title.clone())
            })
            .or_else(|| {
                self.state
                    .session_lists
                    .values()
                    .flat_map(|list| list.threads.iter())
                    .find(|thread| thread.id == thread_id && !thread.title.trim().is_empty())
                    .map(|thread| thread.title.clone())
            })
    }

    fn is_stale_pending(&self, entry: &PendingPush) -> bool {
        entry.has_card() && !self.state.cards.iter().any(|card| entry.is_card(card))
    }

    fn deliverable_pending_count(&self, peer: &str) -> usize {
        self.state
            .pending
            .iter()
            .filter(|entry| {
                !self.is_stale_pending(entry) && self.matches_push(peer, entry.thread_id.as_deref())
            })
            .count()
    }

    fn format_pending_entry(&self, focused: bool, entry: &PendingPush) -> String {
        if focused {
            return entry.text.clone();
        }
        let Some(thread_id) = entry.thread_id.as_deref().filter(|id| !id.is_empty()) else {
            return entry.text.clone();
        };
        let title = entry
            .title
            .as_deref()
            .filter(|title| !title.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| self.thread_title(thread_id));
        let tag = match title {
            Some(title) => format!("会话「{title}」"),
            None => format!("会话 {}", thread_id.chars().take(8).collect::<String>()),
        };
        if entry.text.contains(&tag) {
            entry.text.clone()
        } else {
            format!("{tag}\n{}", entry.text)
        }
    }
}

pub struct JiajiaBridge {
    port: Arc<dyn JiajiaPort>,
    /// 专注模式用的会话操作（远程控制的会话），测试里换成假的。
    sessions: Arc<dyn focus::SessionPort>,
    /// 微信连接启动时配置的目录和新会话项目。
    work_dir: String,
    project_id: String,
    initial_model: String,
    initial_effort: String,
    account_id: String,
    outbound: super::outbound::OutboundPolicy,
    client: WeixinClient,
    path: PathBuf,
    owner: Option<String>,
    settings: WeixinCodexPath,
    fallback: BridgeSettings,
    log: PushLog,
    // 推送失败入队和本人新消息触发的补发不能交错，否则新消息可能先看到空队列。
    push_lock: tokio::sync::Mutex<()>,
    // 一次只轮询一遍同步会话；停止直连跟随前要等正在转发的这一遍发完。
    poll_lock: tokio::sync::Mutex<()>,
    inner: Mutex<Inner>,
    #[cfg(test)]
    test_catalog: Mutex<Option<Value>>,
}

impl JiajiaBridge {
    /// `settings` 里保存过的设置优先（管理器改了即时生效），没有时用启动时的 `fallback`。
    pub fn new(
        port: Arc<dyn JiajiaPort>,
        client: WeixinClient,
        path: PathBuf,
        owner: Option<String>,
        settings: WeixinCodexPath,
        fallback: BridgeSettings,
        log: PushLog,
    ) -> Self {
        let state = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            port,
            sessions: Arc::new(focus::LiveSessions),
            work_dir: String::new(),
            project_id: String::new(),
            initial_model: String::new(),
            initial_effort: String::new(),
            account_id: String::new(),
            outbound: super::outbound::OutboundPolicy::new(false, "", ""),
            client,
            path,
            owner,
            settings,
            fallback,
            log,
            push_lock: tokio::sync::Mutex::new(()),
            poll_lock: tokio::sync::Mutex::new(()),
            inner: Mutex::new(Inner {
                discussion: None,
                state,
                tokens: HashMap::new(),
                last_weixin_at: None,
                last_input: LastInput::None,
                cursor: None,
                typing: None,
                card_prompt: false,
                focus_polled_at: 0,
                focus_sent_at: 0,
                focus_busy: false,
                focus_exports: VecDeque::new(),
                pending_media: VecDeque::new(),
                focus_sent_inputs: VecDeque::new(),
                direct_thread: None,
            }),
            #[cfg(test)]
            test_catalog: Mutex::new(None),
        }
    }

    pub(super) async fn model_catalog(&self) -> Value {
        #[cfg(test)]
        if let Some(catalog) = self
            .test_catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return catalog;
        }
        crate::model_catalog::read_codex_model_catalog().await
    }

    #[cfg(test)]
    pub(super) fn set_test_catalog(&self, catalog: Value) {
        *self.test_catalog.lock().unwrap_or_else(|e| e.into_inner()) = Some(catalog);
    }

    /// 加加还没有单独配置时使用微信连接的模型设置。
    pub(super) fn with_model_defaults(
        mut self,
        account_id: &str,
        model: &str,
        effort: &str,
    ) -> Self {
        self.account_id = account_id.to_owned();
        self.initial_model = model.to_owned();
        self.initial_effort = effort.to_owned();
        self
    }

    fn initial_options(&self) -> super::controls::SessionOptions {
        let saved = self
            .settings
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (model, effort) = saved
            .1
            .as_ref()
            .map(|s| (&s.model, &s.reasoning_effort))
            .unwrap_or((&self.initial_model, &self.initial_effort));
        super::controls::SessionOptions {
            model: model.clone(),
            reasoning_effort: effort.clone(),
            reset_request: None,
        }
    }

    /// 专注模式用的会话操作和默认工作区。
    pub fn with_focus(
        mut self,
        sessions: Arc<dyn focus::SessionPort>,
        work_dir: &str,
        project_id: &str,
        outbound: super::outbound::OutboundPolicy,
    ) -> Self {
        self.sessions = sessions;
        self.work_dir = work_dir.trim().to_string();
        self.project_id = project_id.to_string();
        self.outbound = outbound;
        self
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn settings(&self) -> BridgeSettings {
        self.settings.bridge_settings().unwrap_or(self.fallback)
    }

    fn is_owner(&self, peer: &str) -> bool {
        self.owner.as_deref() == Some(peer) && self.outbound.owner_allowed(peer)
    }

    fn save(&self, state: &BridgeState) {
        let result = serde_json::to_vec_pretty(state)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| crate::settings::atomic_write(&self.path, &bytes));
        if let Err(error) = result {
            (self.log)(
                "weixin.bridge_save_failed",
                json!({"error":events::clip(&error.to_string(), 160)}),
            );
        }
    }

    /// 当前持久状态的副本（测试和 /状态 用）。
    pub fn state(&self) -> BridgeState {
        self.inner().state.clone()
    }

    /// 启动时把连接状态里存着的 token 带过来：推送用本人最近一次的 token。
    pub fn seed_tokens(&self, tokens: &BTreeMap<String, String>) {
        let mut inner = self.inner();
        for (peer, token) in tokens {
            inner.tokens.entry(peer.clone()).or_insert(TokenInfo {
                token: token.clone(),
                at: None,
                failed: false,
            });
        }
    }

    fn note_token(&self, peer: &str, token: &str) {
        if token.trim().is_empty() {
            return;
        }
        self.inner().tokens.insert(
            peer.to_string(),
            TokenInfo {
                token: token.to_string(),
                at: Some(now_ms()),
                failed: false,
            },
        );
    }

    fn mode_of(&self, inner: &Inner, peer: &str, settings: &BridgeSettings) -> PeerMode {
        inner
            .state
            .peer_modes
            .get(peer)
            .copied()
            .unwrap_or(settings.default_mode)
    }

    async fn reply(&self, peer: &str, context_token: &str, text: &str) {
        let _ = self
            .client
            .send_text_chunks(peer, text, context_token)
            .await;
    }

    // ---------- 收到微信消息 ----------

    /// 同一把锁内同步本人的直连会话绑定，并清理线程已变化的直连跟随。
    pub(in crate::connect) fn sync_direct_thread(&self, threads: &BTreeMap<String, String>) {
        let mut inner = self.inner();
        inner.direct_thread = self.owner.as_ref().and_then(|peer| {
            let id = threads.get(peer)?;
            Some((
                id.clone(),
                super::controls::SessionOptionsStore::for_peer(&self.account_id, peer),
            ))
        });
        let before = inner.state.direct_watch.len();
        inner.state.direct_watch.retain(|peer, watch| {
            self.is_owner(peer) && threads.get(peer) == Some(&watch.thread_id)
        });
        if before != inner.state.direct_watch.len() {
            inner.clear_watch_messages();
            self.save(&inner.state);
        }
    }

    fn direct_options_for(&self, thread_id: &str) -> Option<super::controls::SessionOptionsStore> {
        self.inner()
            .direct_thread
            .as_ref()
            .filter(|(id, _)| id == thread_id)
            .map(|(_, store)| store.clone())
    }

    /// 每条通过白名单、带 context_token 的微信消息先经过这里。
    pub async fn handle_inbound(&self, message: &WeixinMessage, text: &str) -> Inbound {
        let peer = message.from_user_id.as_str();
        let token = message.context_token.as_str();
        let is_owner = self.is_owner(peer);
        if !is_owner {
            self.note_token(peer, token);
        }
        let plain = !message.has_attachments();
        let approval = (is_owner && plain).then(|| parse_approval(text)).flatten();
        let command = parse_command(text);
        let raw_model_command = plain
            .then(|| super::controls::model_command(text))
            .flatten();
        let mut cached_catalog = None;
        let model_command = if let Some(cmd) = raw_model_command {
            let catalog = self.model_catalog().await;
            let resolved = super::controls::resolve_model_command(cmd, &catalog);
            cached_catalog = Some(catalog);
            resolved
        } else {
            None
        };
        let settings = self.settings();
        let mode = self.mode_of(&self.inner(), peer, &settings);
        let reset = plain
            && matches!(
                text.trim(),
                "/reset" | "/reset-session" | "/reset-attachments"
            );
        if is_owner && approval.is_none() && command.is_none() {
            // 本人说了别的：之后光秃秃的数字不再默认指卡片。
            self.inner().card_prompt = false;
        }
        // 本条消息发出时微信里是否刚显示过已发出的卡片：刚由本条消息顺带补发出的卡片，不能被本条光秃秃的数字当场批准。
        let can_bare_approve = is_owner && {
            let inner = self.inner();
            inner.card_prompt && inner.visible_cards(peer).any(|card| !card.unseen)
        };
        if is_owner {
            {
                let _sending = self.push_lock.lock().await;
                self.note_token(peer, token);
                let switching = plain
                    && matches!(
                        command,
                        Some(
                            Command::Exit
                                | Command::Switch(_)
                                | Command::Focus(_)
                                | Command::NewSession(_)
                                | Command::Jiajia
                                | Command::Direct
                        )
                    );
                self.flush_pending(peer).await;
                if !switching {
                    self.flush_media(peer).await;
                }
            }
            let wants_jiajia = match command.as_ref().filter(|_| plain) {
                Some(Command::Jiajia) => true,
                Some(Command::NewSession(arg)) if arg.is_empty() => {
                    settings.default_mode == PeerMode::Jiajia
                }
                Some(Command::Exit) => mode == PeerMode::Jiajia,
                None => {
                    mode == PeerMode::Jiajia
                        && !reset
                        && model_command.is_none()
                        && !self.inner().state.focus.contains_key(peer)
                }
                _ => false,
            };
            if wants_jiajia && self.port.needs_model() {
                let defaults = self.initial_options().jiajia_settings();
                if let Err(error) = self.port.model_settings(&defaults).await {
                    self.reply(peer, token, &format!("加加初始化失败：{error}"))
                        .await;
                    return Inbound::Handled;
                }
            }
        }
        if plain {
            if is_owner && matches!(&command, Some(Command::NewSession(arg)) if arg.is_empty()) {
                let jiajia = settings.default_mode == PeerMode::Jiajia;
                if jiajia {
                    if let Some(reason) = self.port.unavailable_reason().await {
                        self.reply(
                            peer,
                            token,
                            &format!("加加新会话未创建：{reason}。已保留当前会话。"),
                        )
                        .await;
                        return Inbound::Handled;
                    }
                    if let Err(error) = self.port.new_chat().await {
                        self.reply(peer, token, &format!("加加新会话未创建：{error}"))
                            .await;
                        return Inbound::Handled;
                    }
                }
                {
                    let mut inner = self.inner();
                    inner.state.focus.remove(peer);
                    inner.state.direct_watch.remove(peer);
                    inner.state.peer_modes.remove(peer);
                    inner.clear_watch_messages();
                    self.save(&inner.state);
                }
                if !jiajia {
                    self.reply(
                        peer,
                        token,
                        "当前模式：直连\n下一条消息将新开直连会话。\n模型和推理强度保持不变。",
                    )
                    .await;
                    return Inbound::NewDirect;
                }
                self.reply(
                    peer,
                    token,
                    "已按默认设置新开加加会话。\n当前专注会话：无\n模型和推理强度保持不变。",
                )
                .await;
                return Inbound::Handled;
            }
            if let Some(parsed) = model_command {
                let focus = self.focus_of(peer);
                let catalog = match cached_catalog {
                    Some(catalog) => catalog,
                    None => self.model_catalog().await,
                };
                let result = match parsed {
                    Err(error) => Err(error),
                    Ok(change) => {
                        if !is_owner
                            || (focus.is_none()
                                && (mode == PeerMode::Direct
                                    || (!self.port.needs_model()
                                        && self.port.unavailable_reason().await.is_some())))
                        {
                            self.change_direct_model_change(peer, &change, &catalog)
                        } else {
                            self.change_model_change(focus.as_ref(), &change, &catalog)
                                .await
                        }
                    }
                };
                let reply = result.unwrap_or_else(|error| format!("模型设置失败：{error}"));
                self.reply(peer, token, &reply).await;
                return Inbound::Handled;
            }
        }
        if let Some(command) = command {
            let reply = match command {
                Command::Discuss(_) | Command::StopDiscussion if !plain => {
                    Some("讨论只接受纯文字，请去掉附件后重试。".to_string())
                }
                Command::Discuss(arg) => Some(self.discuss(peer, token, Some(arg))),
                Command::StopDiscussion => Some(self.discuss(peer, token, None)),
                other if plain => Some(self.run_command(peer, other).await),
                _ => None,
            };
            if let Some(reply) = reply {
                self.reply(peer, token, &reply).await;
                return Inbound::Handled;
            }
        }
        // 直连会话自己的命令（/reset 等）不管什么模式都照旧交给直连处理。
        if reset {
            return Inbound::Direct;
        }
        // 有卡片等着时，本人回的数字 / 「同意」就是审批（直连模式开了推送也一样）：
        // 带 `#编号` 的总算；不带的只在微信里最近显示的就是已发出的卡片时才算。
        let has_cards = self.inner().visible_cards(peer).next().is_some();
        if has_cards
            && let Some(reply) = approval
            && (reply.card.is_some() || can_bare_approve)
        {
            let answer = self.approve(peer, reply).await;
            self.reply(peer, token, &answer).await;
            return Inbound::Handled;
        }
        // 专注中：本人的消息直接交给钉住的会话（不管原来是加加还是直连）。
        if is_owner && let Some(focus) = self.focus_of(peer) {
            self.send_to_focus(peer, token, message, text, &focus).await;
            return Inbound::Handled;
        }
        if !is_owner || mode == PeerMode::Direct {
            return Inbound::Direct;
        }
        if let Some(reason) = self.port.unavailable_reason().await {
            let first = {
                let mut inner = self.inner();
                let first = inner.state.fallback_noticed.insert(peer.to_string());
                if first {
                    self.save(&inner.state);
                }
                first
            };
            if first {
                let notice = format!(
                    "加加现在用不了（{reason}），这条先直接交给 Codex 处理。\n加加需要先在 Codex++ 里打开远程控制；发 /直连 固定用直连、不再提示，发 /状态 查看当前模式。"
                );
                self.reply(peer, token, &notice).await;
            }
            return Inbound::Direct;
        }
        {
            let mut inner = self.inner();
            if inner.state.fallback_noticed.remove(peer) {
                self.save(&inner.state);
            }
        }
        let workspace = self.settings.focus_workspace();
        let cwd = workspace.as_ref().map_or(&self.work_dir, |(path, _)| path);
        let received = self.receive_attachments(message, cwd).await;
        if let Some(reason) = received.warnings.first() {
            self.reply(
                peer,
                token,
                &format!(
                    "有 {} 个附件没收到：{}",
                    received.warnings.len(),
                    events::clip(reason, 160)
                ),
            )
            .await;
        }
        if !received.unreadable.is_empty() {
            let details = received
                .unreadable
                .iter()
                .map(|(name, reason)| format!("{name}（{reason}）"))
                .collect::<Vec<_>>()
                .join("、");
            self.reply(
                peer,
                token,
                &format!(
                    "加加暂时读不了以下附件：{}。可以切到 /直连 或 /进入 会话后再发。",
                    events::clip(&details, 600)
                ),
            )
            .await;
        }
        // 只把图片作为附件传给加加，普通文件不传本地路径，小文本走 documents。
        let images: Vec<crate::remote_control::uploads::Attachment> = received
            .attachments
            .into_iter()
            .filter(|attachment| {
                attachment.kind == crate::remote_control::uploads::AttachmentKind::Image
            })
            .collect();
        if text.trim().is_empty() && images.is_empty() && received.documents.is_empty() {
            return Inbound::Handled;
        }
        let base = if text.trim().is_empty() {
            "请看附件。"
        } else {
            text
        };
        let send_text = if received.unreadable.is_empty() {
            base.to_string()
        } else {
            let names: Vec<&str> = received
                .unreadable
                .iter()
                .map(|(name, _)| name.as_str())
                .collect();
            let names = serde_json::to_string(&names).unwrap_or_default();
            format!("{base}\n（以下微信附件加加未能读取，未附带内容：{names}）")
        };
        let guard = received
            .inbox
            .map(|inbox| Arc::new(inbox) as crate::remote_control::jiajia::AttachmentGuard);
        match self
            .port
            .send(
                &send_text,
                Some(SENDER_NAME.to_string()),
                Role::Full,
                images,
                received.documents,
                guard,
            )
            .await
        {
            Ok(()) => {
                self.inner().last_weixin_at = Some(now_ms());
                self.start_typing(peer, token).await;
            }
            Err(error) => {
                self.reply(
                    peer,
                    token,
                    &format!(
                        "加加没收到这条消息：{}",
                        events::clip(&format!("{error:#}"), 160)
                    ),
                )
                .await;
            }
        }
        Inbound::Handled
    }

    /// 若只换模型回退到默认档位且新模型未声明 defaultReasoningEffort，
    /// 但连接默认 defaults.reasoning_effort 不被新模型支持，则选一个新模型支持的档位覆盖，避免下轮校验失败。
    fn effort_fallback(
        checked: &super::controls::CheckedModelChange,
        saved: &super::controls::SessionOptions,
        defaults: &super::controls::SessionOptions,
        catalog: &Value,
    ) -> Option<String> {
        if checked.reset_effort_from.is_none()
            || !checked.options.reasoning_effort.is_empty()
            || defaults.reasoning_effort.is_empty()
            || super::controls::validate_effort(catalog, &saved.resolve(defaults, catalog)).is_ok()
        {
            return None;
        }
        let levels = super::controls::supported_efforts(catalog, &saved.model)?;
        levels
            .iter()
            .find(|level| level.as_str() == "medium")
            .or_else(|| levels.first())
            .cloned()
    }

    fn change_direct_model_change(
        &self,
        peer: &str,
        change: &Value,
        catalog: &Value,
    ) -> anyhow::Result<String> {
        let store = super::controls::SessionOptionsStore::for_peer(&self.account_id, peer);
        let mut saved = store.load()?;
        let defaults = self.initial_options();
        let current = saved.resolve(&defaults, catalog);
        let current_json = json!({ "model": current.model, "effort": current.reasoning_effort });
        let mut checked = super::controls::checked_model_change(catalog, &current_json, change)?;
        saved.apply_change(&checked.change);
        if let Some(fallback) = Self::effort_fallback(&checked, &saved, &defaults, catalog) {
            saved.reasoning_effort = fallback.clone();
            checked.options.reasoning_effort = fallback;
        }
        let effective = saved.resolve(&defaults, catalog);
        saved.validate_resolved(catalog, &effective)?;
        store.save(saved)?;
        Ok(effective.model_reply_with_note("直连", checked.reset_effort_from.as_deref()))
    }

    #[cfg(test)]
    async fn change_model(
        &self,
        focus: Option<&focus::FocusState>,
        key: &str,
        arg: &str,
        catalog: &Value,
    ) -> anyhow::Result<String> {
        let change = super::controls::model_change(key, arg, catalog)?;
        self.change_model_change(focus, &change, catalog).await
    }

    async fn change_model_change(
        &self,
        focus: Option<&focus::FocusState>,
        change: &Value,
        catalog: &Value,
    ) -> anyhow::Result<String> {
        let initialize = focus.is_none() && self.port.needs_model();
        let (label, current) = if let Some(focus) = focus {
            self.sessions.check_access()?;
            let view = self
                .sessions
                .thread_view(&focus.thread_id)
                .await?
                .context("专注的会话不存在")?;
            ("专注会话", focus::view_controls(&view))
        } else if initialize {
            ("加加", self.initial_options().jiajia_settings())
        } else {
            ("加加", self.port.model_settings(&json!({})).await?)
        };
        let checked = super::controls::checked_model_change(catalog, &current, change)?;
        if let Some(focus) = focus {
            self.sessions
                .update_model(&focus.thread_id, &checked.change)
                .await?;
            if let Some(store) = self.direct_options_for(&focus.thread_id) {
                let mut saved = store.load()?;
                saved.apply_change(&checked.change);
                if let Some(fallback) =
                    Self::effort_fallback(&checked, &saved, &self.initial_options(), catalog)
                {
                    saved.reasoning_effort = fallback;
                }
                store
                    .save(saved)
                    .context("专注设置已生效，但同步到直连失败")?;
            }
        } else if initialize {
            self.port
                .model_settings(&checked.options.jiajia_settings())
                .await?;
        } else {
            self.port.model_settings(&checked.change).await?;
        }
        Ok(checked
            .options
            .model_reply_with_note(label, checked.reset_effort_from.as_deref()))
    }

    async fn run_command(&self, peer: &str, command: Command) -> String {
        match command {
            Command::Help => {
                let mut help = String::from(
                    "微信命令\n\
                     /help（/帮助）：查看命令说明。\n\
                     /status（/状态）：查看当前模式与连接状态。\n\
                     /model 模型名 [档位]（/模型）：切换当前模式的模型。\n\
                     /effort 档位（/推理强度）：单独调整推理强度。\n\
                     /direct（/直连）：切到直连，不修改默认设置。\n\
                     /reset（/reset-session）：清除直连会话的模型和推理强度覆盖值，下一条直连消息新开会话；保留原历史。\n\
                     /reset-attachments：在已允许回传的范围内，下次直连时新开带附件工具的会话。",
                );
                if self.is_owner(peer) {
                    help.push_str(
                        "\n\n仅扫码绑定的本人可用\n\
                         /jiajia（/加加）：切到加加，不修改默认设置。\n\
                         /discuss（/讨论）：查看可用模型及用法。指定提案、审阅、裁判模型和议题后依次调用三次，后续模型会收到之前的回答。\n\
                         /stop-discussion（/停止讨论）：中止当前讨论。\n\
                         /sessions（/会话）：列出最近的会话。\n\
                         /focus 编号（/进入 编号）：专注到指定会话。\n\
                         /switch 编号（/切换 编号）：切到另一个会话。\n\
                         /new（/新会话）：按微信默认模式新开会话，保留设置；带项目或任务时创建并专注到指定会话。\n\
                         /exit（/退出）：停止直连同步或退出专注，回到原来的模式。",
                    );
                }
                help
            }
            Command::Jiajia => {
                if !self.is_owner(peer) {
                    return if self.owner.is_none() {
                        "还没认出扫码绑定的本人，暂时不能用加加：请在 Codex++ 管理器里重新扫码登录微信后再试。".into()
                    } else {
                        "加加只对扫码绑定的本人开放；你的消息会继续直接交给 Codex。".into()
                    };
                }
                self.set_mode(peer, PeerMode::Jiajia);
                if let Some(reason) = self.port.unavailable_reason().await {
                    return format!("已选择加加，但当前不可用（{reason}）。现在实际走直连。");
                }
                "已切到加加：消息交给加加，它替你照看 Codex 里的会话。发 /直连 切回直连。".into()
            }
            Command::Direct => {
                self.set_mode(peer, PeerMode::Direct);
                if self.is_owner(peer) {
                    "已切到直连：消息直接交给你在微信里的 Codex 会话。发 /加加 切回加加。".into()
                } else {
                    "已切到直连：消息直接交给你在微信里的 Codex 会话。".into()
                }
            }
            Command::Status => self.status_text(peer).await,
            command => self.run_focus_command(peer, command).await,
        }
    }

    fn set_mode(&self, peer: &str, mode: PeerMode) {
        let mut inner = self.inner();
        inner.state.peer_modes.insert(peer.to_string(), mode);
        if inner.state.focus.remove(peer).is_some()
            || (mode != PeerMode::Direct && inner.state.direct_watch.remove(peer).is_some())
        {
            inner.clear_watch_messages();
        }
        // 自己选过了就不用再提示「先按直连处理」。
        inner.state.fallback_noticed.remove(peer);
        self.save(&inner.state);
    }

    async fn status_text(&self, peer: &str) -> String {
        let settings = self.settings();
        let inherits = self.is_owner(peer) && self.port.needs_model();
        let unavailable = if inherits {
            None
        } else {
            self.port.unavailable_reason().await
        };
        let focused = self.is_owner(peer) && self.focus_of(peer).is_some();
        let mode = self.mode_of(&self.inner(), peer, &settings);
        let detail = if focused {
            self.focus_status_line(peer).await
        } else if self.is_owner(peer) && mode == PeerMode::Jiajia && unavailable.is_none() {
            let current = if inherits {
                Ok(self.initial_options().jiajia_settings())
            } else {
                self.port.model_settings(&json!({})).await
            };
            match current {
                Ok(value) => super::controls::SessionOptions::model_line(&value),
                Err(error) => format!("读取加加设置失败：{error}"),
            }
        } else {
            match super::controls::SessionOptionsStore::for_peer(&self.account_id, peer).load() {
                Ok(options) => options
                    .with_defaults(&self.initial_options())
                    .display_model(),
                Err(error) => format!("读取直连设置失败：{error}"),
            }
        };
        let inner = self.inner();
        let explicit = inner.state.peer_modes.get(peer).copied();
        let source = if explicit.is_some() {
            "手动选择"
        } else {
            "默认"
        };
        let mut lines = Vec::new();
        if !self.is_owner(peer) {
            lines.push("当前模式：直连（加加只对扫码绑定的本人开放）".to_string());
        } else if inner.state.focus.contains_key(peer) {
            lines.push(format!("当前模式：专注，退出后回到{}", mode.label()));
        } else if mode == PeerMode::Jiajia && unavailable.is_some() {
            lines.push(format!(
                "当前模式：直连（{source}为加加，暂不可用，先按直连处理）"
            ));
        } else {
            lines.push(format!("当前模式：{}（{source}）", mode.label()));
        }
        if self.is_owner(peer) && !focused {
            if let Some(watch) = inner.state.direct_watch.get(peer) {
                let title = if watch.title.trim().is_empty() {
                    "未命名会话"
                } else {
                    watch.title.as_str()
                };
                lines.push(format!("正在同步的直连会话：「{title}」"));
            }
            lines.push("当前专注会话：无".to_string());
        }
        lines.push(detail);
        lines.push(match &unavailable {
            None if inherits => "加加：首次使用时继承微信连接的模型和推理强度".to_string(),
            None => "加加：可用".to_string(),
            Some(reason) => format!("加加：不可用（{reason}）"),
        });
        lines.push(format!(
            "加加主动推送到微信：{}",
            if !settings.push {
                "已关闭"
            } else if focused {
                "专注期间暂停"
            } else {
                "已开启"
            }
        ));
        if self.is_owner(peer) {
            let cards: Vec<_> = inner.visible_cards(peer).collect();
            if !cards.is_empty() {
                let list = cards
                    .iter()
                    .map(|card| {
                        format!(
                            "#{}「{}」",
                            card.no,
                            if card.title.is_empty() {
                                "未命名会话"
                            } else {
                                &card.title
                            }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("、");
                lines.push(format!("待处理：{list}（回复「1 #编号」这样带编号处理）"));
            }
            let pending_count = inner.deliverable_pending_count(peer);
            if pending_count > 0 {
                lines.push(format!(
                    "还有 {pending_count} 条推送没送达，你发消息时会补发"
                ));
            }
        }
        if self.is_owner(peer) {
            lines.push(format!(
                "新建会话：/new（默认模式：{}）",
                settings.default_mode.label()
            ));
            lines.push(
                "查看会话：/会话\n切换会话：/切换 编号\n模型讨论：/讨论 · /停止讨论".to_string(),
            );
        }
        lines.push(
            "切换模型：/model 模型名\n调整推理强度：/effort 档位\n更多命令：/help".to_string(),
        );
        lines.join("\n")
    }

    // ---------- 审批 ----------

    async fn approve(&self, peer: &str, reply: ApprovalReply) -> String {
        let card = {
            let inner = self.inner();
            let cards: Vec<_> = inner.visible_cards(peer).collect();
            let numbers = || {
                cards
                    .iter()
                    .map(|card| format!("#{}", card.no))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            match reply.card {
                Some(no) => match cards.iter().copied().find(|card| card.no == no) {
                    Some(card) => card.clone(),
                    None => {
                        return format!(
                            "没有编号 #{no} 的待处理卡片。现在待处理的是：{}",
                            numbers()
                        );
                    }
                },
                None if cards.len() == 1 => {
                    if cards[0].unseen {
                        let no = cards[0].no;
                        return format!(
                            "卡片 #{no} 还没发到过微信，回复时请带上编号，例如「1 #{no}」。"
                        );
                    }
                    cards[0].clone()
                }
                None => {
                    let last = cards.last().map(|card| card.no).unwrap_or(1);
                    return format!(
                        "现在有 {} 张待处理的卡片（{}），回复时带上编号，例如「1 #{last}」。",
                        cards.len(),
                        numbers()
                    );
                }
            }
        };
        let wanted = |decisions: &[&str]| {
            card.options.iter().find(|option| {
                option
                    .decision
                    .as_deref()
                    .is_some_and(|decision| decisions.contains(&decision))
            })
        };
        let option = match reply.choice {
            Choice::Index(index) => card.options.get(index - 1),
            Choice::Accept => wanted(&["accept"]),
            Choice::AcceptForSession => wanted(&["acceptForSession"]),
            Choice::Decline => wanted(&["decline"]).or_else(|| wanted(&["cancel"])),
        };
        let Some(option) = option.cloned() else {
            return format!(
                "卡片 #{} 可以回复：{}",
                card.no,
                options_line(&card.options)
            );
        };
        // 和网页端一样，先核对这张卡片的请求还是当前待处理的请求：已处理 / 过期的不再发。
        // 当前同步会话的审批一律走会话通道（会核对远程控制是否允许访问），不管最初是谁登记的。
        let synced = self
            .inner()
            .synced_thread(peer)
            .is_some_and(|watch| watch.thread_id == card.thread_id);
        let result = if card.message_id == 0 || synced {
            if let Err(error) = self.sessions.check_access() {
                return error.to_string();
            }
            self.sessions
                .respond(&card.thread_id, &card.request_id, &option.body)
                .await
        } else {
            match self.port.live_requests(&card.thread_id).await {
                Ok(live) if !live.contains(&card.request_id.to_string()) => Ok(false),
                Ok(_) => self
                    .port
                    .respond(&card.thread_id, &card.request_id, &option.body)
                    .await
                    .map(|_| true),
                Err(error) => {
                    return format!(
                        "没能确认这个请求的状态：{}",
                        events::clip(&format!("{error:#}"), 120)
                    );
                }
            }
        };
        match result {
            Ok(false) => {
                self.finish_card(&card);
                "这个请求已经处理过了。".into()
            }
            Ok(true) => {
                self.finish_card(&card);
                let title = if card.title.is_empty() {
                    "未命名会话"
                } else {
                    card.title.as_str()
                };
                if card.focus {
                    format!("已回复「{}」：会话「{title}」。", option.label)
                } else {
                    format!("已回复「{}」：#{} 会话「{title}」。", option.label, card.no)
                }
            }
            Err(error) if format!("{error:#}").contains("已经处理过") => {
                self.finish_card(&card);
                "这个请求已经处理过了。".into()
            }
            Err(error) => format!("没发出去：{}", events::clip(&format!("{error:#}"), 120)),
        }
    }

    /// 卡片处理完：从待处理里拿掉，聊天记录里标成已处理（专注会话的卡片不在聊天记录里）。
    fn finish_card(&self, card: &CardRef) {
        {
            let mut inner = self.inner();
            inner.state.cards.retain(|existing| existing.no != card.no);
            inner.card_prompt = false;
            self.save(&inner.state);
        }
        if card.message_id != 0 {
            self.port.resolve_card(card.message_id);
        }
    }

    // ---------- 转发加加的消息 ----------

    /// 后台转发：加加有新消息就看要不要发到微信。`stop` 置位后退出。
    pub async fn run_forwarder(self: Arc<Self>, stop: Arc<AtomicBool>) {
        while !stop.load(Ordering::SeqCst) {
            self.forward_once().await;
            self.take_focus_request().await;
            self.poll_focus(false).await;
            self.expire_typing().await;
            self.port.wait_changed(FORWARD_POLL).await;
        }
        self.stop_typing().await;
    }

    /// 处理一遍上次之后的新记录。第一次看到某个加加（刚启动、远程控制重启）只记位置，不重放旧记录。
    pub async fn forward_once(&self) {
        let Some((instance, rev, max_id)) = self.port.cursor() else {
            self.inner().cursor = None;
            return;
        };
        let from = {
            let mut inner = self.inner();
            match inner.cursor {
                Some(cursor) if cursor.instance == instance && cursor.rev <= rev => cursor,
                _ => {
                    inner.cursor = Some(Cursor {
                        instance,
                        rev,
                        max_id,
                    });
                    return;
                }
            }
        };
        if from.rev == rev {
            return;
        }
        let mut messages = self.port.changed_since(from.rev);
        messages.sort_by_key(|message| message.rev);
        let settings = self.settings();
        let now = now_ms();
        let mut outgoing: Vec<(Kind, String, Option<u64>)> = Vec::new();
        {
            let mut inner = self.inner();
            let mut cursor = from;
            let mut dirty = false;
            for message in messages {
                cursor.rev = cursor.rev.max(message.rev);
                // 卡片在别处（网页、桌面）被处理了。同步会话自己登记的卡片没有聊天记录 id，按会话和请求认，
                // 否则退出同步后没人再清它。
                if message.resolved
                    && let Some(info) = &message.request
                {
                    let thread_id = info
                        .get("threadId")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let request_id = info.pointer("/request/id").unwrap_or(&Value::Null);
                    let before = inner.state.cards.len();
                    inner.state.cards.retain(|card| {
                        card.message_id != message.id
                            && !(card.message_id == 0
                                && card.thread_id == thread_id
                                && card.request_id == *request_id)
                    });
                    dirty |= inner.state.cards.len() != before;
                }
                if message.id <= cursor.max_id {
                    continue;
                }
                cursor.max_id = message.id;
                match message.role.as_str() {
                    // 只在本人正在与加加对话时同步另一端的输入，避免微信回声。
                    "user" => {
                        inner.last_input = if message.by.as_deref() == Some(SENDER_NAME) {
                            LastInput::Weixin
                        } else {
                            LastInput::Web
                        };
                        if inner.last_input == LastInput::Web
                            && self.should_deliver(&inner, Kind::Reply, &settings, now)
                        {
                            outgoing.push((
                                Kind::Notice,
                                format!("电脑端：{}", message.text.trim()),
                                None,
                            ));
                        }
                    }
                    "event" => inner.last_input = LastInput::Event,
                    "bot" | "notice" => {
                        let kind = if message.request.is_some() {
                            Kind::Card
                        } else if message.role == "bot" {
                            Kind::Reply
                        } else {
                            Kind::Notice
                        };
                        if kind == Kind::Card && message.resolved {
                            continue;
                        }
                        if let Some(focus_thread) = self
                            .owner
                            .as_deref()
                            .and_then(|owner| inner.state.focus.get(owner))
                            .map(|focus| focus.thread_id.as_str())
                        {
                            // 专注期间不打扰：普通事件和提醒跳过。仍未处理的审批照常登记进 state.cards：
                            // 当前专注会话的由 poll_focus 发出，其他会话的退出专注时再列给本人。
                            let synced = message
                                .request
                                .as_ref()
                                .and_then(|info| info.get("threadId"))
                                .and_then(Value::as_str)
                                == Some(focus_thread);
                            if kind == Kind::Card
                                && (synced
                                    || self.should_deliver_unfocused(&inner, kind, &settings, now))
                                && let Some((_, Some(_))) =
                                    register_card(&mut inner.state, &message)
                            {
                                dirty = true;
                            }
                            continue;
                        }
                        // 直连跟随的会话审批由 poll_focus 发一次，这里只登记，避免还没轮到就停止跟随时丢掉。
                        let card_thread = message
                            .request
                            .as_ref()
                            .and_then(|info| info.get("threadId"))
                            .and_then(Value::as_str);
                        let synced = self
                            .owner
                            .as_deref()
                            .and_then(|owner| inner.synced_thread(owner))
                            .map(|watch| watch.thread_id.as_str());
                        if kind == Kind::Card && card_thread.is_some() && card_thread == synced {
                            dirty |= matches!(
                                register_card(&mut inner.state, &message),
                                Some((_, Some(_)))
                            );
                            continue;
                        }
                        if !self.should_deliver(&inner, kind, &settings, now) {
                            continue;
                        }
                        match kind {
                            Kind::Card => {
                                if let Some((text, card)) =
                                    register_card(&mut inner.state, &message)
                                {
                                    dirty |= card.is_some();
                                    outgoing.push((kind, text, card));
                                }
                            }
                            Kind::Reply | Kind::Notice => {
                                let text = message.text.trim();
                                let prefix = if text.starts_with('「')
                                    && (kind == Kind::Notice
                                        || inner.last_input == LastInput::Event)
                                {
                                    "会话"
                                } else {
                                    ""
                                };
                                let alert = if kind == Kind::Notice { "🔔 " } else { "" };
                                outgoing.push((kind, format!("{alert}{prefix}{text}"), None));
                            }
                        }
                    }
                    _ => {}
                }
            }
            inner.cursor = Some(cursor);
            if dirty {
                self.save(&inner.state);
            }
        }
        for (kind, text, card) in outgoing {
            if text.is_empty() {
                continue;
            }
            if kind == Kind::Reply {
                self.stop_typing().await;
            }
            self.deliver(kind, text, card, None).await;
        }
    }

    /// 不考虑专注状态时，这条加加的消息要不要发到本人的微信。
    fn should_deliver_unfocused(
        &self,
        inner: &Inner,
        kind: Kind,
        settings: &BridgeSettings,
        now: i64,
    ) -> bool {
        let Some(owner) = self.owner.as_deref() else {
            return false;
        };
        // 回本人在微信里说的话：总是发回去。
        if kind == Kind::Reply && inner.last_input == LastInput::Weixin {
            return true;
        }
        // 加加模式下正在对话：网页上和加加的对话、卡片、提醒都同步到微信（共用一份聊天记录）。
        let conversing = self.mode_of(inner, owner, settings) == PeerMode::Jiajia
            && inner
                .last_weixin_at
                .is_some_and(|at| now - at < CONVERSATION_WINDOW_MS);
        if conversing {
            return true;
        }
        // 没在对话：只有打开了推送才发，且只发会话的动静（卡片、提醒、加加因为事件主动说的话）。
        settings.push
            && match kind {
                Kind::Card | Kind::Notice => true,
                Kind::Reply => inner.last_input == LastInput::Event,
            }
    }

    /// 这条加加的消息要不要发到本人的微信。
    fn should_deliver(
        &self,
        inner: &Inner,
        kind: Kind,
        settings: &BridgeSettings,
        now: i64,
    ) -> bool {
        let Some(owner) = self.owner.as_deref() else {
            return false;
        };
        // 专注只走 poll_focus；仍推进加加游标，退出后不重放期间的全局事件。
        if inner.state.focus.contains_key(owner) {
            return false;
        }
        self.should_deliver_unfocused(inner, kind, settings, now)
    }

    /// 用本人最近的 token 发出去；没有 token、token 刚失败过或这次发送失败，就存起来等补发。
    async fn deliver(&self, kind: Kind, text: String, card: Option<u64>, thread: Option<&str>) {
        self.deliver_with(kind, text, card, None, thread, false)
            .await;
    }

    /// 当前同步会话（专注或直连跟随）的推送：仅在仍同步该会话时发出，会话已切换或已停止同步时跳过。
    async fn deliver_focus(
        &self,
        kind: Kind,
        text: String,
        watch_card: Option<CardKey>,
        thread: &str,
    ) {
        self.deliver_with(kind, text, None, watch_card, Some(thread), true)
            .await;
    }

    async fn deliver_with(
        &self,
        kind: Kind,
        text: String,
        card: Option<u64>,
        watch_card: Option<CardKey>,
        thread: Option<&str>,
        focus_only: bool,
    ) {
        let Some(owner) = self.owner.clone() else {
            return;
        };
        let _sending = self.push_lock.lock().await;
        if !self.outbound.refresh_owner_allowed(&owner) {
            return;
        }
        let allowed = |inner: &Inner| {
            if focus_only {
                inner
                    .synced_thread(&owner)
                    .is_some_and(|watch| Some(watch.thread_id.as_str()) == thread)
            } else {
                inner.matches_push(&owner, thread)
            }
        };
        let (token, has_failed_token) = {
            let inner = self.inner();
            if !allowed(&inner) {
                // 会话已切换：不发。卡片留着 `unseen`，审批还在等，退出专注时会列出来，只能带编号批准。
                return;
            }
            let info = inner.tokens.get(&owner);
            (
                info.filter(|info| !info.failed)
                    .map(|info| (info.token.clone(), info.at)),
                info.is_some_and(|info| info.failed),
            )
        };
        let Some((token, received_at)) = token else {
            let queued = self.enqueue_entry(&text, card, watch_card, thread);
            let reason = if has_failed_token {
                "tokenFailed"
            } else {
                "noToken"
            };
            (self.log)(
                "weixin.jiajia_push",
                json!({ "kind": kind.id(), "ok": false, "reason": reason, "queued": queued }),
            );
            return;
        };
        let token_age_ms = received_at.map(|at| now_ms() - at);
        let mut remaining = text.as_str();
        match self
            .client
            .send_remaining(&owner, &mut remaining, &token)
            .await
        {
            Ok(()) => {
                let mut inner = self.inner();
                let mut dirty = false;
                if kind == Kind::Card {
                    for existing in &mut inner.state.cards {
                        let same = watch_card.as_ref().is_some_and(|key| {
                            Some(existing.thread_id.as_str()) == thread
                                && existing.request_id == key.request_id
                        }) || card.is_some_and(|id| existing.message_id == id);
                        if same && existing.unseen {
                            existing.unseen = false;
                            dirty = true;
                        }
                    }
                }
                if allowed(&inner) {
                    inner.card_prompt = kind == Kind::Card;
                }
                if dirty {
                    self.save(&inner.state);
                }
                (self.log)(
                    "weixin.jiajia_push",
                    json!({ "kind": kind.id(), "ok": true, "tokenAgeMs": token_age_ms }),
                );
            }
            Err(error) => {
                if let Some(info) = self
                    .inner()
                    .tokens
                    .get_mut(&owner)
                    .filter(|info| info.token == token)
                {
                    info.failed = true;
                }
                let queued = self.enqueue_entry(remaining, card, watch_card, thread);
                (self.log)(
                    "weixin.jiajia_push",
                    json!({ "kind": kind.id(), "ok": false, "reason": "sendFailed", "tokenAgeMs": token_age_ms, "queued": queued, "error": events::clip(&format!("{error:#}"), 160) }),
                );
            }
        }
    }

    /// 存一条待补发的推送，返回现在存了几条。
    #[cfg(test)]
    fn enqueue(&self, text: &str, card: Option<u64>, thread: Option<&str>) -> usize {
        self.enqueue_entry(text, card, None, thread)
    }

    fn enqueue_entry(
        &self,
        text: &str,
        card: Option<u64>,
        watch_card: Option<CardKey>,
        thread: Option<&str>,
    ) -> usize {
        let mut inner = self.inner();
        let title = thread.and_then(|id| inner.thread_title(id));
        // 退出专注后补发会在前面加上会话标题：先留出位置，一条就是一条微信，发一半失败时不会整条重发。
        let tag = if thread.is_some() {
            title
                .as_deref()
                .map_or(0, |title| title.chars().count() + 5)
                .clamp(64, MAX_REPLY_CHARS / 2)
        } else {
            0
        };
        for chunk in chunk_text(text, MAX_REPLY_CHARS - BACKLOG_HEADER.chars().count() - tag) {
            inner.state.pending.push_back(PendingPush {
                at: now_ms(),
                text: chunk,
                thread_id: thread.map(str::to_owned),
                title: title.clone(),
                card,
                card_no: watch_card.as_ref().map(|key| key.no),
                request_id: watch_card.as_ref().map(|key| key.request_id.clone()),
            });
        }
        while inner.state.pending.len() > PENDING_LIMIT {
            inner.state.pending.pop_front();
        }
        self.save(&inner.state);
        inner.state.pending.len()
    }

    /// 本人发来消息时补发推送：专注中只补发当前会话，未专注补发全部；只删本次发送成功和卡片已失效的条目。
    async fn flush_pending(&self, peer: &str) {
        let (work, token, focus_before) = {
            let mut inner = self.inner();
            if inner.state.pending.is_empty() {
                return;
            }
            let Some(token) = inner.tokens.get(peer).map(|info| info.token.clone()) else {
                return;
            };
            let focus_before = inner
                .state
                .focus
                .get(peer)
                .map(|focus| focus.thread_id.clone());
            let focused = focus_before.is_some();
            let mut work = Vec::new();
            let mut has_stale = false;
            for entry in &inner.state.pending {
                if inner.is_stale_pending(entry) {
                    has_stale = true;
                    continue;
                }
                if !inner.matches_push(peer, entry.thread_id.as_deref()) {
                    continue;
                }
                work.push((inner.format_pending_entry(focused, entry), entry.clone()));
            }
            if work.is_empty() {
                if has_stale {
                    let stale: Vec<bool> = inner
                        .state
                        .pending
                        .iter()
                        .map(|entry| inner.is_stale_pending(entry))
                        .collect();
                    let mut stale = stale.into_iter();
                    inner
                        .state
                        .pending
                        .retain(|_| !stale.next().unwrap_or(false));
                    self.save(&inner.state);
                }
                return;
            }
            (work, token, focus_before)
        };
        // 每批最多一条微信，确认后立即移除已发条目与已失效卡片；中途失败只重试余下的批次。
        let mut work = work.into_iter().peekable();
        while work.peek().is_some() {
            let mut text = BACKLOG_HEADER.to_string();
            let mut batch_items: Vec<PendingPush> = Vec::new();
            while let Some((formatted, _)) = work.peek() {
                if !batch_items.is_empty() {
                    if text.chars().count() + 2 + formatted.chars().count() > MAX_REPLY_CHARS {
                        break;
                    }
                    text.push_str("\n\n");
                }
                let (formatted, entry) = work.next().unwrap();
                text.push_str(&formatted);
                batch_items.push(entry);
            }
            if let Err(error) = self.client.send_text_chunks(peer, &text, &token).await {
                if let Some(info) = self
                    .inner()
                    .tokens
                    .get_mut(peer)
                    .filter(|info| info.token == token)
                {
                    info.failed = true;
                }
                (self.log)(
                    "weixin.jiajia_backlog",
                    json!({ "ok": false, "count": batch_items.len(), "error": events::clip(&format!("{error:#}"), 160) }),
                );
                return;
            }
            let mut inner = self.inner();
            for sent in &batch_items {
                if let Some(pos) = inner.state.pending.iter().position(|entry| entry == sent) {
                    inner.state.pending.remove(pos);
                }
                if sent.has_card() {
                    for card in inner
                        .state
                        .cards
                        .iter_mut()
                        .filter(|card| sent.is_card(card))
                    {
                        card.unseen = false;
                    }
                }
            }
            let stale: Vec<bool> = inner
                .state
                .pending
                .iter()
                .map(|entry| inner.is_stale_pending(entry))
                .collect();
            let mut stale = stale.into_iter();
            inner
                .state
                .pending
                .retain(|_| !stale.next().unwrap_or(false));
            // 最后这条补发里有卡片且期间焦点没变：接下来回的数字就是审批。
            if inner
                .state
                .focus
                .get(peer)
                .map(|focus| focus.thread_id.as_str())
                == focus_before.as_deref()
            {
                inner.card_prompt = batch_items.iter().any(PendingPush::has_card);
            }
            self.save(&inner.state);
            (self.log)(
                "weixin.jiajia_backlog",
                json!({ "ok": true, "count": batch_items.len() }),
            );
        }
    }

    // ---------- 正在输入 ----------

    async fn start_typing(&self, peer: &str, token: &str) {
        self.stop_typing().await;
        let ticket = tokio::time::timeout(
            Duration::from_secs(2),
            self.client.start_typing(peer, token),
        )
        .await
        .ok()
        .and_then(Result::ok);
        if let Some(ticket) = ticket {
            self.inner().typing = Some((peer.to_string(), ticket, now_ms()));
        }
    }

    async fn stop_typing(&self) {
        let typing = self.inner().typing.take();
        if let Some((peer, ticket, _)) = typing {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                self.client.stop_typing(&peer, &ticket),
            )
            .await;
        }
    }

    async fn expire_typing(&self) {
        let expired = self
            .inner()
            .typing
            .as_ref()
            .is_some_and(|(_, _, at)| now_ms() - at > TYPING_LIMIT_MS);
        if expired {
            self.stop_typing().await;
        }
    }
}

/// 把聊天记录里的卡片登记成微信里的 `#n`，返回要发的文字和（能在微信里处理时）卡片 id。
fn register_card(state: &mut BridgeState, message: &ChatMessage) -> Option<(String, Option<u64>)> {
    let info = message.request.as_ref()?;
    let request = info.get("request").cloned().unwrap_or(Value::Null);
    let thread_id = info
        .get("threadId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let title = info
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let request_id = request.get("id").cloned().unwrap_or(Value::Null);
    if !thread_id.is_empty()
        && !request_id.is_null()
        && state
            .cards
            .iter()
            .any(|card| card.thread_id == thread_id && card.request_id == request_id)
    {
        return None;
    }
    let options = card_options(&request);
    let card = CardRef {
        no: next_card_no(&state.cards),
        message_id: message.id,
        thread_id,
        title,
        request_id,
        options,
        focus: false,
        unseen: true,
    };
    let text = card_text(&card, &request, state.cards.len());
    if card.options.is_empty() || card.thread_id.is_empty() || card.request_id.is_null() {
        // 微信里答不了的只发文字提醒，不占编号。
        let text = text.replacen(&format!("#{} ", card.no), "", 1);
        return Some((text, None));
    }
    let id = card.message_id;
    state.cards.push(card);
    Some((text, Some(id)))
}

fn now_ms() -> i64 {
    crate::remote_control::jiajia::store::now_ms()
}

#[path = "jiajia_focus.rs"]
pub mod focus;

pub use focus::{LiveSessions, SessionPort, ThreadSummary};

#[cfg(test)]
#[path = "jiajia_bridge_tests.rs"]
mod tests;
