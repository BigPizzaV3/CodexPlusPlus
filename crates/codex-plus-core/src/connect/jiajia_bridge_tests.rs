//! 微信里使用加加：全部用假的加加（[`MockJiajia`]）和 wiremock 假微信网关，不碰真实微信和远程控制。

use super::*;
use crate::connect::weixin::WeixinMessage;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

// ---------- 假的加加 ----------

#[derive(Default)]
struct MockState {
    chats: usize,
    model_settings: Value,
    unavailable: Option<String>,
    messages: Vec<ChatMessage>,
    rev: u64,
    next_id: u64,
    sent: Vec<(String, Option<String>, Role)>,
    sent_details: Vec<SentToJiajia>,
    /// 会话还挂着的请求（请求 id 的 JSON 文本）。
    live: HashMap<String, Vec<String>>,
    responded: Vec<(String, Value, Value)>,
    resolved: Vec<u64>,
    /// 加加的 focus_thread 留下的请求。
    focus_request: Option<crate::remote_control::jiajia::FocusRequest>,
}

struct SentToJiajia {
    text: String,
    by: Option<String>,
    role: Role,
    attachments: Vec<crate::remote_control::uploads::Attachment>,
    documents: Vec<(String, String)>,
    guard: Option<crate::remote_control::jiajia::AttachmentGuard>,
}

struct MockJiajia(Mutex<MockState>);

impl MockJiajia {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(MockState {
            next_id: 1,
            ..Default::default()
        })))
    }

    fn lock(&self) -> MutexGuard<'_, MockState> {
        self.0.lock().unwrap()
    }

    fn set_unavailable(&self, reason: Option<&str>) {
        self.lock().unavailable = reason.map(str::to_string);
    }

    /// 像真的加加一样往聊天记录里追加一条。
    fn push(&self, role: &str, text: &str, by: Option<&str>, request: Option<Value>) -> u64 {
        let mut state = self.lock();
        let id = state.next_id;
        state.next_id += 1;
        state.rev += 1;
        let rev = state.rev;
        state.messages.push(ChatMessage {
            id,
            at: 0,
            role: role.into(),
            text: text.into(),
            threads: vec![],
            request,
            resolved: false,
            by: by.map(str::to_string),
            rev,
        });
        id
    }

    /// 贴一张审批卡片（结构同加加 `route()` 里贴的），并把请求登记成「还挂着」。
    fn push_card(&self, thread_id: &str, title: &str, request: Value) -> u64 {
        let key = request["id"].to_string();
        self.lock()
            .live
            .entry(thread_id.to_string())
            .or_default()
            .push(key);
        let text = events::request_summary(&request);
        self.push(
            "notice",
            &text,
            None,
            Some(json!({ "threadId": thread_id, "title": title, "request": request })),
        )
    }

    /// 卡片在网页上被处理了。
    fn resolve_elsewhere(&self, id: u64) {
        let mut state = self.lock();
        state.rev += 1;
        let rev = state.rev;
        if let Some(message) = state.messages.iter_mut().find(|message| message.id == id) {
            message.resolved = true;
            message.rev = rev;
        }
    }

    fn sent(&self) -> Vec<(String, Option<String>, Role)> {
        self.lock().sent.clone()
    }
}

#[async_trait]
impl JiajiaPort for MockJiajia {
    fn needs_model(&self) -> bool {
        self.lock().model_settings["configured"] == false
    }
    async fn new_chat(&self) -> anyhow::Result<()> {
        self.lock().chats += 1;
        Ok(())
    }

    async fn model_settings(&self, change: &Value) -> anyhow::Result<Value> {
        let mut state = self.lock();
        for (key, value) in change.as_object().unwrap() {
            state.model_settings[key] = value.clone();
        }
        Ok(state.model_settings.clone())
    }

    async fn unavailable_reason(&self) -> Option<String> {
        if self.needs_model() {
            return Some("加加还没选模型".into());
        }
        self.lock().unavailable.clone()
    }

    fn cursor(&self) -> Option<(usize, u64, u64)> {
        let state = self.lock();
        if state.unavailable.is_some() {
            return None;
        }
        Some((
            1,
            state.rev,
            state.messages.last().map(|message| message.id).unwrap_or(0),
        ))
    }

    fn changed_since(&self, rev: u64) -> Vec<ChatMessage> {
        self.lock()
            .messages
            .iter()
            .filter(|message| message.rev > rev)
            .cloned()
            .collect()
    }

    async fn wait_changed(&self, timeout: Duration) {
        tokio::time::sleep(timeout.min(Duration::from_millis(20))).await;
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
        {
            let mut state = self.lock();
            state.sent.push((text.to_string(), by.clone(), role));
            state.sent_details.push(SentToJiajia {
                text: text.to_string(),
                by: by.clone(),
                role,
                attachments,
                documents,
                guard,
            });
        }
        self.push("user", text, by.as_deref(), None);
        Ok(())
    }

    async fn live_requests(&self, thread_id: &str) -> anyhow::Result<Vec<String>> {
        Ok(self.lock().live.get(thread_id).cloned().unwrap_or_default())
    }

    async fn respond(
        &self,
        thread_id: &str,
        request_id: &Value,
        body: &Value,
    ) -> anyhow::Result<()> {
        let mut state = self.lock();
        state
            .responded
            .push((thread_id.to_string(), request_id.clone(), body.clone()));
        let key = request_id.to_string();
        if let Some(live) = state.live.get_mut(thread_id) {
            live.retain(|existing| existing != &key);
        }
        Ok(())
    }

    fn resolve_card(&self, message_id: u64) {
        self.lock().resolved.push(message_id);
    }

    fn take_focus_request(&self) -> Option<crate::remote_control::jiajia::FocusRequest> {
        self.lock().focus_request.take()
    }
}

// ---------- 假的微信网关 ----------

struct Gateway {
    server: MockServer,
    /// 发送成功的文字（失败的不算）。
    texts: Arc<Mutex<Vec<String>>>,
    /// 发出去的 context_token。
    tokens: Arc<Mutex<Vec<String>>>,
    fail: Arc<AtomicBool>,
    typing: Arc<Mutex<Vec<i64>>>,
}

impl Gateway {
    async fn start() -> Self {
        let server = MockServer::start().await;
        let texts = Arc::new(Mutex::new(Vec::new()));
        let tokens = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(AtomicBool::new(false));
        let typing = Arc::new(Mutex::new(Vec::new()));
        let (sent, used, failing) = (texts.clone(), tokens.clone(), fail.clone());
        Mock::given(method("POST"))
            .and(path("/ilink/bot/sendmessage"))
            .respond_with(move |request: &Request| {
                if failing.load(Ordering::SeqCst) {
                    // token 失效时网关的样子：HTTP 200 但 ret 非 0。
                    return ResponseTemplate::new(200)
                        .set_body_json(json!({ "ret": -14, "errmsg": "session timeout" }));
                }
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                sent.lock().unwrap().push(
                    body["msg"]["item_list"][0]["text_item"]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                );
                used.lock().unwrap().push(
                    body["msg"]["context_token"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                );
                ResponseTemplate::new(200).set_body_json(json!({ "ret": 0 }))
            })
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/ilink/bot/getconfig"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "ret": 0, "typing_ticket": "ticket" })),
            )
            .mount(&server)
            .await;
        let statuses = typing.clone();
        Mock::given(method("POST"))
            .and(path("/ilink/bot/sendtyping"))
            .respond_with(move |request: &Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                statuses
                    .lock()
                    .unwrap()
                    .push(body["status"].as_i64().unwrap_or_default());
                ResponseTemplate::new(200).set_body_json(json!({ "ret": 0 }))
            })
            .mount(&server)
            .await;
        Self {
            server,
            texts,
            tokens,
            fail,
            typing,
        }
    }

    fn client(&self) -> WeixinClient {
        // 附件也从假网关下载（专注模式转附件的用例）。
        WeixinClient::new(&self.server.uri(), "fixture-token", "")
            .unwrap()
            .with_media_base_url(&self.server.uri())
            .unwrap()
    }

    fn texts(&self) -> Vec<String> {
        self.texts.lock().unwrap().clone()
    }
}

type Logs = Arc<Mutex<Vec<(String, Value)>>>;

struct Fixture {
    gateway: Gateway,
    jiajia: Arc<MockJiajia>,
    sessions: Arc<focus_tests::MockSessions>,
    dir: tempfile::TempDir,
    logs: Logs,
    settings: WeixinCodexPath,
    outbound: crate::connect::outbound::OutboundPolicy,
}

impl Fixture {
    async fn new() -> Self {
        Self {
            gateway: Gateway::start().await,
            jiajia: MockJiajia::new(),
            sessions: focus_tests::MockSessions::new(),
            dir: tempfile::tempdir().unwrap(),
            logs: Arc::new(Mutex::new(Vec::new())),
            settings: WeixinCodexPath::new(""),
            outbound: crate::connect::outbound::OutboundPolicy::new(false, "", ""),
        }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("state-jiajia.json")
    }

    fn bridge_with(&self, owner: Option<&str>, default_mode: PeerMode, push: bool) -> JiajiaBridge {
        let logs = self.logs.clone();
        JiajiaBridge::new(
            self.jiajia.clone(),
            self.gateway.client(),
            self.path(),
            owner.map(str::to_string),
            self.settings.clone(),
            BridgeSettings { default_mode, push },
            Arc::new(move |event, detail| logs.lock().unwrap().push((event.to_string(), detail))),
        )
        .with_focus(
            self.sessions.clone(),
            &self.dir.path().display().to_string(),
            "",
            self.outbound.clone(),
        )
    }

    fn bridge(&self) -> JiajiaBridge {
        self.bridge_with(Some("me"), PeerMode::Jiajia, false)
    }

    fn logs(&self) -> Vec<(String, Value)> {
        self.logs.lock().unwrap().clone()
    }
}

fn message(peer: &str, text: &str, token: &str) -> WeixinMessage {
    serde_json::from_value(json!({
        "from_user_id": peer,
        "context_token": token,
        "item_list": [{ "type": 1, "text_item": { "text": text } }]
    }))
    .unwrap()
}

async fn say(bridge: &JiajiaBridge, peer: &str, text: &str) -> Inbound {
    bridge
        .handle_inbound(&message(peer, text, &format!("ctx-{peer}")), text)
        .await
}

async fn wait_until(mut predicate: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !predicate() {
        assert!(std::time::Instant::now() < deadline, "等待测试状态超时");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn command_request(id: Value, decisions: Value) -> Value {
    json!({
        "id": id,
        "method": "item/commandExecution/requestApproval",
        "params": { "command": ["cargo", "test"], "availableDecisions": decisions }
    })
}

// ---------- 解析 ----------

#[test]
fn commands_are_parsed_in_chinese_english_and_fullwidth_slash() {
    assert_eq!(parse_command("/加加"), Some(Command::Jiajia));
    assert_eq!(parse_command(" ／直连 "), Some(Command::Direct));
    assert_eq!(parse_command("/状态"), Some(Command::Status));
    assert_eq!(parse_command("/JiaJia"), Some(Command::Jiajia));
    assert_eq!(parse_command("/direct"), Some(Command::Direct));
    assert_eq!(parse_command("/status"), Some(Command::Status));
    assert_eq!(parse_command("加加"), None);
    assert_eq!(parse_command("/reset"), None);
    assert_eq!(parse_command("/加加 帮我看看"), None);
}

#[test]
fn approval_replies_accept_digits_keywords_and_card_numbers() {
    let reply = |choice, card| Some(ApprovalReply { choice, card });
    assert_eq!(parse_approval("1"), reply(Choice::Index(1), None));
    assert_eq!(parse_approval(" 2 #3 "), reply(Choice::Index(2), Some(3)));
    assert_eq!(parse_approval("#3 2"), reply(Choice::Index(2), Some(3)));
    assert_eq!(parse_approval("1#12"), reply(Choice::Index(1), Some(12)));
    assert_eq!(parse_approval("同意"), reply(Choice::Accept, None));
    assert_eq!(parse_approval("拒绝 ＃2"), reply(Choice::Decline, Some(2)));
    assert_eq!(
        parse_approval("本会话都同意"),
        reply(Choice::AcceptForSession, None)
    );
    for text in [
        "0",
        "123",
        "1 2",
        "# 1",
        "1 #2 #3",
        "我同意",
        "1 个文件",
        "",
        "#2",
    ] {
        assert_eq!(parse_approval(text), None, "{text}");
    }
}

#[test]
fn owner_is_linked_user_or_the_single_allowlisted_peer() {
    assert_eq!(owner_peer(" me ", "a,b"), Some("me".into()));
    assert_eq!(owner_peer("", "a@im.wechat"), Some("a@im.wechat".into()));
    assert_eq!(owner_peer("", " a , b "), None);
    assert_eq!(owner_peer("", "*"), None);
    assert_eq!(owner_peer("", ""), None);
    assert_eq!(PeerMode::parse(""), PeerMode::Jiajia);
    assert_eq!(PeerMode::parse("direct"), PeerMode::Direct);
    assert_eq!(PeerMode::parse("whatever"), PeerMode::Jiajia);
}

#[test]
fn card_text_lists_the_options_the_request_supports() {
    let request = command_request(json!(7), json!(["accept", "acceptForSession", "decline"]));
    let options = card_options(&request);
    let card = CardRef {
        no: 2,
        message_id: 9,
        thread_id: "t".into(),
        title: "修 bug".into(),
        request_id: json!(7),
        options,
        focus: false,
        unseen: false,
    };
    let text = card_text(&card, &request, 0);
    assert!(
        text.starts_with("⚠️ #2 会话「修 bug」等你审批：要运行命令 `cargo test`"),
        "{text}"
    );
    assert!(
        text.ends_with("回复 1 同意 · 2 本会话都同意 · 3 拒绝"),
        "{text}"
    );
    assert!(card_text(&card, &request, 1).contains("如「1 #2」"));
    // 没给选项：默认同意 / 拒绝；只有 cancel 时不再补拒绝；对象形式的选项（网页也不显示）跳过。
    assert_eq!(
        card_options(&command_request(json!(1), Value::Null)).len(),
        2
    );
    let labels: Vec<String> = card_options(&command_request(
        json!(1),
        json!(["accept", { "x": 1 }, "cancel"]),
    ))
    .into_iter()
    .map(|option| option.label)
    .collect();
    assert_eq!(labels, ["同意", "拒绝并停止"]);
    let question = json!({ "id": 3, "method": "item/tool/requestUserInput", "params": { "questions": [{ "id": "q", "question": "用哪个方案？", "options": [{ "label": "A" }, { "label": "B" }] }] } });
    let options = card_options(&question);
    assert_eq!(
        options[1].body,
        json!({ "answers": { "q": { "answers": ["B"] } } })
    );
    assert!(card_options(&json!({ "method": "item/permissions/requestApproval" })).is_empty());
}

// ---------- 模式 ----------

#[tokio::test]
async fn unconfigured_jiajia_inherits_once_and_handles_weixin_effort_before_direct_routing() {
    let fixture = Fixture::new().await;
    fixture.jiajia.lock().model_settings = json!({"configured":false});
    let bridge = fixture
        .bridge()
        .with_model_defaults("test", "provider/sol", "medium");
    say(&bridge, "me", "/status").await;
    assert!(
        fixture
            .gateway
            .texts()
            .last()
            .unwrap()
            .contains("当前模式：加加")
    );
    assert!(
        fixture
            .gateway
            .texts()
            .last()
            .unwrap()
            .contains("模型：provider/sol\n推理强度：medium")
    );
    assert_eq!(fixture.jiajia.lock().model_settings["configured"], false);
    assert_eq!(say(&bridge, "me", "你好").await, Inbound::Handled);
    assert_eq!(
        fixture.jiajia.lock().model_settings,
        json!({"configured":true,"model":"provider/sol","effort":"medium"})
    );
    assert_eq!(say(&bridge, "me", "/new").await, Inbound::Handled);
    assert_eq!(fixture.jiajia.lock().chats, 1);
    fixture.jiajia.lock().model_settings = json!({"configured":false});
    for text in [
        "切换强度为low",
        "切换模型推理强度为 low",
        "把推理强度设置为 LOW。",
    ] {
        assert_eq!(say(&bridge, "me", text).await, Inbound::Handled);
        assert!(
            fixture
                .gateway
                .texts()
                .last()
                .unwrap()
                .contains("加加设置已更新")
        );
    }
    assert_eq!(fixture.jiajia.lock().model_settings["configured"], true);
    assert_eq!(
        fixture.jiajia.lock().model_settings["model"],
        "provider/sol"
    );
    assert_eq!(fixture.jiajia.lock().model_settings["effort"], "low");
    assert_eq!(fixture.jiajia.sent().len(), 1);
    assert_eq!(
        say(&bridge, "friend", "切换强度为low").await,
        Inbound::Handled
    );
    assert!(
        fixture
            .gateway
            .texts()
            .last()
            .unwrap()
            .contains("直连设置已更新")
    );
}

#[tokio::test]
async fn natural_language_tasks_pass_through_and_model_effort_fallback_is_consistent_across_modes()
{
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let account = uuid::Uuid::new_v4().to_string();
    let catalog = json!({
        "models": ["cpx-a/gpt-6.3-astra", "cpx-a/gpt-5", "cpx-a/gpt-no-default"],
        "modelMetadata": {
            "cpx-a/gpt-6.3-astra": {
                "defaultReasoningEffort": "high",
                "supportedReasoningEfforts": ["low", "high", "persistent"]
            },
            "cpx-a/gpt-5": {
                "defaultReasoningEffort": "medium",
                "supportedReasoningEfforts": ["low", "medium", "high"]
            },
            "cpx-a/gpt-no-default": {
                "supportedReasoningEfforts": ["low", "high"]
            }
        }
    });
    let bridge =
        fixture
            .bridge()
            .with_model_defaults(&account, "cpx-a/gpt-6.3-astra", "persistent");
    bridge.set_test_catalog(catalog);

    // 1. 普通任务句子不被自然语言设置拦截，正常交给加加
    for sentence in [
        "把模型切换到 gpt-5 后帮我排查登录报错",
        "模型切换到 X 之后还是很慢，怎么回事",
    ] {
        assert_eq!(say(&bridge, "me", sentence).await, Inbound::Handled);
        assert_eq!(fixture.jiajia.sent().last().unwrap().0, sentence);
    }

    // 2. 加加路径：先设 persistent，再只换模型到不支持 persistent 的 gpt-5 -> 回退到 medium 并说明
    fixture.jiajia.lock().model_settings =
        json!({"configured": true, "model": "cpx-a/gpt-6.3-astra", "effort": "persistent"});
    assert_eq!(say(&bridge, "me", "/Model gpt-5").await, Inbound::Handled);
    let reply = fixture.gateway.texts().pop().unwrap();
    assert!(
        reply.contains("加加设置已更新")
            && reply.contains("模型：cpx-a/gpt-5")
            && reply.contains("推理强度：medium"),
        "{reply}"
    );
    assert!(
        reply.contains("persistent") && reply.contains("默认档位"),
        "{reply}"
    );
    assert_eq!(fixture.jiajia.lock().model_settings["effort"], "medium");
    // 明确指定不支持的档位：报错并提示可用档位
    assert_eq!(
        say(&bridge, "me", "/Effort persistent").await,
        Inbound::Handled
    );
    let err = fixture.gateway.texts().pop().unwrap();
    assert!(
        err.contains("模型设置失败") && err.contains("low / medium / high"),
        "{err}"
    );

    // 3. 专注路径：只换模型回退默认档位并说明；明确指定不支持档位报错提示可用档位
    let mut view = fixture
        .sessions
        .thread_view("11111111-aaaa-4000-8000-000000000001")
        .await
        .unwrap()
        .unwrap();
    view["controls"] = json!({"model": "cpx-a/gpt-6.3-astra", "effort": "persistent"});
    fixture
        .sessions
        .set_view("11111111-aaaa-4000-8000-000000000001", view);
    say(&bridge, "me", "/focus 11111111").await;
    assert_eq!(say(&bridge, "me", "/Model gpt-5").await, Inbound::Handled);
    let reply = fixture.gateway.texts().pop().unwrap();
    assert!(
        reply.contains("专注会话设置已更新")
            && reply.contains("推理强度：medium")
            && reply.contains("persistent"),
        "{reply}"
    );
    assert_eq!(
        say(&bridge, "me", "/Model gpt-5 persistent").await,
        Inbound::Handled
    );
    let err = fixture.gateway.texts().pop().unwrap();
    assert!(
        err.contains("模型设置失败") && err.contains("low / medium / high"),
        "{err}"
    );
    say(&bridge, "me", "/exit").await;

    // 4. 直连路径：同样只换模型回退默认档位并说明，明确指定不支持档位报错并提示可用档位
    say(&bridge, "me", "/direct").await;
    assert_eq!(say(&bridge, "me", "/Model gpt-5").await, Inbound::Handled);
    let reply = fixture.gateway.texts().pop().unwrap();
    assert!(
        reply.contains("直连设置已更新")
            && reply.contains("模型：cpx-a/gpt-5")
            && reply.contains("推理强度：medium"),
        "{reply}"
    );
    assert!(
        reply.contains("persistent") && reply.contains("默认档位"),
        "{reply}"
    );
    assert_eq!(
        say(&bridge, "me", "/Effort persistent").await,
        Inbound::Handled
    );
    let err = fixture.gateway.texts().pop().unwrap();
    assert!(
        err.contains("模型设置失败") && err.contains("low / medium / high"),
        "{err}"
    );
    // 确认普通消息在直连模式下同样放行
    assert_eq!(
        say(&bridge, "me", "把模型切换到 gpt-5 后帮我排查登录报错").await,
        Inbound::Direct
    );
}

#[tokio::test]
async fn default_mode_uses_jiajia_when_available_and_falls_back_once_when_not() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    assert_eq!(say(&bridge, "me", "你好").await, Inbound::Handled);
    assert_eq!(
        fixture.jiajia.sent(),
        [("你好".to_string(), Some("微信".to_string()), Role::Full)]
    );
    wait_until(|| fixture.gateway.typing.lock().unwrap().as_slice() == [1]).await;

    fixture.jiajia.set_unavailable(Some("远程控制没开"));
    assert_eq!(say(&bridge, "me", "第二条").await, Inbound::Direct);
    assert_eq!(say(&bridge, "me", "第三条").await, Inbound::Direct);
    let texts = fixture.gateway.texts();
    assert_eq!(texts.len(), 1, "只说明一次：{texts:?}");
    assert!(
        texts[0].contains("远程控制没开") && texts[0].contains("先直接交给 Codex"),
        "{texts:?}"
    );
    assert!(
        fixture.bridge().state().fallback_noticed.contains("me"),
        "说明过的记录落盘，重启后不再重复"
    );

    // 恢复可用后照常走加加；下次再不可用会重新说明一次。
    fixture.jiajia.set_unavailable(None);
    assert_eq!(say(&bridge, "me", "第四条").await, Inbound::Handled);
    assert!(bridge.state().fallback_noticed.is_empty());
    assert_eq!(fixture.jiajia.sent().len(), 2);
}

#[tokio::test]
async fn explicit_choice_is_remembered_and_overrides_the_default() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    assert_eq!(say(&bridge, "me", "/直连").await, Inbound::Handled);
    assert!(fixture.gateway.texts()[0].contains("已切到直连"));
    assert_eq!(say(&bridge, "me", "跑一下测试").await, Inbound::Direct);
    assert!(
        fixture.jiajia.sent().is_empty(),
        "命令和直连消息都不发给加加"
    );

    // 选择持久化：重启后还是直连。
    let restarted = fixture.bridge();
    assert_eq!(say(&restarted, "me", "还是直连").await, Inbound::Direct);
    assert_eq!(say(&restarted, "me", "/jiajia").await, Inbound::Handled);
    assert_eq!(say(&restarted, "me", "现在给加加").await, Inbound::Handled);
    assert_eq!(fixture.jiajia.sent().len(), 1);

    // 默认模式是直连时，没选过的本人走直连；管理器保存的设置即时覆盖启动时的值。
    let other = Fixture::new().await;
    let direct = other.bridge_with(Some("me"), PeerMode::Direct, false);
    assert_eq!(say(&direct, "me", "hi").await, Inbound::Direct);
    other
        .settings
        .set_defaults(crate::connect::SessionDefaults {
            model: String::new(),
            reasoning_effort: String::new(),
            project_id: String::new(),
            work_dir: String::new(),
            sandbox: "read-only".into(),
            default_mode: "jiajia".into(),
            push_to_weixin: false,
        });
    assert_eq!(say(&direct, "me", "hi").await, Inbound::Handled);
}

#[tokio::test]
async fn reset_commands_still_go_to_the_direct_session_in_jiajia_mode() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    assert_eq!(say(&bridge, "me", "/reset").await, Inbound::Direct);
    assert!(fixture.jiajia.sent().is_empty());
}

#[tokio::test]
async fn discussion_commands_are_owner_only_and_never_fall_through_to_chat() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    for text in ["/讨论 A | B | C | 议题", "／DISCUSS", "/停止讨论"] {
        assert_eq!(say(&bridge, "friend", text).await, Inbound::Handled);
        assert!(
            fixture
                .gateway
                .texts()
                .last()
                .unwrap()
                .contains("只对扫码绑定的本人开放")
        );
    }
    assert_eq!(
        say(&bridge, "me", "/讨论 没指定模型").await,
        Inbound::Handled
    );
    assert!(fixture.gateway.texts().last().unwrap().contains("用法"));
    bridge.inner().discussion = Some(crate::connect::AbortOnDrop(tokio::spawn(
        std::future::pending(),
    )));
    say(&bridge, "friend", "/stop-discussion").await;
    assert!(bridge.inner().discussion.is_some());
    say(&bridge, "me", "/stop-discussion").await;
    assert!(bridge.inner().discussion.is_none());
    assert!(fixture.jiajia.sent().is_empty());
}

#[tokio::test]
async fn discussion_rejects_attachments_even_in_direct_mode_and_cancels_on_disconnect() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    say(&bridge, "me", "/direct").await;
    let image: WeixinMessage = serde_json::from_value(json!({
        "from_user_id": "me", "context_token": "ctx-me",
        "item_list": [{ "type": 2, "image_item": { "url": "http://127.0.0.1:1/x" } }]
    }))
    .unwrap();
    let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let _sender = sender;
        std::future::pending::<()>().await;
    });
    bridge.inner().discussion = Some(crate::connect::AbortOnDrop(task));
    for text in ["/讨论 A | B | C | 议题", "/stop-discussion"] {
        assert_eq!(bridge.handle_inbound(&image, text).await, Inbound::Handled);
        assert!(
            fixture
                .gateway
                .texts()
                .last()
                .unwrap()
                .contains("只接受纯文字")
        );
        assert!(bridge.inner().discussion.is_some());
    }
    assert!(fixture.jiajia.sent().is_empty());
    drop(bridge);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), receiver)
            .await
            .expect("断开微信连接后仍有讨论在运行")
            .is_err()
    );
}

#[tokio::test]
async fn discussion_delivers_each_role_and_stops_on_model_failure() {
    let fixture = Fixture::new().await;
    let models = ["A".into(), "B".into(), "C".into()];
    let mut calls = 0;
    discussion::run_rounds(
        &fixture.gateway.client(),
        "me",
        "ctx-me",
        &models,
        "topic",
        |_| {
            calls += 1;
            std::future::ready(Ok(format!("发言 {calls}")))
        },
    )
    .await;
    assert_eq!(
        fixture.gateway.texts(),
        [
            "提案人 · A\n发言 1",
            "审阅人 · B\n发言 2",
            "裁判 · C\n发言 3"
        ]
    );
    discussion::run_rounds(
        &fixture.gateway.client(),
        "me",
        "ctx-me",
        &models,
        "topic",
        |_| {
            calls += 1;
            std::future::ready(Err(anyhow::anyhow!("private failure")))
        },
    )
    .await;
    assert_eq!(calls, 4);
    let last = fixture.gateway.texts().pop().unwrap();
    assert!(last.contains("讨论已停止") && !last.contains("private failure"));
}

#[tokio::test]
async fn non_owner_contacts_cannot_use_jiajia() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    assert_eq!(say(&bridge, "friend", "你好").await, Inbound::Direct);
    assert_eq!(say(&bridge, "friend", "/加加").await, Inbound::Handled);
    assert!(fixture.gateway.texts()[0].contains("只对扫码绑定的本人开放"));
    assert!(!bridge.state().peer_modes.contains_key("friend"));
    assert_eq!(say(&bridge, "friend", "再试").await, Inbound::Direct);
    assert!(fixture.jiajia.sent().is_empty());

    // 认不出本人时谁都不能用，并提示重新扫码。
    let unknown = fixture.bridge_with(None, PeerMode::Jiajia, false);
    assert_eq!(say(&unknown, "me", "hi").await, Inbound::Direct);
    assert_eq!(say(&unknown, "me", "/加加").await, Inbound::Handled);
    assert!(fixture.gateway.texts().last().unwrap().contains("重新扫码"));
    assert!(fixture.jiajia.sent().is_empty());
}

#[tokio::test]
async fn status_reports_mode_availability_and_push() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    say(&bridge, "me", "/状态").await;
    let text = fixture.gateway.texts().pop().unwrap();
    assert!(text.contains("当前模式：加加（默认）"), "{text}");
    assert!(text.contains("加加：可用"), "{text}");
    assert!(text.contains("推送到微信：已关闭"), "{text}");
    fixture.jiajia.set_unavailable(Some("远程控制没开"));
    say(&bridge, "me", "/status").await;
    let text = fixture.gateway.texts().pop().unwrap();
    assert!(
        text.contains("先按直连处理") && text.contains("不可用（远程控制没开）"),
        "{text}"
    );
    say(&bridge, "friend", "/状态").await;
    assert!(
        fixture
            .gateway
            .texts()
            .pop()
            .unwrap()
            .contains("加加只对扫码绑定的本人开放")
    );
}

#[tokio::test]
async fn failed_attachment_download_does_not_send_empty_jiajia_turn() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    let image: WeixinMessage = serde_json::from_value(json!({
        "from_user_id": "me", "context_token": "ctx",
        "item_list": [{ "type": 2, "image_item": { "url": "http://127.0.0.1:1/x" } }]
    }))
    .unwrap();
    assert_eq!(bridge.handle_inbound(&image, "").await, Inbound::Handled);
    assert!(fixture.gateway.texts()[0].contains("附件没收到"));
    assert!(fixture.jiajia.sent().is_empty());
}

fn encrypt_weixin_media(plaintext: &[u8]) -> (Vec<u8>, String) {
    use aes_gcm::aes::{
        Aes128,
        cipher::{BlockEncryptMut, KeyInit, block_padding::Pkcs7},
    };
    use base64::{Engine, engine::general_purpose::STANDARD};
    let key: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    let ciphertext =
        ecb::Encryptor::<Aes128>::new((&key).into()).encrypt_padded_vec_mut::<Pkcs7>(plaintext);
    (
        ciphertext,
        STANDARD.encode("000102030405060708090a0b0c0d0e0f"),
    )
}

fn file_item_json(name: &str, url: &str, aes_key: &str) -> Value {
    json!({
        "type": 4,
        "file_item": {
            "file_name": name,
            "media": { "full_url": url, "aes_key": aes_key }
        }
    })
}

fn inbound_items(items: Vec<Value>) -> WeixinMessage {
    serde_json::from_value(json!({
        "from_user_id": "me",
        "context_token": "ctx-me",
        "item_list": items
    }))
    .unwrap()
}

#[tokio::test]
async fn jiajia_forwards_images_and_holds_inbox_guard() {
    use crate::remote_control::uploads::AttachmentKind;
    let fixture = Fixture::new().await;
    let png = b"\x89PNG\r\n\x1a\nfixture-img".to_vec();
    Mock::given(method("GET"))
        .and(path("/img"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(png.clone()))
        .mount(&fixture.gateway.server)
        .await;
    let bridge = fixture.bridge();
    let img_url = format!("{}/img", fixture.gateway.server.uri());

    // 图片 + 正文
    let with_text = inbound_items(vec![
        json!({ "type": 1, "text_item": { "text": "看看这张图" } }),
        json!({ "type": 2, "image_item": { "url": img_url } }),
    ]);
    assert_eq!(
        bridge.handle_inbound(&with_text, "看看这张图").await,
        Inbound::Handled
    );

    // 只有图片没有正文
    let image_only = inbound_items(vec![json!({ "type": 2, "image_item": { "url": img_url } })]);
    assert_eq!(
        bridge.handle_inbound(&image_only, "").await,
        Inbound::Handled
    );

    assert!(
        fixture.gateway.texts().is_empty(),
        "成功发图不应多出错误提示"
    );
    let details = fixture.jiajia.lock();
    assert_eq!(details.sent_details.len(), 2);
    assert_eq!(details.sent_details[0].text, "看看这张图");
    assert_eq!(details.sent_details[0].by.as_deref(), Some(SENDER_NAME));
    assert_eq!(details.sent_details[0].role, Role::Full);
    assert_eq!(details.sent_details[0].attachments.len(), 1);
    assert_eq!(
        details.sent_details[0].attachments[0].kind,
        AttachmentKind::Image
    );
    assert_eq!(
        std::fs::read(&details.sent_details[0].attachments[0].path).unwrap(),
        png
    );
    assert!(details.sent_details[0].documents.is_empty());
    assert!(
        details.sent_details[0].guard.is_some(),
        "收件目录守卫应交给加加持有"
    );

    assert_eq!(details.sent_details[1].text, "请看附件。");
    assert_eq!(details.sent_details[1].attachments.len(), 1);
    assert_eq!(
        details.sent_details[1].attachments[0].kind,
        AttachmentKind::Image
    );
    assert!(details.sent_details[1].documents.is_empty());
    assert!(details.sent_details[1].guard.is_some());
}

#[tokio::test]
async fn jiajia_inlines_small_text_files_without_exposing_local_paths() {
    let fixture = Fixture::new().await;
    let (txt_cipher, aes_key) = encrypt_weixin_media(b"hello jiajia");
    let (md_cipher, _) = encrypt_weixin_media("# 小结\n内容".as_bytes());
    Mock::given(method("GET"))
        .and(path("/note"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(txt_cipher))
        .mount(&fixture.gateway.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/spec"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(md_cipher))
        .mount(&fixture.gateway.server)
        .await;
    let bridge = fixture.bridge();
    let dir_str = fixture.dir.path().to_string_lossy().to_string();

    // 小文本 + 正文
    let with_text = inbound_items(vec![
        json!({ "type": 1, "text_item": { "text": "帮我总结" } }),
        file_item_json(
            "notes.txt",
            &format!("{}/note", fixture.gateway.server.uri()),
            &aes_key,
        ),
    ]);
    assert_eq!(
        bridge.handle_inbound(&with_text, "帮我总结").await,
        Inbound::Handled
    );

    // 只有小文本没有正文
    let doc_only = inbound_items(vec![file_item_json(
        "spec.md",
        &format!("{}/spec", fixture.gateway.server.uri()),
        &aes_key,
    )]);
    assert_eq!(bridge.handle_inbound(&doc_only, "").await, Inbound::Handled);

    assert!(fixture.gateway.texts().is_empty());
    let details = fixture.jiajia.lock();
    assert_eq!(details.sent_details.len(), 2);
    assert_eq!(details.sent_details[0].text, "帮我总结");
    assert!(
        details.sent_details[0].attachments.is_empty(),
        "普通文件不再作为附件传给加加"
    );
    assert_eq!(
        details.sent_details[0].documents,
        [("notes.txt".to_string(), "hello jiajia".to_string())]
    );
    assert!(
        !details.sent_details[0].text.contains(&dir_str)
            && !details.sent_details[0].text.contains(".codex-plus")
    );

    assert_eq!(details.sent_details[1].text, "请看附件。");
    assert!(details.sent_details[1].attachments.is_empty());
    assert_eq!(
        details.sent_details[1].documents,
        [("spec.md".to_string(), "# 小结\n内容".to_string())]
    );
}

#[tokio::test]
async fn jiajia_reports_unreadable_files_without_leaking_paths_or_sending_empty_turns() {
    let fixture = Fixture::new().await;
    let (pdf_cipher, aes_key) = encrypt_weixin_media(b"%PDF-1.7");
    let (rs_cipher, _) = encrypt_weixin_media(b"fn main() {}");
    let (big_cipher, _) = encrypt_weixin_media(&vec![b'a'; 32 * 1024 + 1]);
    let (bin_cipher, _) = encrypt_weixin_media(b"a\0b");
    let (utf8_cipher, _) = encrypt_weixin_media(b"\xff\xfe");
    for (route, body) in [
        ("/pdf", pdf_cipher),
        ("/rs", rs_cipher),
        ("/big", big_cipher),
        ("/bin", bin_cipher),
        ("/utf8", utf8_cipher),
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&fixture.gateway.server)
            .await;
    }
    let bridge = fixture.bridge();
    let dir_str = fixture.dir.path().to_string_lossy().to_string();

    // 只有读不了的文件、没有正文：回复提示并说明切到 /直连 或 /进入，不发“请看附件。”空轮次。
    let unreadable_only = inbound_items(vec![
        file_item_json(
            "../../secret-dir/report.pdf",
            &format!("{}/pdf", fixture.gateway.server.uri()),
            &aes_key,
        ),
        file_item_json(
            "main.rs",
            &format!("{}/rs", fixture.gateway.server.uri()),
            &aes_key,
        ),
        file_item_json(
            "huge.txt",
            &format!("{}/big", fixture.gateway.server.uri()),
            &aes_key,
        ),
        file_item_json(
            "bin.csv",
            &format!("{}/bin", fixture.gateway.server.uri()),
            &aes_key,
        ),
        file_item_json(
            "gbk.txt",
            &format!("{}/utf8", fixture.gateway.server.uri()),
            &aes_key,
        ),
    ]);
    assert_eq!(
        bridge.handle_inbound(&unreadable_only, "").await,
        Inbound::Handled
    );
    assert!(
        fixture.jiajia.sent().is_empty(),
        "只有读不了的文件时不能发空轮次"
    );
    let reply = fixture.gateway.texts().pop().unwrap();
    for expected in [
        "report.pdf",
        "main.rs",
        "huge.txt",
        "bin.csv",
        "gbk.txt",
        "32 KiB",
        "二进制",
        "UTF-8",
        "/直连",
        "/进入",
    ] {
        assert!(reply.contains(expected), "提示缺少 {expected}：{reply}");
    }
    for forbidden in ["secret-dir", ".codex-plus", "inbox", dir_str.as_str()] {
        assert!(
            !reply.contains(forbidden),
            "提示泄露路径 {forbidden}：{reply}"
        );
    }

    // 有正文 + 读不了的文件：正文照发，让加加知道未读到的文件名且不泄露路径。
    let with_text = inbound_items(vec![
        json!({ "type": 1, "text_item": { "text": "帮我看看这份报告" } }),
        file_item_json(
            "../../secret-dir/report.pdf",
            &format!("{}/pdf", fixture.gateway.server.uri()),
            &aes_key,
        ),
    ]);
    assert_eq!(
        bridge.handle_inbound(&with_text, "帮我看看这份报告").await,
        Inbound::Handled
    );
    let reply = fixture.gateway.texts().pop().unwrap();
    assert!(
        reply.contains("report.pdf") && reply.contains("/直连") && reply.contains("/进入"),
        "{reply}"
    );
    let details = fixture.jiajia.lock();
    assert_eq!(details.sent_details.len(), 1);
    let sent = &details.sent_details[0];
    assert!(
        sent.text.contains("帮我看看这份报告") && sent.text.contains("report.pdf"),
        "{}",
        sent.text
    );
    for forbidden in ["secret-dir", ".codex-plus", "inbox", dir_str.as_str()] {
        assert!(
            !sent.text.contains(forbidden),
            "发给加加的文字泄露路径 {forbidden}：{}",
            sent.text
        );
    }
    assert!(sent.attachments.is_empty());
    assert!(sent.documents.is_empty());
}

#[tokio::test]
async fn jiajia_enforces_cumulative_text_budget_per_message() {
    let fixture = Fixture::new().await;
    let first_body = "a".repeat(20 * 1024);
    let second_body = "b".repeat(20 * 1024);
    let (first_cipher, aes_key) = encrypt_weixin_media(first_body.as_bytes());
    let (second_cipher, _) = encrypt_weixin_media(second_body.as_bytes());
    Mock::given(method("GET"))
        .and(path("/p1"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(first_cipher))
        .mount(&fixture.gateway.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/p2"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(second_cipher))
        .mount(&fixture.gateway.server)
        .await;
    let bridge = fixture.bridge();
    let msg = inbound_items(vec![
        json!({ "type": 1, "text_item": { "text": "合并看看" } }),
        file_item_json(
            "part1.txt",
            &format!("{}/p1", fixture.gateway.server.uri()),
            &aes_key,
        ),
        file_item_json(
            "part2.txt",
            &format!("{}/p2", fixture.gateway.server.uri()),
            &aes_key,
        ),
    ]);
    assert_eq!(
        bridge.handle_inbound(&msg, "合并看看").await,
        Inbound::Handled
    );
    let reply = fixture.gateway.texts().pop().unwrap();
    assert!(
        reply.contains("part2.txt")
            && reply.contains("累计超过 32 KiB")
            && reply.contains("/直连")
            && reply.contains("/进入"),
        "{reply}"
    );
    assert!(
        !reply.contains("part1.txt"),
        "第一个文件在预算内不应报错：{reply}"
    );
    let details = fixture.jiajia.lock();
    assert_eq!(details.sent_details.len(), 1);
    let sent = &details.sent_details[0];
    assert!(sent.attachments.is_empty());
    assert_eq!(sent.documents, [("part1.txt".to_string(), first_body)]);
    assert!(sent.text.contains("合并看看") && sent.text.contains("part2.txt"));
    assert!(!sent.text.contains(".codex-plus"));
}

#[tokio::test]
async fn jiajia_handles_partial_attachment_failures() {
    use crate::remote_control::uploads::AttachmentKind;
    let fixture = Fixture::new().await;
    let png = b"\x89PNG\r\n\x1a\npartial-ok".to_vec();
    let (pdf_cipher, aes_key) = encrypt_weixin_media(b"%PDF-1.7");
    Mock::given(method("GET"))
        .and(path("/ok-img"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(png.clone()))
        .mount(&fixture.gateway.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/denied"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&fixture.gateway.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/manual"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(pdf_cipher))
        .mount(&fixture.gateway.server)
        .await;
    let bridge = fixture.bridge();
    let msg = inbound_items(vec![
        json!({ "type": 2, "image_item": { "url": format!("{}/ok-img", fixture.gateway.server.uri()) } }),
        json!({ "type": 2, "image_item": { "url": format!("{}/denied", fixture.gateway.server.uri()) } }),
        file_item_json(
            "manual.pdf",
            &format!("{}/manual", fixture.gateway.server.uri()),
            &aes_key,
        ),
    ]);
    assert_eq!(bridge.handle_inbound(&msg, "").await, Inbound::Handled);
    let texts = fixture.gateway.texts();
    assert!(texts.iter().any(|t| t.contains("附件没收到")), "{texts:?}");
    assert!(
        texts
            .iter()
            .any(|t| t.contains("manual.pdf") && t.contains("/直连") && t.contains("/进入")),
        "{texts:?}"
    );
    let details = fixture.jiajia.lock();
    assert_eq!(details.sent_details.len(), 1);
    let sent = &details.sent_details[0];
    assert!(
        sent.text.starts_with("请看附件。") && sent.text.contains("manual.pdf"),
        "{}",
        sent.text
    );
    assert_eq!(sent.attachments.len(), 1);
    assert_eq!(sent.attachments[0].kind, AttachmentKind::Image);
    assert_eq!(std::fs::read(&sent.attachments[0].path).unwrap(), png);
    assert!(sent.documents.is_empty());
}

#[tokio::test]
async fn jiajia_plain_text_does_not_download_or_create_inbox() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    assert_eq!(say(&bridge, "me", "今天有什么进展").await, Inbound::Handled);
    let requests = fixture.gateway.server.received_requests().await.unwrap();
    assert!(
        requests.iter().all(|req| req.method != "GET"),
        "无附件消息不应发起任何媒体下载请求"
    );
    assert!(
        !fixture.dir.path().join(".codex-plus").exists(),
        "无附件消息不应创建收件目录"
    );
    let details = fixture.jiajia.lock();
    assert_eq!(details.sent_details.len(), 1);
    assert_eq!(details.sent_details[0].text, "今天有什么进展");
    assert!(details.sent_details[0].attachments.is_empty());
    assert!(details.sent_details[0].documents.is_empty());
    assert!(details.sent_details[0].guard.is_none());
}

// ---------- 转发 ----------

#[tokio::test]
async fn forwarder_sends_jiajia_web_inputs_replies_and_cards_without_echo() {
    let fixture = Fixture::new().await;
    fixture.jiajia.push("bot", "很早以前的回复", None, None);
    let bridge = fixture.bridge();
    bridge.forward_once().await;
    assert!(
        fixture.gateway.texts().is_empty(),
        "第一次只记位置，不重放旧记录"
    );

    say(&bridge, "me", "帮我看看会话").await;
    fixture.jiajia.push("bot", "都在跑，没什么事", None, None);
    fixture
        .jiajia
        .push("user", "网页上说的话", Some("本机浏览器"), None);
    fixture.jiajia.push("bot", "回网页的话", None, None);
    fixture.jiajia.push("event", "「部署」跑完了", None, None);
    fixture.jiajia.push_card(
        "thread-1",
        "部署",
        command_request(json!(7), json!(["accept", "decline"])),
    );
    bridge.forward_once().await;
    let texts = fixture.gateway.texts();
    assert_eq!(texts.len(), 4, "{texts:?}");
    assert_eq!(texts[0], "都在跑，没什么事");
    assert_eq!(texts[1], "电脑端：网页上说的话");
    assert_eq!(texts[2], "回网页的话");
    assert!(
        texts[3].starts_with("⚠️ #1 会话「部署」等你审批")
            && texts[3].contains("回复 1 同意 · 2 拒绝"),
        "{texts:?}"
    );
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("帮我看看会话") || text.contains("「部署」跑完了"))
    );
    assert!(
        fixture
            .gateway
            .tokens
            .lock()
            .unwrap()
            .iter()
            .all(|token| token == "ctx-me"),
        "用本人最近一次的 token"
    );
    assert_eq!(
        fixture.gateway.typing.lock().unwrap().as_slice(),
        [1, 2],
        "回复送到后收起正在输入"
    );
    let logs = fixture.logs();
    assert!(
        logs.iter()
            .all(|(event, detail)| event == "weixin.jiajia_push" && detail["ok"] == true),
        "{logs:?}"
    );
    assert_eq!(bridge.state().cards.len(), 1);
}

#[tokio::test]
async fn card_digits_map_to_respond_and_handled_requests_are_rejected() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    bridge.forward_once().await;
    say(&bridge, "me", "开始").await;
    let first = fixture.jiajia.push_card(
        "thread-1",
        "修 bug",
        command_request(json!(7), json!(["accept", "acceptForSession", "decline"])),
    );
    bridge.forward_once().await;
    assert_eq!(say(&bridge, "me", "2").await, Inbound::Handled);
    assert_eq!(
        fixture.jiajia.lock().responded,
        [(
            "thread-1".to_string(),
            json!(7),
            json!({ "decision": "acceptForSession" })
        )]
    );
    assert_eq!(fixture.jiajia.lock().resolved, [first]);
    assert!(
        fixture
            .gateway
            .texts()
            .last()
            .unwrap()
            .contains("已回复「本会话都同意」：#1 会话「修 bug」")
    );
    assert!(bridge.state().cards.is_empty());

    // 新卡片复用空出来的编号；请求已经不挂着了（在桌面处理过）：不发，回「已经处理过了」。
    let second = fixture.jiajia.push_card(
        "thread-2",
        "部署",
        command_request(json!("req-9"), json!(["accept", "decline"])),
    );
    fixture.jiajia.lock().live.clear();
    bridge.forward_once().await;
    assert!(
        fixture
            .gateway
            .texts()
            .last()
            .unwrap()
            .starts_with("⚠️ #1 会话「部署」")
    );
    assert_eq!(say(&bridge, "me", "同意").await, Inbound::Handled);
    assert_eq!(
        fixture.gateway.texts().last().unwrap(),
        "这个请求已经处理过了。"
    );
    assert_eq!(fixture.jiajia.lock().responded.len(), 1);
    assert_eq!(fixture.jiajia.lock().resolved, [first, second]);

    // 没有卡片时数字就是普通消息，照常交给加加。
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert_eq!(fixture.jiajia.sent().last().unwrap().0, "1");
}

#[tokio::test]
async fn several_pending_cards_are_told_apart_by_number() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    bridge.forward_once().await;
    say(&bridge, "me", "开始").await;
    fixture.jiajia.push_card(
        "thread-1",
        "一号",
        command_request(json!(1), json!(["accept", "decline"])),
    );
    fixture.jiajia.push_card(
        "thread-2",
        "二号",
        command_request(json!(2), json!(["accept", "cancel"])),
    );
    bridge.forward_once().await;
    assert!(
        fixture
            .gateway
            .texts()
            .last()
            .unwrap()
            .contains("同时还有 1 张待处理，回复时带上编号，如「1 #2」")
    );

    say(&bridge, "me", "1").await;
    assert!(
        fixture
            .gateway
            .texts()
            .last()
            .unwrap()
            .contains("现在有 2 张待处理的卡片（#1 #2）")
    );
    assert!(fixture.jiajia.lock().responded.is_empty());
    say(&bridge, "me", "1 #5").await;
    assert!(
        fixture
            .gateway
            .texts()
            .last()
            .unwrap()
            .contains("没有编号 #5")
    );
    say(&bridge, "me", "3 #2").await;
    assert!(
        fixture
            .gateway
            .texts()
            .last()
            .unwrap()
            .contains("卡片 #2 可以回复：1 同意 · 2 拒绝并停止")
    );

    say(&bridge, "me", "拒绝 #2").await;
    // 处理完一张卡片后 card_prompt 清零：光秃秃的数字不再默认批准另一张卡片，需要带编号。
    say(&bridge, "me", "1").await;
    assert_eq!(
        fixture.jiajia.lock().responded.len(),
        1,
        "处理完卡片后光秃秃的数字不误批其他卡片"
    );
    assert_eq!(fixture.jiajia.sent().last().unwrap().0, "1");
    say(&bridge, "me", "1 #1").await;
    let responded = fixture.jiajia.lock().responded.clone();
    assert_eq!(
        responded[0],
        (
            "thread-2".to_string(),
            json!(2),
            json!({ "decision": "cancel" })
        ),
        "只有 cancel 时「拒绝」就是它"
    );
    assert_eq!(
        responded[1],
        (
            "thread-1".to_string(),
            json!(1),
            json!({ "decision": "accept" })
        ),
        "带编号正常批准剩下的卡片"
    );
}

/// 卡片之后加加又说了话（比如问「选 1 还是 2」）：光秃秃的数字是在回答加加，要带编号才算审批。
#[tokio::test]
async fn bare_digits_only_approve_right_after_a_card() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    bridge.forward_once().await;
    say(&bridge, "me", "开始").await;
    fixture.jiajia.push_card(
        "thread-1",
        "一号",
        command_request(json!(1), json!(["accept", "decline"])),
    );
    fixture
        .jiajia
        .push("bot", "另外，你想先修 1 还是 2？", None, None);
    bridge.forward_once().await;
    assert_eq!(say(&bridge, "me", "2").await, Inbound::Handled);
    assert_eq!(fixture.jiajia.sent().last().unwrap().0, "2", "数字交给加加");
    assert!(fixture.jiajia.lock().responded.is_empty());
    assert_eq!(say(&bridge, "me", "1 #1").await, Inbound::Handled);
    assert_eq!(
        fixture.jiajia.lock().responded,
        [(
            "thread-1".to_string(),
            json!(1),
            json!({ "decision": "accept" })
        )]
    );

    // 本人说了别的之后也一样。
    fixture.jiajia.push_card(
        "thread-2",
        "二号",
        command_request(json!(2), json!(["accept", "decline"])),
    );
    bridge.forward_once().await;
    say(&bridge, "me", "先别管它").await;
    say(&bridge, "me", "1").await;
    assert_eq!(fixture.jiajia.lock().responded.len(), 1);
    assert_eq!(fixture.jiajia.sent().last().unwrap().0, "1");
}

#[tokio::test]
async fn cards_handled_on_the_web_are_dropped_from_weixin() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    bridge.forward_once().await;
    say(&bridge, "me", "开始").await;
    let card = fixture.jiajia.push_card(
        "thread-1",
        "一号",
        command_request(json!(1), json!(["accept", "decline"])),
    );
    bridge.forward_once().await;
    assert_eq!(bridge.state().cards.len(), 1);
    fixture.jiajia.resolve_elsewhere(card);
    bridge.forward_once().await;
    assert!(bridge.state().cards.is_empty());
    let sent_before = fixture.gateway.texts().len();
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert_eq!(
        fixture.jiajia.sent().last().unwrap().0,
        "1",
        "卡片没了，数字照常发给加加"
    );
    assert_eq!(
        fixture.gateway.texts().len(),
        sent_before,
        "网页处理卡片不在微信刷屏"
    );
}

#[tokio::test]
async fn nothing_is_pushed_outside_a_conversation_when_push_is_off() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    bridge.seed_tokens(&BTreeMap::from([("me".to_string(), "saved".to_string())]));
    bridge.forward_once().await;
    fixture.jiajia.push("event", "「部署」出错了", None, None);
    fixture
        .jiajia
        .push("bot", "部署出错了，原因是…", None, None);
    fixture
        .jiajia
        .push("notice", "「部署」出错了：网络断了", None, None);
    fixture.jiajia.push_card(
        "thread-1",
        "部署",
        command_request(json!(1), json!(["accept", "decline"])),
    );
    bridge.forward_once().await;
    assert!(fixture.gateway.texts().is_empty());
    assert!(bridge.state().cards.is_empty());
}

#[tokio::test]
async fn push_in_direct_mode_queues_failures_and_backfills_on_the_next_message() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Direct, true);
    bridge.seed_tokens(&BTreeMap::from([(
        "me".to_string(),
        "saved-token".to_string(),
    )]));
    bridge.forward_once().await;

    // 推送开着：直连模式也收卡片和提醒；网页上的对话不推，事件引出的加加回复推。
    fixture
        .jiajia
        .push("user", "网页问的", Some("本机浏览器"), None);
    fixture.jiajia.push("bot", "网页的回答", None, None);
    fixture.jiajia.push("event", "「部署」跑完了", None, None);
    fixture
        .jiajia
        .push("bot", "部署跑完了，一切正常", None, None);
    bridge.forward_once().await;
    assert_eq!(fixture.gateway.texts(), ["部署跑完了，一切正常"]);
    assert_eq!(
        fixture.gateway.tokens.lock().unwrap().as_slice(),
        ["saved-token"]
    );

    // token 失效：发送失败存起来，之后的推送不再硬试。
    fixture.gateway.fail.store(true, Ordering::SeqCst);
    let card = fixture.jiajia.push_card(
        "thread-1",
        "部署",
        command_request(json!(5), json!(["accept", "decline"])),
    );
    fixture
        .jiajia
        .push("notice", "「测试」出错了：断言失败", None, None);
    bridge.forward_once().await;
    let state = fixture.bridge().state();
    assert_eq!(state.pending.len(), 2, "待补发的推送落盘");
    assert_eq!(state.pending[0].card, Some(card));
    let attempts = fixture
        .gateway
        .server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/ilink/bot/sendmessage")
        .count();
    assert_eq!(attempts, 2, "失败一次后不再用同一个 token 硬试");
    let logs = fixture.logs();
    let failures: Vec<&Value> = logs
        .iter()
        .filter(|(_, detail)| detail["ok"] == false)
        .map(|(_, detail)| detail)
        .collect();
    assert_eq!(failures[0]["reason"], "sendFailed");
    assert_eq!(failures[1]["reason"], "tokenFailed");
    let logged = serde_json::to_string(&logs).unwrap();
    assert!(
        !logged.contains("saved-token")
            && !logged.contains("断言失败")
            && !logged.contains("cargo test"),
        "日志不记 token 和正文：{logged}"
    );

    // 本人下次发消息：先补发「你不在时」，再照常直连处理这条消息；补发里的卡片照样能审批。
    fixture.gateway.fail.store(false, Ordering::SeqCst);
    assert_eq!(say(&bridge, "me", "我回来了").await, Inbound::Direct);
    let backfill = fixture.gateway.texts().pop().unwrap();
    assert!(
        backfill.starts_with("你不在时：")
            && backfill.contains("⚠️ #1 会话「部署」")
            && backfill.contains("🔔 会话「测试」出错了"),
        "{backfill}"
    );
    assert_eq!(
        fixture.gateway.tokens.lock().unwrap().last().unwrap(),
        "ctx-me",
        "补发用新 token"
    );
    assert!(bridge.state().pending.is_empty());
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert_eq!(
        fixture.jiajia.lock().responded,
        [(
            "thread-1".to_string(),
            json!(5),
            json!({ "decision": "accept" })
        )]
    );
    assert!(
        fixture
            .logs()
            .iter()
            .any(|(event, detail)| event == "weixin.jiajia_backlog" && detail["ok"] == true)
    );
}

#[tokio::test]
async fn fresh_inbound_during_a_rejected_push_flushes_it_without_a_second_prompt() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Direct, true);
    bridge.note_token("me", "old");
    let received = Arc::new(tokio::sync::Notify::new());
    let signal = received.clone();
    Mock::given(method("POST"))
        .and(path("/ilink/bot/sendmessage"))
        .respond_with(move |_: &Request| {
            signal.notify_one();
            ResponseTemplate::new(200)
                .set_body_json(json!({"ret":-2}))
                .set_delay(Duration::from_millis(100))
        })
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&fixture.gateway.server)
        .await;
    tokio::join!(
        bridge.deliver(Kind::Reply, "同步".into(), None, None),
        async {
            tokio::time::timeout(Duration::from_secs(3), received.notified())
                .await
                .unwrap();
            say(&bridge, "me", "继续").await;
        }
    );
    assert!(bridge.state().pending.is_empty());
    assert_eq!(fixture.gateway.texts(), [format!("{BACKLOG_HEADER}同步")]);
    assert_eq!(
        fixture.gateway.tokens.lock().unwrap().as_slice(),
        ["ctx-me"]
    );
}

#[tokio::test]
async fn long_replies_resume_after_each_confirmed_chunk_even_across_restart() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Direct, true);
    bridge.note_token("me", "old");
    let first = "甲".repeat(MAX_REPLY_CHARS);
    let second = "乙".repeat(MAX_REPLY_CHARS - BACKLOG_HEADER.chars().count());
    let tail = "丙".repeat(1500);
    for failed_text in [
        format!("{second}{}", "丙".repeat(BACKLOG_HEADER.chars().count())),
        format!("{BACKLOG_HEADER}{tail}"),
    ] {
        Mock::given(method("POST"))
            .and(path("/ilink/bot/sendmessage"))
            .and(move |r: &Request| {
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                body["msg"]["item_list"][0]["text_item"]["text"] == failed_text
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ret":-2})))
            .with_priority(1)
            .up_to_n_times(1)
            .mount(&fixture.gateway.server)
            .await;
    }
    bridge
        .deliver(Kind::Reply, format!("{first}{second}{tail}"), None, None)
        .await;
    assert_eq!(fixture.gateway.texts(), [first.clone()]);
    assert_eq!(bridge.state().pending.len(), 2);
    say(&bridge, "me", "继续").await;
    assert_eq!(bridge.state().pending.len(), 1);
    assert_eq!(bridge.state().pending[0].text, tail);
    let restarted = fixture.bridge_with(Some("me"), PeerMode::Direct, true);
    say(&restarted, "me", "继续").await;
    assert!(restarted.state().pending.is_empty());
    assert_eq!(
        fixture.gateway.texts(),
        [
            first,
            format!("{BACKLOG_HEADER}{second}"),
            format!("{BACKLOG_HEADER}{tail}")
        ]
    );
}

#[tokio::test]
async fn backfill_skips_cards_that_were_handled_meanwhile() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Direct, true);
    bridge.forward_once().await;
    // 还没收到过本人的消息（没有 token）：直接存起来。
    let card = fixture.jiajia.push_card(
        "thread-1",
        "部署",
        command_request(json!(5), json!(["accept", "decline"])),
    );
    bridge.forward_once().await;
    assert_eq!(fixture.logs()[0].1["reason"], "noToken");
    fixture.jiajia.resolve_elsewhere(card);
    bridge.forward_once().await;
    assert_eq!(say(&bridge, "me", "在吗").await, Inbound::Direct);
    assert!(
        fixture.gateway.texts().is_empty(),
        "卡片已在别处处理，不再补发"
    );
    assert!(bridge.state().pending.is_empty());
}

// ---------- 接进真实的消息循环 ----------

#[tokio::test]
async fn interrupted_batch_replays_only_the_unfinished_messages_before_advancing_cursor() {
    use crate::connect::{
        WeixinConnectConfig, run_weixin_connect_with_jiajia, session_store::ConnectSessionStore,
    };

    let dir = tempfile::tempdir().unwrap();
    let store = ConnectSessionStore::new(dir.path().join("state.json"));
    let mut state = store.load().unwrap();
    state.get_updates_buf = "before".into();
    store.save(&state).unwrap();
    let server = MockServer::start().await;
    let stop = Arc::new(AtomicBool::new(false));
    let polls = Arc::new(Mutex::new(Vec::new()));
    let replies = Arc::new(Mutex::new(Vec::new()));
    let messages: Vec<_> = (1..=3)
        .map(|id| {
            json!({
                "message_id": id, "from_user_id": "me", "message_type": 1, "message_state": 2,
                "item_list": [{"type": 1, "text_item": {"text": "/help"}}],
                "context_token": format!("fixture-{id}")
            })
        })
        .collect();
    let keys: Vec<_> = messages
        .iter()
        .map(|message| {
            serde_json::from_value::<WeixinMessage>(message.clone())
                .unwrap()
                .dedup_key()
        })
        .collect();
    let (requested, finish) = (polls.clone(), stop.clone());
    Mock::given(path("/ilink/bot/getupdates"))
        .respond_with(move |request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let cursor = body["get_updates_buf"].as_str().unwrap();
            requested.lock().unwrap().push(cursor.to_owned());
            let batch = if cursor == "before" {
                messages.clone()
            } else {
                finish.store(true, Ordering::SeqCst);
                vec![]
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"ret": 0, "msgs": batch, "get_updates_buf": "after"}))
        })
        .mount(&server)
        .await;
    let (sent, interrupt) = (replies.clone(), stop.clone());
    Mock::given(path("/ilink/bot/sendmessage"))
        .respond_with(move |request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let mut sent = sent.lock().unwrap();
            sent.push(body["msg"]["context_token"].as_str().unwrap().to_owned());
            if sent.len() == 2 {
                interrupt.store(true, Ordering::SeqCst);
            }
            ResponseTemplate::new(200).set_body_json(json!({"ret": 0}))
        })
        .mount(&server)
        .await;
    let run = || {
        run_weixin_connect_with_jiajia(
            WeixinConnectConfig {
                base_url: server.uri(),
                token: "fixture".into(),
                account_id: "batch-test".into(),
                linked_user_id: "me".into(),
                work_dir: dir.path().display().to_string(),
                ..Default::default()
            },
            stop.clone(),
            Default::default(),
            WeixinCodexPath::new(""),
            crate::connect::outbound::OutboundPolicy::new(false, "", ""),
            store.clone(),
            MockJiajia::new(),
            Arc::new(|_, _| {}),
        )
    };
    tokio::time::timeout(Duration::from_secs(30), run())
        .await
        .unwrap()
        .unwrap();
    let interrupted = store.load().unwrap();
    assert_eq!(interrupted.get_updates_buf, "before");
    assert!(interrupted.is_processed(&keys[0]) && interrupted.is_processed(&keys[1]));
    assert!(!interrupted.is_processed(&keys[2]));

    stop.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(30), run())
        .await
        .unwrap()
        .unwrap();
    let completed = store.load().unwrap();
    assert_eq!(completed.get_updates_buf, "after");
    assert!(keys.iter().all(|key| completed.is_processed(key)));
    assert_eq!(*polls.lock().unwrap(), ["before", "before", "after"]);
    assert_eq!(
        *replies.lock().unwrap(),
        ["fixture-1", "fixture-2", "fixture-3"]
    );
}

/// 用假微信网关驱动真实的连接循环：本人的消息交给加加（不起 Codex），加加的回复由后台任务发回微信。
#[tokio::test]
async fn connect_loop_routes_owner_messages_to_jiajia_and_forwards_replies() {
    let fixture = Fixture::new().await;
    let now = super::super::now_ms();
    let updates = json!({
        "ret": 0,
        "msgs": [{
            "seq": 1, "message_id": 42, "from_user_id": "me", "client_id": "loop-test",
            "create_time_ms": now as i64, "message_type": 1, "message_state": 2,
            "item_list": [{ "type": 1, "text_item": { "text": "帮我看看会话" } }],
            "context_token": "loop-ctx"
        }],
        "get_updates_buf": "YnVm",
        "longpolling_timeout_ms": 1000
    });
    Mock::given(method("POST"))
        .and(path("/ilink/bot/getupdates"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(updates)
                .set_delay(Duration::from_millis(200)),
        )
        .mount(&fixture.gateway.server)
        .await;
    let config = crate::connect::WeixinConnectConfig {
        base_url: fixture.gateway.server.uri(),
        token: "fixture-token".into(),
        account_id: "loop-test".into(),
        linked_user_id: "me".into(),
        work_dir: fixture.dir.path().display().to_string(),
        ..Default::default()
    };
    let status: crate::connect::SharedWeixinConnectStatus =
        Arc::new(Mutex::new(Default::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let logs = fixture.logs.clone();
    let task = tokio::spawn(crate::connect::run_weixin_connect_with_jiajia(
        config,
        stop.clone(),
        status.clone(),
        WeixinCodexPath::new(""),
        crate::connect::outbound::OutboundPolicy::new(false, "", ""),
        crate::connect::session_store::ConnectSessionStore::new(
            fixture.dir.path().join("connect-state.json"),
        ),
        fixture.jiajia.clone(),
        Arc::new(move |event, detail| logs.lock().unwrap().push((event.to_string(), detail))),
    ));
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while fixture.jiajia.sent().is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        fixture.jiajia.sent(),
        [(
            "帮我看看会话".to_string(),
            Some("微信".to_string()),
            Role::Full
        )],
        "同一条消息只处理一次"
    );
    fixture.jiajia.push("bot", "两个会话都在跑", None, None);
    while !fixture
        .gateway
        .texts()
        .iter()
        .any(|text| text == "两个会话都在跑")
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        fixture
            .gateway
            .texts()
            .iter()
            .any(|text| text == "两个会话都在跑"),
        "未收到加加回复"
    );
    wait_until(|| status.lock().unwrap().processed_messages == 1).await;
    stop.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(fixture.gateway.texts(), ["两个会话都在跑"]);
    assert_eq!(
        fixture.gateway.tokens.lock().unwrap().as_slice(),
        ["loop-ctx"]
    );
    assert_eq!(status.lock().unwrap().processed_messages, 1);
}

#[path = "jiajia_focus_tests.rs"]
mod focus_tests;
