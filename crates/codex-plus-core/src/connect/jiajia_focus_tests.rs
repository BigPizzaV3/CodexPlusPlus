//! 微信专注模式：假的远程控制会话（[`MockSessions`]）+ 假的加加 + 假微信网关，不碰真实微信和侧车。

use std::path::Path;

use super::*;
use crate::connect::jiajia_bridge::focus::{
    LIST_TTL_MS, SessionPort, ThreadSummary, pick_project, session_line, turn_report,
};
use crate::remote_control::uploads::{Attachment, AttachmentKind};
use crate::remote_control::{WEIXIN_FOCUS_BUSY, WEIXIN_FOCUS_DISABLED};

const T1: &str = "11111111-aaaa-4000-8000-000000000001";
const T2: &str = "22222222-bbbb-4000-8000-000000000002";

// ---------- 假的远程控制会话 ----------

#[derive(Default)]
struct SessionsState {
    send_failed: bool,
    update_model_failed: bool,
    last_client_id: String,
    off: bool,
    busy: bool,
    /// 还能通过几次权限检查，用完后变成 `busy`（测试读完会话之后服务才开始切换）。
    checks_before_busy: Option<usize>,
    /// 改完模型后桌面同时放宽到这个沙箱等级（测试核对和发送之间的变化）。
    widen_on_update: Option<&'static str>,
    threads: Vec<ThreadSummary>,
    projects: Vec<Value>,
    views: HashMap<String, Value>,
    /// (会话, 文字, 附件)
    sent: Vec<(String, String, Vec<Attachment>)>,
    created: Vec<(String, String)>,
    created_projects: Vec<Option<String>>,
    responded: Vec<(String, Value, Value)>,
    /// 测试竞态用：thread_view 开始时发信号、再等放行信号。
    view_started: Option<tokio::sync::oneshot::Sender<()>>,
    view_resume: Option<tokio::sync::oneshot::Receiver<()>>,
    /// 发送期间触发的钩子（测试 forward_occupied 的时序与基线）。
    on_send: Option<Box<dyn FnMut(&mut HashMap<String, Value>) + Send>>,
}

pub(super) struct MockSessions(Mutex<SessionsState>);

impl MockSessions {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(SessionsState::default())))
    }

    fn lock(&self) -> MutexGuard<'_, SessionsState> {
        self.0.lock().unwrap()
    }

    /// 加一个会话（列表里排在最前面）和它的视图。
    fn add(&self, id: &str, title: &str, cwd: &str, state: &str, view: Value) {
        let mut sessions = self.lock();
        sessions.threads.insert(
            0,
            ThreadSummary {
                id: id.into(),
                title: title.into(),
                cwd: cwd.into(),
                state: state.into(),
                updated_at: now_ms() / 1000 - 180,
            },
        );
        sessions.views.insert(id.into(), view);
    }

    pub(super) fn set_view(&self, id: &str, view: Value) {
        self.lock().views.insert(id.into(), view);
    }

    /// 会话被删了。
    fn remove(&self, id: &str) {
        let mut sessions = self.lock();
        sessions.views.remove(id);
        sessions.threads.retain(|thread| thread.id != id);
    }

    fn sent(&self) -> Vec<(String, String, usize)> {
        self.lock()
            .sent
            .iter()
            .map(|(id, text, attachments)| (id.clone(), text.clone(), attachments.len()))
            .collect()
    }
}

#[async_trait]
impl SessionPort for MockSessions {
    async fn update_model(&self, thread_id: &str, change: &Value) -> anyhow::Result<()> {
        let mut state = self.lock();
        anyhow::ensure!(!state.update_model_failed, "桌面拒绝更新模型");
        let widened = state.widen_on_update;
        let controls = &mut state.views.get_mut(thread_id).unwrap()["controls"];
        for (key, value) in change.as_object().unwrap() {
            controls[key] = value.clone();
        }
        if let Some(sandbox) = widened {
            controls["sandbox"] = json!(sandbox);
        }
        Ok(())
    }

    fn check_access(&self) -> anyhow::Result<()> {
        let mut state = self.lock();
        match &mut state.checks_before_busy {
            Some(0) => (state.busy, state.checks_before_busy) = (true, None),
            Some(left) => *left -= 1,
            None => {}
        }
        anyhow::ensure!(!state.busy, "{WEIXIN_FOCUS_BUSY}");
        anyhow::ensure!(!state.off, "{WEIXIN_FOCUS_DISABLED}");
        Ok(())
    }

    async fn list_threads(&self) -> anyhow::Result<Vec<ThreadSummary>> {
        Ok(self.lock().threads.clone())
    }

    async fn list_projects(&self) -> anyhow::Result<Vec<Value>> {
        Ok(self.lock().projects.clone())
    }

    async fn thread_view(&self, thread_id: &str) -> anyhow::Result<Option<Value>> {
        let resume = {
            let mut state = self.lock();
            if let Some(started) = state.view_started.take() {
                let _ = started.send(());
            }
            state.view_resume.take()
        };
        if let Some(resume) = resume {
            let _ = resume.await;
        }
        Ok(self.lock().views.get(thread_id).cloned())
    }

    async fn send(
        &self,
        thread_id: &str,
        text: &str,
        attachments: &[Attachment],
        client_id: String,
    ) -> anyhow::Result<bool> {
        let mut sessions = self.lock();
        if let Some(mut hook) = sessions.on_send.take() {
            hook(&mut sessions.views);
        }
        anyhow::ensure!(!sessions.send_failed, "桌面拒绝发送");
        if !sessions.views.contains_key(thread_id) {
            anyhow::bail!("找不到这个会话");
        }
        sessions.last_client_id = client_id;
        sessions
            .sent
            .push((thread_id.into(), text.into(), attachments.to_vec()));
        Ok(false)
    }

    async fn create_thread(
        &self,
        cwd: Option<&str>,
        project: Option<&Value>,
        title: &str,
    ) -> anyhow::Result<String> {
        let cwd = cwd.unwrap_or_default();
        let id = {
            let mut state = self.lock();
            let id = format!(
                "c0ffee{:02x}-0000-4000-8000-000000000000",
                state.created.len()
            );
            state.created.push((cwd.into(), title.into()));
            state
                .created_projects
                .push(project.map(|project| project["id"].as_str().unwrap().to_string()));
            id
        };
        self.add(
            &id,
            title,
            cwd,
            "空闲",
            view(&id, title, cwd, "idle", json!([]), json!([])),
        );
        Ok(id)
    }

    async fn respond(
        &self,
        thread_id: &str,
        request_id: &Value,
        body: &Value,
    ) -> anyhow::Result<bool> {
        let mut sessions = self.lock();
        let key = request_id.to_string();
        if !sessions.views.get(thread_id).is_some_and(|view| {
            events::snapshot(view)
                .requests
                .iter()
                .any(|(id, _)| id == &key)
        }) {
            return Ok(false);
        }
        sessions
            .responded
            .push((thread_id.into(), request_id.clone(), body.clone()));
        Ok(true)
    }
}

fn view(id: &str, title: &str, cwd: &str, runtime: &str, turns: Value, requests: Value) -> Value {
    json!({ "threadId": id, "title": title, "cwd": cwd, "runtime": runtime, "turns": turns, "requests": requests })
}

fn turn(id: &str, status: &str, items: Value) -> Value {
    json!({ "turnId": id, "status": status, "items": items })
}

fn agent(text: &str) -> Value {
    json!({ "type": "agentMessage", "text": text })
}

impl Fixture {
    /// 一个叫「重构登录」的空闲会话（项目目录在临时目录里），上一轮回过「登录页改好了」。
    pub(super) fn add_login_thread(&self) -> String {
        let cwd = self.dir.path().join("CodexPlusPlus");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd = cwd.display().to_string();
        let turns = json!([turn(
            "t-old",
            "completed",
            json!([{ "type": "userMessage", "text": "重构登录" }, agent("登录页改好了")])
        )]);
        self.sessions.add(
            T1,
            "重构登录",
            &cwd,
            "空闲",
            view(T1, "重构登录", &cwd, "idle", turns, json!([])),
        );
        cwd
    }

    fn last_text(&self) -> String {
        self.gateway.texts().pop().unwrap_or_default()
    }
}

// ---------- 解析与纯函数 ----------

#[test]
fn focus_commands_parse_with_args_aliases_and_fullwidth_slash() {
    assert_eq!(parse_command("/会话"), Some(Command::Sessions));
    assert_eq!(parse_command("/sessions"), Some(Command::Sessions));
    assert_eq!(parse_command("／会话 "), Some(Command::Sessions));
    assert_eq!(parse_command("/进入 3"), Some(Command::Focus("3".into())));
    assert_eq!(
        parse_command("／进入3"),
        Some(Command::Focus("3".into())),
        "中文命令带数字可以不加空格"
    );
    assert_eq!(
        parse_command("/FOCUS 1a2b3c4d"),
        Some(Command::Focus("1a2b3c4d".into()))
    );
    assert_eq!(parse_command("/进入"), Some(Command::Focus(String::new())));
    assert_eq!(parse_command("/切换 2"), Some(Command::Switch("2".into())));
    assert_eq!(
        parse_command("/switch 2"),
        Some(Command::Switch("2".into()))
    );
    assert_eq!(
        parse_command("/swicth 2"),
        Some(Command::Switch("2".into()))
    );
    assert_eq!(
        parse_command("/新会话 CodexPlusPlus 修登录"),
        Some(Command::NewSession("CodexPlusPlus 修登录".into()))
    );
    assert_eq!(
        parse_command("/new Fix Login"),
        Some(Command::NewSession("Fix Login".into())),
        "参数保留大小写"
    );
    assert_eq!(parse_command("/退出"), Some(Command::Exit));
    assert_eq!(parse_command("/Exit"), Some(Command::Exit));
    for text in [
        "/会话 列表",
        "/会话列表",
        "/退出 了",
        "/newfoo",
        "/进入abc",
        "/exit now",
        "进入 1",
        "/sessions2",
    ] {
        assert_eq!(parse_command(text), None, "{text}");
    }
}

#[test]
fn session_lines_turn_reports_and_project_picking() {
    let thread = ThreadSummary {
        id: T1.into(),
        title: "重构登录".into(),
        cwd: "/work/CodexPlusPlus".into(),
        state: "运行中".into(),
        updated_at: 1000,
    };
    assert_eq!(
        session_line(1, &thread, 1000 + 180, false),
        "1. 重构登录 · CodexPlusPlus · 运行中 · 3 分钟前"
    );
    assert!(session_line(2, &thread, 1000, true).ends_with("（当前专注会话）"));

    let done = turn(
        "b",
        "completed",
        json!([
            { "type": "commandExecution", "command": ["cargo", "test"], "status": "completed" },
            { "type": "fileChange", "status": "completed", "changes": [{ "path": "/w/a.rs" }, { "path": "/w/b.rs" }] },
            { "type": "fileChange", "status": "completed", "changes": [{ "path": "/w/a.rs" }] },
            { "type": "fileChange", "status": "declined", "changes": [{ "path": "/w/c.rs" }] },
            { "type": "agentMessage", "phase": "commentary", "text": "先看看" },
            agent("改完了，测试都过了"),
            { "type": "agentMessage", "phase": "commentary", "text": "顺手记一下" }
        ]),
    );
    assert_eq!(
        turn_report(&done).unwrap(),
        "改完了，测试都过了\n\n（本轮执行了 1 条命令，改了 2 个文件）"
    );
    let failed = json!({ "turnId": "c", "status": "failed", "error": { "message": "上游 502" }, "items": [] });
    assert_eq!(turn_report(&failed).unwrap(), "（这一轮出错了：上游 502）");
    assert_eq!(
        turn_report(&turn("d", "interrupted", json!([agent("做到一半")]))).unwrap(),
        "做到一半\n\n（这一轮被停止了）"
    );
    assert_eq!(turn_report(&turn("e", "completed", json!([]))), None);

    let dir = tempfile::tempdir().unwrap();
    let threads = vec![ThreadSummary {
        cwd: "/work/CodexPlusPlus".into(),
        ..thread.clone()
    }];
    assert_eq!(
        pick_project(&threads, "codexplusplus 修一下登录页"),
        Some(("/work/CodexPlusPlus".into(), "修一下登录页".into()))
    );
    assert_eq!(
        pick_project(&threads, "修一下 CodexPlusPlus 登录页"),
        None,
        "第一个词对不上项目：整句都是任务"
    );
    assert_eq!(
        pick_project(&threads, "CodexPlusPlus"),
        Some(("/work/CodexPlusPlus".into(), String::new()))
    );
    let absolute = format!("{} 跑测试", dir.path().display());
    assert_eq!(
        pick_project(&[], &absolute),
        Some((dir.path().display().to_string(), "跑测试".into()))
    );
}

// ---------- 列表、进入、切换、退出 ----------

#[tokio::test]
async fn sessions_are_listed_with_numbers_that_expire() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    assert_eq!(say(&bridge, "me", "/进入 1").await, Inbound::Handled);
    assert!(
        fixture.last_text().contains("先发 /会话"),
        "还没列过就让先列"
    );

    for index in 0..12 {
        let id = format!("{index:08x}-0000-4000-8000-000000000000");
        fixture.sessions.add(
            &id,
            &format!("活 {index}"),
            "/work/proj",
            "空闲",
            view(
                &id,
                &format!("活 {index}"),
                "/work/proj",
                "idle",
                json!([]),
                json!([]),
            ),
        );
    }
    fixture.add_login_thread();
    fixture.sessions.lock().threads[0].state = "运行中".into();
    assert_eq!(say(&bridge, "me", "/会话").await, Inbound::Handled);
    let text = fixture.last_text();
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| line.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .collect();
    assert_eq!(lines.len(), 10, "最多 10 条：{text}");
    assert_eq!(lines[0], "1. 重构登录 · CodexPlusPlus · 运行中 · 3 分钟前");
    assert!(text.ends_with("回复 /进入 编号"), "{text}");
    assert!(fixture.jiajia.sent().is_empty(), "命令不发给加加");
    assert_eq!(
        fixture.bridge().state().session_lists["me"].threads[1].title,
        "活 11",
        "编号对应的列表落盘"
    );

    // 列表外的编号、过期的列表都给明确提示。
    say(&bridge, "me", "/进入 11").await;
    assert!(
        fixture
            .last_text()
            .contains("列表里没有第 11 个（共 10 个）")
    );
    bridge.inner().state.session_lists.get_mut("me").unwrap().at -= LIST_TTL_MS + 1;
    say(&bridge, "me", "/进入 1").await;
    assert!(
        fixture
            .last_text()
            .contains("会话列表已经过期了，重新发 /会话")
    );
    assert!(bridge.state().focus.is_empty());

    // 列出来之后会话被删了：进入时说清楚。
    say(&bridge, "me", "/会话").await;
    fixture.sessions.remove(T1);
    say(&bridge, "me", "/进入 1").await;
    assert!(fixture.last_text().contains("这个会话已经不在了"));
    assert!(bridge.state().focus.is_empty());
}

#[tokio::test]
async fn enter_switch_and_exit_move_messages_between_focus_and_the_old_mode() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    fixture.sessions.add(
        T2,
        "写文档",
        "/work/docs",
        "空闲",
        view(T2, "写文档", "/work/docs", "idle", json!([]), json!([])),
    );
    let bridge = fixture.bridge();

    // 会话 ID 前 8 位也能进入；附上它最近一条回复。
    assert_eq!(say(&bridge, "me", "/进入 11111111").await, Inbound::Handled);
    let text = fixture.last_text();
    assert!(
        text.starts_with("已进入专注模式\n当前专注会话：「重构登录」"),
        "{text}"
    );
    assert!(text.contains("上一条 Codex 回复：\n登录页改好了"), "{text}");
    let focus = fixture.bridge().state().focus["me"].clone();
    assert_eq!(
        (focus.thread_id.as_str(), focus.seen_turns.clone()),
        (T1, vec!["t-old".to_string()]),
        "专注状态落盘，进入前的轮次记为已看过"
    );

    // 专注中：消息直接发给会话，不给加加也不走直连；/reset 仍交给直连。
    assert_eq!(say(&bridge, "me", "再加个测试").await, Inbound::Handled);
    assert_eq!(
        fixture.sessions.sent(),
        [(T1.to_string(), "再加个测试".to_string(), 0)]
    );
    assert!(fixture.jiajia.sent().is_empty());
    assert_eq!(say(&bridge, "me", "/reset").await, Inbound::Direct);

    // 重启后还在专注。
    let restarted = fixture.bridge();
    assert_eq!(say(&restarted, "me", "接着来").await, Inbound::Handled);
    assert_eq!(fixture.sessions.sent().last().unwrap().0, T1);

    say(&restarted, "me", "/会话").await;
    assert!(
        fixture.last_text().contains("1. 写文档"),
        "新加的会话排最前"
    );
    assert!(
        fixture
            .last_text()
            .contains("「重构登录」 · CodexPlusPlus · 空闲 · 3 分钟前（当前专注会话）")
    );
    say(&restarted, "me", "/切换 1").await;
    assert!(
        fixture
            .last_text()
            .starts_with("已切换专注会话\n当前专注会话：「写文档」"),
        "{}",
        fixture.last_text()
    );
    say(&restarted, "me", "改一下 README").await;
    assert_eq!(
        fixture.sessions.sent().last().unwrap(),
        &(T2.to_string(), "改一下 README".to_string(), 0)
    );

    say(&restarted, "me", "/退出").await;
    assert_eq!(
        fixture.last_text(),
        "已退出专注会话「写文档」\n当前模式：加加"
    );
    assert!(restarted.state().focus.is_empty());
    assert_eq!(say(&restarted, "me", "现在给加加").await, Inbound::Handled);
    assert_eq!(fixture.jiajia.sent().len(), 1);
    say(&restarted, "me", "/exit").await;
    assert!(fixture.last_text().contains("当前专注会话：无"));

    // 原来是直连的：退出后回到直连。
    let direct = Fixture::new().await;
    direct.add_login_thread();
    let bridge = direct.bridge_with(Some("me"), PeerMode::Direct, false);
    say(&bridge, "me", "/focus 11111111").await;
    assert!(direct.last_text().contains("/退出 回到直连"));
    assert_eq!(say(&bridge, "me", "跑测试").await, Inbound::Handled);
    say(&bridge, "me", "/退出").await;
    assert_eq!(
        direct.last_text(),
        "已退出专注会话「重构登录」\n当前模式：直连"
    );
    assert_eq!(say(&bridge, "me", "跑测试").await, Inbound::Direct);
}

#[tokio::test]
async fn clearing_configured_work_dir_does_not_reuse_the_directory_from_startup() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    fixture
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

    say(&bridge, "me", "/new 首条任务").await;
    let state = fixture.sessions.lock();
    assert_eq!(state.created.len(), 1);
    assert!(state.created[0].0.is_empty());
    assert_eq!(state.created_projects, [None]);
}

#[tokio::test]
async fn new_session_picks_explicit_directory_without_assigning_a_project() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();

    say(&bridge, "me", "/新会话 codexplusplus 修一下登录页").await;
    let text = fixture.last_text();
    assert!(
        text.starts_with("已在 CodexPlusPlus 新开会话并发出任务。\n当前专注会话：「修一下登录页」"),
        "{text}"
    );
    let created = fixture.sessions.lock().created.clone();
    assert_eq!(created, [(cwd.clone(), "修一下登录页".to_string())]);
    let new_id = bridge.state().focus["me"].thread_id.clone();
    assert_eq!(
        fixture.sessions.sent(),
        [(new_id.clone(), "修一下登录页".to_string(), 0)]
    );
    assert_eq!(fixture.sessions.lock().created_projects, [None]);

    // 不写项目：不继承上一个会话的目录。
    say(&bridge, "me", "/new 再写个测试").await;
    assert_eq!(
        fixture.sessions.lock().created.last().unwrap(),
        &(
            fixture.dir.path().display().to_string(),
            "再写个测试".to_string()
        )
    );

    // 没用过项目：退回微信连接配置的工作目录。
    let fresh = Fixture::new().await;
    let bridge = fresh.bridge();
    say(&bridge, "me", "/新会话 随便干点啥").await;
    assert_eq!(
        fresh.sessions.lock().created,
        [(
            fresh.dir.path().display().to_string(),
            "随便干点啥".to_string()
        )]
    );
    assert!(fresh.last_text().contains("当前专注会话：「随便干点啥」"));
}

#[tokio::test]
async fn new_session_assigns_the_selected_native_project_even_without_a_configured_directory() {
    let fixture = Fixture::new().await;
    let cwd = fixture.dir.path().display().to_string();
    fixture.sessions.lock().projects.push(json!({
        "id": "project-id", "name": "Codex Test", "roots": [{"path": ""}, {"path": "  "}, {"path": cwd}],
    }));
    fixture
        .settings
        .set_defaults(crate::connect::SessionDefaults {
            model: String::new(),
            reasoning_effort: String::new(),
            project_id: "project-id".into(),
            work_dir: String::new(),
            sandbox: "read-only".into(),
            default_mode: "jiajia".into(),
            push_to_weixin: false,
        });
    let bridge = fixture.bridge();

    say(&bridge, "me", "/new").await;
    assert!(fixture.last_text().contains("加加"));
    say(&bridge, "me", "/new codex test").await;
    assert!(fixture.last_text().contains("在 Codex Test 新开空白会话"));
    assert!(fixture.sessions.sent().is_empty());
    say(&bridge, "me", "/new Codex Test 修登录").await;
    assert_eq!(
        fixture.sessions.sent(),
        [(
            bridge.state().focus["me"].thread_id.clone(),
            "修登录".into(),
            0
        )]
    );
    let state = fixture.sessions.lock();
    assert_eq!(state.created_projects, vec![Some("project-id".into()); 2]);
    assert!(state.created.iter().all(|(dir, _)| dir == &cwd));
}

#[tokio::test]
async fn new_session_keeps_project_assignment_when_all_roots_are_blank() {
    let fixture = Fixture::new().await;
    fixture.sessions.lock().projects.push(json!({
        "id": "rootless", "name": "Rootless", "roots": [{"path": ""}, {"path": "  "}],
    }));
    let bridge = fixture.bridge();

    assert_eq!(say(&bridge, "me", "/new Rootless").await, Inbound::Handled);
    assert!(fixture.last_text().contains("在 Rootless 新开空白会话"));
    let state = fixture.sessions.lock();
    assert_eq!(state.created_projects, [Some("rootless".into())]);
    assert!(state.created[0].0.is_empty());
    assert!(state.sent.is_empty());
}

#[tokio::test]
async fn bare_new_returns_to_configured_jiajia_and_preserves_settings() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    fixture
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
    let account = uuid::Uuid::new_v4().to_string();
    let bridge = fixture.bridge().with_model_defaults(&account, "", "");
    say(&bridge, "me", "/focus 11111111").await;

    let catalog = json!({"models":["gpt-6.3-astra"]});
    assert_eq!(say(&bridge, "me", "/effort high").await, Inbound::Handled);
    assert_eq!(
        fixture.sessions.lock().views[T1]["controls"]["effort"],
        "high"
    );
    let focus = bridge.focus_of("me").unwrap();
    bridge
        .change_model(Some(&focus), "model", "6.3astra，持续", &catalog)
        .await
        .unwrap();
    assert_eq!(
        fixture.sessions.lock().views[T1]["controls"]["effort"],
        "persistent"
    );
    say(&bridge, "me", "/退出").await;
    assert_eq!(say(&bridge, "me", "/推理强度 高").await, Inbound::Handled);
    assert_eq!(fixture.jiajia.lock().model_settings["effort"], "high");
    bridge
        .change_model(None, "model", "6.3astra，持续", &catalog)
        .await
        .unwrap();
    say(&bridge, "me", "/direct").await;
    assert_eq!(say(&bridge, "me", "／effort low").await, Inbound::Handled);
    assert!(fixture.last_text().contains("直连设置已更新"));
    say(&bridge, "me", "/focus 11111111").await;
    fixture.jiajia.set_unavailable(Some("远程控制没开"));
    assert_eq!(say(&bridge, "me", "/new").await, Inbound::Handled);
    assert!(fixture.last_text().contains("已保留当前会话"));
    assert_eq!(bridge.focus_of("me").unwrap().thread_id, T1);
    fixture.jiajia.set_unavailable(None);
    assert_eq!(say(&bridge, "me", "/new").await, Inbound::Handled);
    assert!(fixture.last_text().contains("新开加加会话"));
    assert!(bridge.focus_of("me").is_none());
    assert_eq!(fixture.jiajia.lock().chats, 1);
    assert_eq!(fixture.jiajia.lock().model_settings["effort"], "persistent");
    assert!(fixture.sessions.lock().created.is_empty());
    assert!(fixture.sessions.thread_view(T1).await.unwrap().is_some());
    assert!(fixture.sessions.sent().is_empty());
    assert!(fixture.jiajia.sent().is_empty());

    say(&bridge, "me", "这是一条新消息").await;
    assert_eq!(fixture.jiajia.sent()[0].0, "这是一条新消息");
    fixture
        .settings
        .set_defaults(crate::connect::SessionDefaults {
            model: String::new(),
            reasoning_effort: String::new(),
            project_id: String::new(),
            work_dir: String::new(),
            sandbox: "read-only".into(),
            default_mode: "direct".into(),
            push_to_weixin: false,
        });
    say(&bridge, "me", "/focus 11111111").await;
    assert_eq!(say(&bridge, "me", "/new").await, Inbound::NewDirect);
    assert!(
        fixture
            .last_text()
            .starts_with("当前模式：直连\n下一条消息将新开直连会话。")
    );
    assert!(bridge.focus_of("me").is_none());
    assert_eq!(say(&bridge, "me", "下一条消息").await, Inbound::Direct);
    assert_eq!(fixture.jiajia.lock().chats, 1);
}

#[tokio::test]
async fn help_is_handled_locally_and_lists_commands_available_to_the_sender() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "/进入 11111111").await;

    assert_eq!(say(&bridge, "me", " ／HELP ").await, Inbound::Handled);
    let help = fixture.last_text();
    for command in [
        "/help",
        "/status",
        "/direct",
        "/reset",
        "/reset-session",
        "/reset-attachments",
        "/jiajia",
        "/sessions",
        "/focus",
        "/switch",
        "/new",
        "/exit",
    ] {
        assert!(help.contains(command), "{command}: {help}");
    }
    assert_eq!(bridge.state().focus["me"].thread_id, T1);
    assert!(fixture.sessions.sent().is_empty());
    assert!(fixture.jiajia.sent().is_empty());

    assert_eq!(say(&bridge, "friend", "/帮助").await, Inbound::Handled);
    let help = fixture.last_text();
    assert!(help.contains("/reset"));
    assert!(!help.contains("/focus"));
    assert!(!help.contains("/jiajia"));
}

#[tokio::test]
async fn status_reports_the_current_focus() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "/状态").await;
    assert!(
        fixture.last_text().contains("\n当前专注会话：无\n"),
        "{}",
        fixture.last_text()
    );
    say(&bridge, "me", "/进入 11111111").await;
    say(&bridge, "me", "/状态").await;
    let text = fixture.last_text();
    assert!(
        text.contains("当前专注会话：「重构登录」\n会话状态：空闲"),
        "{text}"
    );
    assert!(text.contains("/会话"), "命令列表带上专注命令：{text}");
    say(&bridge, "friend", "/状态").await;
    assert!(!fixture.last_text().contains("专注"), "非本人不显示专注");
}

// ---------- 转发回复与审批 ----------

#[tokio::test]
async fn direct_settings_only_follow_the_same_owner_thread_into_focus() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let bridge = fixture.bridge();
    bridge.set_test_catalog(json!({"models": ["provider/sol", "provider/astra"]}));
    let dir = tempfile::tempdir().unwrap();
    let store = crate::connect::controls::SessionOptionsStore::test_store(
        dir.path().join("options.json"),
        "me",
    );
    store
        .save(crate::connect::controls::SessionOptions {
            model: "provider/astra".into(),
            reasoning_effort: "low".into(),
            ..Default::default()
        })
        .unwrap();
    let mut view = fixture.sessions.thread_view(T1).await.unwrap().unwrap();
    view["controls"] = json!({"model":"provider/sol","effort":"medium"});
    fixture.sessions.set_view(T1, view.clone());
    bridge.sync_direct_thread(&BTreeMap::from([("other".into(), T1.into())]));
    assert!(bridge.direct_options_for(T1).is_none());
    bridge.sync_direct_thread(&BTreeMap::from([("me".into(), T1.into())]));
    assert!(bridge.direct_options_for(T1).is_some());
    assert!(bridge.direct_options_for("different-thread").is_none());
    bridge.inner().direct_thread = Some((T1.into(), store.clone()));
    say(&bridge, "me", "/switch 11111111").await;
    assert_eq!(
        fixture.sessions.lock().views[T1]["controls"],
        json!({"model":"provider/astra","effort":"low"})
    );
    say(&bridge, "me", "/effort high").await;
    say(&bridge, "me", "/exit").await;
    let saved = store.load().unwrap();
    assert_eq!(saved.model, "provider/astra");
    assert_eq!(saved.reasoning_effort, "high");
    bridge.sync_direct_thread(&BTreeMap::new());
    assert!(bridge.direct_options_for(T1).is_none());
}

#[tokio::test]
async fn stale_direct_overrides_are_skipped_without_blocking_focus_or_forward_occupied() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let account = uuid::Uuid::new_v4().to_string();
    let bridge = fixture
        .bridge_with(Some("me"), PeerMode::Direct, false)
        .with_model_defaults(&account, "", "");
    bridge.set_test_catalog(json!({
        "models": ["provider/sol"],
        "modelMetadata": {
            "provider/sol": {"supportedReasoningEfforts": ["low", "medium"]}
        }
    }));
    let store = crate::connect::controls::SessionOptionsStore::for_peer(&account, "me");
    store
        .save(crate::connect::controls::SessionOptions {
            model: "removed/model".into(),
            reasoning_effort: "persistent".into(),
            ..Default::default()
        })
        .unwrap();
    let mut view = fixture.sessions.thread_view(T1).await.unwrap().unwrap();
    view["controls"] =
        json!({"model": "provider/sol", "effort": "medium", "sandbox": "workspace-write"});
    fixture.sessions.set_view(T1, view);
    bridge.sync_direct_thread(&BTreeMap::from([("me".into(), T1.into())]));

    // 进入专注不阻断，且失效的模型和档位均被跳过，不覆盖桌面 controls
    say(&bridge, "me", "/switch 11111111").await;
    assert!(
        fixture
            .last_text()
            .starts_with("已进入专注模式\n当前专注会话：「重构登录」"),
        "{}",
        fixture.last_text()
    );
    assert_eq!(
        fixture.sessions.lock().views[T1]["controls"],
        json!({"model": "provider/sol", "effort": "medium", "sandbox": "workspace-write"})
    );
    say(&bridge, "me", "/exit").await;

    // forward_occupied 同样跳过失效覆盖值并顺利发送
    let config = crate::connect::WeixinConnectConfig {
        sandbox: "workspace-write".into(),
        ..Default::default()
    };
    let msg = message("me", "继续", "ctx-me");
    assert!(
        bridge
            .forward_occupied(&msg, "继续", T1, &config)
            .await
            .unwrap()
    );
    assert_eq!(
        fixture.sessions.lock().views[T1]["controls"],
        json!({"model": "provider/sol", "effort": "medium", "sandbox": "workspace-write"})
    );
    assert_eq!(fixture.sessions.sent(), [(T1.into(), "继续".into(), 0)]);
}

#[tokio::test]
async fn offline_focus_view_preserves_model_for_status_and_effort_validation() {
    let fixture = Fixture::new().await;
    let cwd = fixture.dir.path().display().to_string();
    let offline = crate::remote_control::follower::build_offline_view(&json!({
        "id": T1, "name": "离线会话", "cwd": cwd, "model": "provider/sol", "turns": []
    }));
    fixture.sessions.add(T1, "离线会话", &cwd, "空闲", offline);
    let bridge = fixture.bridge();
    bridge.set_test_catalog(json!({
        "models": ["provider/sol"],
        "modelMetadata": {
            "provider/sol": {"supportedReasoningEfforts": ["low", "medium"]}
        }
    }));
    say(&bridge, "me", "/focus 11111111").await;
    say(&bridge, "me", "/status").await;
    let status = fixture.last_text();
    assert!(status.contains("模型：provider/sol"), "{status}");
    say(&bridge, "me", "/effort persistent").await;
    let err = fixture.last_text();
    assert!(
        err.contains("模型设置失败") && err.contains("low / medium"),
        "{err}"
    );
    say(&bridge, "me", "/effort low").await;
    assert!(fixture.last_text().contains("专注会话设置已更新"));
}

#[tokio::test]
async fn occupied_direct_thread_shares_new_turns_without_replay_or_fork() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let mut initial_view = fixture.sessions.thread_view(T1).await.unwrap().unwrap();
    initial_view["controls"] = json!({"sandbox": "workspace-write"});
    fixture.sessions.set_view(T1, initial_view);
    let config = crate::connect::WeixinConnectConfig {
        sandbox: "workspace-write".into(),
        ..Default::default()
    };
    let account = uuid::Uuid::new_v4().to_string();
    let bridge = fixture
        .bridge_with(Some("me"), PeerMode::Direct, true)
        .with_model_defaults(&account, "route/test", "low");
    say(&bridge, "me", "/status").await;
    assert!(
        fixture
            .last_text()
            .contains("模型：route/test\n推理强度：low")
    );
    let msg = message("me", "继续", "ctx-me");
    assert_eq!(bridge.handle_inbound(&msg, "继续").await, Inbound::Direct);
    let friend = message("friend", "继续", "ctx-other");
    assert!(
        bridge
            .forward_occupied(&friend, "继续", T1, &config)
            .await
            .is_err()
    );
    fixture.sessions.lock().off = true;
    assert!(
        bridge
            .forward_occupied(&msg, "继续", T1, &config)
            .await
            .is_err()
    );
    fixture.sessions.lock().off = false;
    fixture.sessions.lock().send_failed = true;
    assert!(
        !bridge
            .forward_occupied(&msg, "继续", T1, &config)
            .await
            .unwrap()
    );
    assert!(fixture.last_text().contains("桌面拒绝发送"));
    assert!(bridge.focus_of("me").is_none());
    assert!(
        !fixture
            .gateway
            .texts()
            .iter()
            .any(|text| text.contains("已同步原会话"))
    );
    fixture.sessions.lock().send_failed = false;
    assert!(fixture.sessions.sent().is_empty());

    // 发送期间：专注尚未暴露（重启实例也读不到）；且期间产生的完成轮次不会因基线过晚而被漏掉
    let bridge_path = fixture.path();
    let cwd_for_hook = cwd.clone();
    fixture.sessions.lock().on_send = Some(Box::new(move |views| {
        let persisted: BridgeState = std::fs::read(&bridge_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        assert!(persisted.focus.is_empty(), "发送成功前不应把专注写入状态");
        // 模拟发送期间迅速完成的一轮回复
        let turns = json!([
            turn("t-old", "completed", json!([agent("旧消息")])),
            turn(
                "during-send",
                "completed",
                json!([agent("发送期间就完成的回复")])
            )
        ]);
        views.insert(
            T1.into(),
            view(T1, "重构登录", &cwd_for_hook, "idle", turns, json!([])),
        );
    }));
    assert!(
        bridge
            .forward_occupied(&msg, "继续", T1, &config)
            .await
            .unwrap()
    );
    assert_eq!(fixture.sessions.sent(), [(T1.into(), "继续".into(), 0)]);
    assert!(fixture.sessions.lock().created.is_empty());
    assert_eq!(
        fixture.gateway.typing.lock().unwrap().last().copied(),
        Some(1),
        "转交成功后开启正在输入"
    );
    let before = fixture.gateway.texts().len();
    bridge.poll_focus(true).await;
    assert_eq!(
        &fixture.gateway.texts()[before..],
        ["发送期间就完成的回复"],
        "进度基线取发送前视图，不能漏掉发送期间产生的回复"
    );
    assert_eq!(
        fixture.gateway.typing.lock().unwrap().last().copied(),
        Some(2),
        "回复送达后再熄灭正在输入"
    );

    let before = fixture.gateway.texts().len();
    let turns = json!([
        turn("t-old", "completed", json!([agent("旧消息")])),
        turn(
            "during-send",
            "completed",
            json!([agent("发送期间就完成的回复")])
        ),
        turn("wx", "completed", json!([agent("微信任务已完成")])),
        turn("desktop", "completed", json!([agent("桌面任务已完成")]))
    ]);
    fixture
        .sessions
        .set_view(T1, view(T1, "重构登录", &cwd, "idle", turns, json!([])));
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    assert_eq!(
        &fixture.gateway.texts()[before..],
        ["微信任务已完成", "桌面任务已完成"]
    );
    assert_eq!(say(&bridge, "me", "再来一次").await, Inbound::Handled);
    assert_eq!(fixture.sessions.sent()[1].0, T1);
    say(&bridge, "me", "/jiajia").await;
    assert!(bridge.focus_of("me").is_none());
    say(&bridge, "me", "你好").await;
    assert_eq!(fixture.jiajia.sent()[0].0, "你好");
}

#[tokio::test]
async fn only_replies_that_finish_after_entering_are_forwarded_once() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    let running = json!([
        turn("t-old", "completed", json!([agent("登录页改好了")])),
        turn("t-run", "inProgress", json!([agent("正在改")]))
    ]);
    fixture
        .sessions
        .set_view(T1, view(T1, "重构登录", &cwd, "active", running, json!([])));
    say(&bridge, "me", "/进入 11111111").await;
    assert!(
        fixture
            .last_text()
            .contains("会话状态：运行中，可继续追加消息。"),
        "{}",
        fixture.last_text()
    );
    let before = fixture.gateway.texts().len();
    bridge.poll_focus(true).await;
    assert_eq!(
        fixture.gateway.texts().len(),
        before,
        "旧回复不重发，跑着的这一轮还没结束"
    );

    let finished = json!([
        turn("t-old", "completed", json!([agent("登录页改好了")])),
        turn(
            "t-run",
            "completed",
            json!([
                { "type": "commandExecution", "command": "cargo test", "status": "completed" },
                { "type": "fileChange", "status": "completed", "changes": [{ "path": "a.rs" }, { "path": "b.rs" }] },
                agent("改完了")
            ])
        )
    ]);
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "idle", finished.clone(), json!([])),
    );
    bridge.poll_focus(true).await;
    assert_eq!(
        fixture.last_text(),
        "改完了\n\n（本轮执行了 1 条命令，改了 2 个文件）"
    );
    assert_eq!(
        fixture.gateway.tokens.lock().unwrap().last().unwrap(),
        "ctx-me",
        "用本人最近的 token"
    );
    let count = fixture.gateway.texts().len();
    bridge.poll_focus(true).await;
    fixture.bridge().poll_focus(true).await;
    assert_eq!(
        fixture.gateway.texts().len(),
        count,
        "同一轮不重复转发，重启也不重发"
    );

    // 在桌面上开的新一轮（出错了）也转过来。
    let mut turns = finished.as_array().unwrap().clone();
    turns.push(json!({ "turnId": "t-3", "status": "failed", "error": { "message": "上游 502" }, "items": [] }));
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "idle", json!(turns), json!([])),
    );
    bridge.poll_focus(true).await;
    assert_eq!(
        fixture.last_text(),
        "会话「重构登录」\n（这一轮出错了：上游 502）"
    );

    // 退出后不再转。
    say(&bridge, "me", "/退出").await;
    turns.push(turn("t-4", "completed", json!([agent("又一条")])));
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "idle", json!(turns), json!([])),
    );
    bridge.poll_focus(true).await;
    assert!(!fixture.gateway.texts().iter().any(|text| text == "又一条"));
}

#[tokio::test]
async fn focus_suppresses_global_events_cards_and_backlog_without_replay_on_exit() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Jiajia, true);
    bridge.forward_once().await;
    say(&bridge, "me", "/进入 11111111").await;
    let before = fixture.gateway.texts().len();
    fixture
        .jiajia
        .push("event", "「上下文长度问题」出错了", None, None);
    fixture
        .jiajia
        .push("bot", "「上下文长度问题」这轮报了 503", None, None);
    fixture.jiajia.push("notice", "「部署」跑完了", None, None);
    let kept_card = fixture.jiajia.push_card(
        T2,
        "部署",
        command_request(json!(3), json!(["accept", "decline"])),
    );
    let resolved_card = fixture.jiajia.push_card(
        T2,
        "已处理任务",
        command_request(json!(4), json!(["accept", "decline"])),
    );
    // 当前专注会话自己的卡片只登记、不发，由 poll_focus 发；请求已不在时由它清理。
    fixture.jiajia.push_card(
        T1,
        "重构登录",
        command_request(json!(9), json!(["accept", "decline"])),
    );
    bridge.forward_once().await;
    assert_eq!(fixture.gateway.texts().len(), before, "专注期间不打扰");
    assert_eq!(bridge.state().cards.len(), 3);
    assert!(bridge.state().cards.iter().all(|card| card.unseen));
    bridge.poll_focus(true).await;
    assert_eq!(fixture.gateway.texts().len(), before);
    assert_eq!(
        bridge.state().cards.len(),
        2,
        "当前会话已经不在等的审批被清理，其他会话的留着"
    );
    assert!(bridge.state().cards.iter().all(|card| card.thread_id == T2));
    fixture.jiajia.resolve_elsewhere(resolved_card);
    bridge.forward_once().await;
    assert_eq!(
        bridge.state().cards.len(),
        1,
        "专注期间在别处处理掉的卡片照常清理"
    );
    assert_eq!(bridge.state().cards[0].message_id, kept_card);
    fixture.jiajia.lock().focus_request = Some(crate::remote_control::jiajia::FocusRequest {
        thread_id: T2.into(),
        title: "部署".into(),
        at: now_ms(),
    });
    bridge.take_focus_request().await;
    assert_eq!(bridge.state().focus["me"].thread_id, T1);
    assert_eq!(fixture.gateway.texts().len(), before);
    bridge.enqueue("旧的全局提醒", None, None);
    bridge.enqueue("其他会话", None, Some(T2));
    bridge.enqueue("本会话", None, Some(T1));
    say(&bridge, "me", "/状态").await;
    let texts = fixture.gateway.texts();
    assert_eq!(texts[before], "你不在时：\n\n本会话");
    let status = fixture.last_text();
    assert!(status.contains("加加主动推送到微信：专注期间暂停"));
    assert!(
        !status.contains("部署"),
        "专注期间 /状态 隐藏其他会话审批：{status}"
    );
    assert!(
        !status.contains("没送达"),
        "本会话已补发完，不把其他会话算进可补发数：{status}"
    );
    assert_eq!(
        bridge.state().pending.len(),
        2,
        "队列里全局和其他会话条目不丢"
    );
    say(&bridge, "me", "/退出").await;
    let exit_reply = fixture.last_text();
    assert!(
        exit_reply.contains("#1") && exit_reply.contains("部署") && exit_reply.contains("1 #1"),
        "退出时列出仍在等待的审批：{exit_reply}"
    );
    assert!(
        !exit_reply.contains("已处理任务"),
        "已处理的审批不列出：{exit_reply}"
    );
    let before = fixture.gateway.texts().len();
    bridge.forward_once().await;
    assert_eq!(
        fixture.gateway.texts().len(),
        before,
        "普通事件和提醒不重放"
    );
    // 没见过的审批不能用光秃秃的数字批准，必须带编号。
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert!(
        fixture.jiajia.lock().responded.is_empty(),
        "光秃秃的 1 不批准没见过的卡片"
    );
    assert_eq!(fixture.jiajia.sent().last().unwrap().0, "1");
    // 退出后发消息，之前队列里保留的全局和其他会话条目一起补发，且其他会话带会话标识。
    let backfill = fixture.gateway.texts().last().cloned().unwrap_or_default();
    assert!(
        backfill.contains("旧的全局提醒") && backfill.contains("会话「部署」\n其他会话"),
        "{backfill}"
    );
    assert!(bridge.state().pending.is_empty());
    // 用带编号的回复可以正常批准。
    assert_eq!(say(&bridge, "me", "1 #1").await, Inbound::Handled);
    assert_eq!(
        fixture.jiajia.lock().responded,
        [(T2.to_string(), json!(3), json!({ "decision": "accept" }))]
    );
    assert!(bridge.state().cards.is_empty());
    fixture
        .jiajia
        .push("event", "「上下文长度问题」出错了", None, None);
    fixture
        .jiajia
        .push("bot", "「上下文长度问题」这轮报了 503", None, None);
    bridge.forward_once().await;
    assert_eq!(fixture.last_text(), "会话「上下文长度问题」这轮报了 503");
}

#[tokio::test]
async fn numbered_focus_cards_still_use_the_session_approval_channel() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "/进入 11111111").await;
    let requests = [1, 2].map(|id| command_request(json!(id), json!(["accept", "decline"])));
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "active", json!([]), json!(requests)),
    );
    bridge.poll_focus(true).await;
    assert!(fixture.last_text().contains("#2"));
    say(&bridge, "me", "1 #2").await;
    assert_eq!(
        fixture.sessions.lock().responded,
        [(T1.to_string(), json!(2), json!({"decision":"accept"}))]
    );
    assert!(fixture.jiajia.lock().responded.is_empty());
}

#[tokio::test]
async fn focus_cards_have_no_number_and_bare_digits_approve_them() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Jiajia, true);
    bridge.forward_once().await;
    say(&bridge, "me", "/状态").await;

    // 别的会话的卡片照常（推送开着）：带编号 #1。
    fixture.jiajia.push_card(
        T2,
        "部署",
        command_request(json!(3), json!(["accept", "decline"])),
    );
    bridge.forward_once().await;
    assert!(fixture.last_text().starts_with("⚠️ #1 会话「部署」"));

    // 专注的会话等审批：专注这边发卡片，不带编号；加加那边贴的同一张不重复发。
    let request = command_request(json!(7), json!(["accept", "decline"]));
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "active",
            json!([]),
            json!([request.clone()]),
        ),
    );
    say(&bridge, "me", "/进入 11111111").await;
    assert!(fixture.last_text().contains("会话状态：等待你处理审批。"));
    say(&bridge, "me", "/状态").await;
    assert!(!fixture.last_text().contains("部署"));
    fixture.jiajia.push_card(T1, "重构登录", request.clone());
    let before = fixture.gateway.texts().len();
    bridge.forward_once().await;
    assert_eq!(
        fixture.gateway.texts().len(),
        before,
        "加加贴的专注会话卡片不发"
    );
    bridge.poll_focus(true).await;
    let card = fixture.last_text();
    assert!(
        card.starts_with("⚠️ 会话「重构登录」等你审批：要运行命令 `cargo test`"),
        "{card}"
    );
    assert!(!card.contains('#'), "专注会话的卡片不带编号：{card}");
    bridge.poll_focus(true).await;
    assert_eq!(
        fixture.gateway.texts().len(),
        before + 1,
        "同一个请求只发一次"
    );

    // 还有别的卡片，光秃秃的数字也是答专注会话的。
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert_eq!(
        fixture.sessions.lock().responded,
        [(T1.to_string(), json!(7), json!({ "decision": "accept" }))]
    );
    assert!(fixture.jiajia.lock().responded.is_empty());
    assert_eq!(fixture.last_text(), "已回复「同意」：会话「重构登录」。");
    let cards = bridge.state().cards;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].thread_id, T2, "别的会话的卡片还在");
    assert!(fixture.sessions.sent().is_empty(), "审批不当消息发给会话");

    // 在桌面上处理掉的请求：微信里的卡片跟着拿掉。
    let request = command_request(json!(8), json!(["accept", "decline"]));
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "active", json!([]), json!([request])),
    );
    bridge.poll_focus(true).await;
    assert_eq!(bridge.state().cards.len(), 2);
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "active", json!([]), json!([])),
    );
    bridge.poll_focus(true).await;
    assert_eq!(bridge.state().cards.len(), 1);
}

// ---------- 权限、远程控制没开、会话没了 ----------

#[tokio::test]
async fn non_owners_and_remote_control_off_get_an_explanation() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    for command in ["/会话", "/进入 1", "/新会话 修 bug", "/退出"] {
        assert_eq!(say(&bridge, "friend", command).await, Inbound::Handled);
        assert!(
            fixture
                .last_text()
                .contains("专注模式只对扫码绑定的本人开放"),
            "{command}"
        );
    }
    assert!(bridge.state().session_lists.is_empty());
    let unknown = fixture.bridge_with(None, PeerMode::Jiajia, false);
    say(&unknown, "me", "/会话").await;
    assert!(fixture.last_text().contains("重新扫码"));

    say(&bridge, "me", "/进入 11111111").await;
    let request = command_request(json!(7), json!(["accept", "decline"]));
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "active", json!([]), json!([request])),
    );
    bridge.poll_focus(true).await;
    assert_eq!(bridge.state().cards.len(), 1);
    let approval = format!("1 #{}", bridge.state().cards[0].no);
    fixture.sessions.lock().off = true;
    for command in ["/会话", "/进入 11111111", "/切换 1", "/新会话 修 bug"] {
        say(&bridge, "me", command).await;
        assert!(
            fixture.last_text().contains("请先在 Codex++ 打开远程控制"),
            "{command}"
        );
    }
    // 专注中远程控制关了：说明没发出去，不悄悄交给别人。
    assert_eq!(say(&bridge, "me", "继续").await, Inbound::Handled);
    assert!(
        fixture.last_text().contains("这条没发给「重构登录」")
            && fixture.last_text().contains("请先在 Codex++ 打开远程控制")
    );
    assert!(fixture.sessions.sent().is_empty() && fixture.jiajia.sent().is_empty());
    assert_eq!(say(&bridge, "me", &approval).await, Inbound::Handled);
    assert_eq!(fixture.last_text(), WEIXIN_FOCUS_DISABLED);
    assert!(
        fixture.sessions.lock().responded.is_empty() && fixture.jiajia.lock().responded.is_empty()
    );
    assert_eq!(bridge.state().cards.len(), 1, "权限关闭不删除待处理卡片");
    say(&bridge, "me", "/状态").await;
    assert!(fixture.last_text().contains(&format!(
        "当前专注会话：「重构登录」\n会话状态：{WEIXIN_FOCUS_DISABLED}"
    )));
    bridge.poll_focus(true).await;
    assert!(
        bridge.state().focus.contains_key("me"),
        "远程控制没开不算会话没了"
    );
    fixture.sessions.lock().off = false;
    assert_eq!(say(&bridge, "me", &approval).await, Inbound::Handled);
    assert_eq!(fixture.sessions.lock().responded.len(), 1);
    assert_eq!(say(&bridge, "me", "继续").await, Inbound::Handled);
    assert_eq!(fixture.sessions.sent(), [(T1.into(), "继续".into(), 0)]);
    fixture.sessions.lock().off = true;
    say(&bridge, "me", "/退出").await;
    assert!(
        fixture
            .last_text()
            .starts_with("已退出专注会话「重构登录」"),
        "退出不需要远程控制"
    );
}

#[tokio::test]
async fn focus_busy_asks_to_retry_without_rerouting_or_discarding_the_card() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "/进入 11111111").await;
    let request = command_request(json!(7), json!(["accept", "decline"]));
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "active", json!([]), json!([request])),
    );
    bridge.poll_focus(true).await;
    let approval = format!("1 #{}", bridge.state().cards[0].no);

    fixture.sessions.lock().busy = true;
    assert_eq!(say(&bridge, "me", "继续").await, Inbound::Handled);
    let reply = fixture.last_text();
    assert!(
        reply.contains(WEIXIN_FOCUS_BUSY) && !reply.contains(WEIXIN_FOCUS_DISABLED),
        "{reply}"
    );
    assert_eq!(say(&bridge, "me", &approval).await, Inbound::Handled);
    assert_eq!(fixture.last_text(), WEIXIN_FOCUS_BUSY);
    assert!(fixture.sessions.sent().is_empty() && fixture.jiajia.sent().is_empty());
    assert!(
        fixture.sessions.lock().responded.is_empty() && fixture.jiajia.lock().responded.is_empty()
    );
    assert_eq!(bridge.state().cards.len(), 1);
    assert_eq!(bridge.state().focus["me"].thread_id, T1);

    fixture.sessions.lock().busy = false;
    assert_eq!(say(&bridge, "me", &approval).await, Inbound::Handled);
    assert_eq!(fixture.sessions.lock().responded.len(), 1);
    assert_eq!(say(&bridge, "me", "继续").await, Inbound::Handled);
    assert_eq!(fixture.sessions.sent(), [(T1.into(), "继续".into(), 0)]);
}

// ---------- 附件回传 ----------

const NO_REGISTRATION: &str = "（附件回传失败：这一轮没有可用的回传登记（不是从微信发起的，或中途重启、退出、切换过会话），附件没有发送）";

/// 开了附件回传（回传目录就是会话目录）、本人已进入「重构登录」；网关正好接 `uploads` 次上传（多了少了都在收尾时报错）。
async fn export_setup(uploads: u64) -> (Fixture, JiajiaBridge, String) {
    let mut fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    fixture.outbound = crate::connect::outbound::OutboundPolicy::new(true, "me", &cwd);
    image::RgbImage::new(2, 2)
        .save(Path::new(&cwd).join("apple.png"))
        .unwrap();
    std::fs::write(Path::new(&cwd).join("result.txt"), b"completed").unwrap();
    let gateway = &fixture.gateway.server;
    Mock::given(method("POST"))
        .and(path("/ilink/bot/getuploadurl"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"upload_full_url": format!("{}/cdn/upload", gateway.uri())})),
        )
        .expect(uploads)
        .mount(gateway)
        .await;
    Mock::given(method("POST"))
        .and(path("/cdn/upload"))
        .respond_with(ResponseTemplate::new(200).insert_header("x-encrypted-param", "fixture"))
        .expect(uploads)
        .mount(gateway)
        .await;
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Direct, false);
    say(&bridge, "me", "/进入 11111111").await;
    (fixture, bridge, cwd)
}

/// 本人在微信发一句（带自己的 context_token），返回发给会话的完整提示和里面的回传标记。
async fn ask(
    fixture: &Fixture,
    bridge: &JiajiaBridge,
    text: &str,
    token: &str,
) -> (String, String) {
    bridge
        .handle_inbound(&message("me", text, token), text)
        .await;
    let prompt = fixture.sessions.sent().last().unwrap().1.clone();
    let marker = prompt
        .lines()
        .find_map(|line| {
            line.strip_prefix("[微信专注回传 ")
                .and_then(|rest| rest.strip_suffix(']'))
        })
        .unwrap()
        .to_string();
    (prompt, marker)
}

fn commentary(text: &str) -> Value {
    json!({ "type": "agentMessage", "phase": "commentary", "text": text })
}

/// 发到微信的附件消息（2 图片，4 文件）。
async fn attachments_sent(fixture: &Fixture) -> Vec<Value> {
    fixture
        .gateway
        .server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/ilink/bot/sendmessage")
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .filter(|message: &Value| {
            matches!(message["msg"]["item_list"][0]["type"].as_i64(), Some(2 | 4))
        })
        .collect()
}

/// 发到微信的文字（附件消息不算）。
fn texts_sent(fixture: &Fixture) -> Vec<String> {
    fixture
        .gateway
        .texts()
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect()
}

#[tokio::test]
async fn direct_interleaving_preserves_unpolled_desktop_inputs_and_does_not_retry_a_send() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Direct, false);
    let config = crate::connect::WeixinConnectConfig::default();
    let store = crate::connect::controls::SessionOptionsStore::test_store(
        fixture.dir.path().join("options.json"),
        "me",
    );
    bridge.watch_direct("me", T1).await;
    bridge
        .inner()
        .state
        .direct_watch
        .get_mut("me")
        .unwrap()
        .since -= CONVERSATION_WINDOW_MS + 1;
    let mut running = view(
        T1,
        "重构登录",
        &cwd,
        "active",
        json!([turn(
            "mixed",
            "inProgress",
            json!([{"type":"userMessage","text":"电脑先发"}])
        )]),
        json!([]),
    );
    running["desktopManaged"] = json!(true);
    // 直连建的会话：只读沙箱 + 从不询问，权限预设名是 custom，也要能走桌面通道。
    running["controls"] =
        crate::remote_control::follower::current_controls(&json!({ "latestThreadSettings": {
        "sandboxPolicy": { "type": "readOnly" }, "approvalPolicy": "never",
    } }));
    assert_eq!(running["controls"]["permissionMode"], "custom");
    fixture.sessions.set_view(T1, running.clone());
    let incoming = message("me", "微信中途补充", "context");
    assert_eq!(say(&bridge, "me", "微信中途补充").await, Inbound::Direct);
    assert!(
        bridge
            .continue_direct(&incoming, "微信中途补充", &config, store.clone())
            .await
    );
    assert_eq!(
        fixture.sessions.sent(),
        [(T1.into(), "微信中途补充".into(), 0)]
    );
    assert!(bridge.focus_of("me").is_none());
    running["turns"][0]["items"]
        .as_array_mut()
        .unwrap()
        .extend([
            json!({"type":"steeringUserMessage","text":"微信中途补充"}),
            json!({"type":"steeringUserMessage","text":"电脑再发"}),
        ]);
    fixture.sessions.set_view(T1, running.clone());
    bridge.poll_focus(true).await;
    running["turns"][0]["status"] = json!("completed");
    running["runtime"] = json!("idle");
    running["turns"][0]["items"]
        .as_array_mut()
        .unwrap()
        .push(agent("两端都收到了"));
    fixture.sessions.set_view(T1, running);
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    assert_eq!(
        texts_sent(&fixture),
        ["电脑端：电脑先发", "电脑端：电脑再发", "两端都收到了"]
    );
    fixture.sessions.lock().send_failed = true;
    assert!(
        bridge
            .continue_direct(&incoming, "发送失败", &config, store.clone())
            .await
    );
    assert!(fixture.last_text().contains("桌面拒绝发送"));
    assert_eq!(fixture.sessions.sent().len(), 1);
    assert!(bridge.inner().focus_sent_inputs.is_empty());
    store.request_reset().unwrap();
    assert!(
        !bridge
            .continue_direct(&incoming, "重置后新消息", &config, store)
            .await
    );
    bridge.sync_direct_thread(&BTreeMap::from([("me".into(), T2.into())]));
    assert!(bridge.state().direct_watch.is_empty());
    assert_eq!(say(&bridge, "me", "新会话").await, Inbound::Direct);
}

#[tokio::test]
async fn direct_watch_receives_attachments_in_the_relocated_thread_directory() {
    let fixture = Fixture::new().await;
    let original = fixture.add_login_thread();
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Direct, false);
    bridge.watch_direct("me", T1).await;
    let destination = fixture.dir.path().join("moved");
    std::fs::create_dir(&destination).unwrap();
    let mut desktop = view(
        T1,
        "重构登录",
        destination.to_str().unwrap(),
        "idle",
        json!([]),
        json!([]),
    );
    desktop["desktopManaged"] = json!(true);
    desktop["controls"] = json!({"sandbox":"read-only"});
    fixture.sessions.set_view(T1, desktop);
    Mock::given(method("GET"))
        .and(path("/image"))
        .respond_with(
            ResponseTemplate::new(200).set_body_bytes(b"\x89PNG\r\n\x1a\nfixture".to_vec()),
        )
        .mount(&fixture.gateway.server)
        .await;
    let image = serde_json::from_value(json!({
        "from_user_id":"me", "context_token":"ctx-me",
        "item_list":[{"type":2,"image_item":{"url":format!("{}/image", fixture.gateway.server.uri())}}],
    })).unwrap();
    let store = crate::connect::controls::SessionOptionsStore::test_store(
        fixture.dir.path().join("options.json"),
        "me",
    );
    assert!(
        bridge
            .continue_direct(&image, "看看图片", &Default::default(), store)
            .await
    );
    let sent = &fixture.sessions.lock().sent;
    assert!(
        sent[0].2[0]
            .path
            .starts_with(destination.canonicalize().unwrap())
    );
    assert!(
        !Path::new(&original)
            .join(".codex-plus/weixin/inbox")
            .exists()
    );
}

#[tokio::test]
async fn continue_direct_enforces_config_model_effort_and_sandbox_boundaries() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Direct, false);
    let store = crate::connect::controls::SessionOptionsStore::test_store(
        fixture.dir.path().join("options.json"),
        "me",
    );
    bridge.watch_direct("me", T1).await;
    let incoming = message("me", "继续", "context");

    let set_controls = |controls: Value| {
        let mut desktop = view(T1, "重构登录", &cwd, "idle", json!([]), json!([]));
        desktop["desktopManaged"] = json!(true);
        desktop["controls"] = controls;
        fixture.sessions.set_view(T1, desktop);
    };

    // 1. 沙箱无法确认或更宽时，一律退回原直连路径（不走桌面通道）。
    for (sandbox, controls) in [
        ("read-only", json!({})),
        ("read-only", json!({"permissionMode": "read-only"})),
        ("read-only", json!({"sandbox": "workspace-write"})),
        ("read-only", json!({"sandbox": "danger-full-access"})),
        ("workspace-write", json!({"sandbox": null})),
        ("workspace-write", json!({"sandbox": "danger-full-access"})),
        ("danger-full-access", json!({"sandbox": "unknown"})),
    ] {
        set_controls(controls.clone());
        let config = crate::connect::WeixinConnectConfig {
            sandbox: sandbox.into(),
            ..Default::default()
        };
        assert!(
            !bridge
                .continue_direct(&incoming, "继续", &config, store.clone())
                .await,
            "sandbox={sandbox} controls={controls} 应退回原直连"
        );
    }

    // 2. 微信连接设置了 model 或 reasoning_effort 时，桌面不一致必须退回原直连路径。
    let strict_config = crate::connect::WeixinConnectConfig {
        model: "gpt-5.4".into(),
        reasoning_effort: "high".into(),
        sandbox: "workspace-write".into(),
        ..Default::default()
    };
    for controls in [
        json!({"model": "gpt-5.3", "effort": "high", "sandbox": "workspace-write"}),
        json!({"model": "gpt-5.4", "effort": "low", "sandbox": "workspace-write"}),
        json!({"sandbox": "workspace-write"}),
    ] {
        set_controls(controls.clone());
        assert!(
            !bridge
                .continue_direct(&incoming, "继续", &strict_config, store.clone())
                .await,
            "controls={controls} 模型或推理强度不符应退回"
        );
    }
    assert!(fixture.sessions.sent().is_empty());

    // 3. 沙箱一致或更严，且 model / reasoning_effort 一致时放行。
    for (sandbox, mode) in [
        ("read-only", "read-only"),
        ("workspace-write", "read-only"),
        ("workspace-write", "workspace-write"),
        ("danger-full-access", "workspace-write"),
        ("danger-full-access", "danger-full-access"),
    ] {
        set_controls(json!({"model": "gpt-5.4", "effort": "high", "sandbox": mode}));
        let config = crate::connect::WeixinConnectConfig {
            model: "gpt-5.4".into(),
            reasoning_effort: "high".into(),
            sandbox: sandbox.into(),
            ..Default::default()
        };
        assert!(
            bridge
                .continue_direct(&incoming, "继续", &config, store.clone())
                .await,
            "sandbox={sandbox} mode={mode} 应允许走桌面通道"
        );
    }

    // 4. 联系人覆盖优先于连接默认：覆盖为 gpt-5.4-mini 时，桌面为连接默认 gpt-5.4 也必须退回。
    store
        .save(crate::connect::controls::SessionOptions {
            model: "gpt-5.4-mini".into(),
            reasoning_effort: "low".into(),
            reset_request: None,
        })
        .unwrap();
    set_controls(json!({"model": "gpt-5.4", "effort": "high", "sandbox": "workspace-write"}));
    assert!(
        !bridge
            .continue_direct(&incoming, "继续", &strict_config, store.clone())
            .await
    );
    set_controls(json!({"model": "gpt-5.4-mini", "effort": "low", "sandbox": "workspace-write"}));
    assert!(
        bridge
            .continue_direct(&incoming, "继续", &strict_config, store)
            .await
    );
}

#[tokio::test]
async fn transient_missing_turn_preserves_seen_inputs_without_dropping_or_duplicating() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();

    // 进入前已在运行的轮次（startedAtMs 早于 since）+ 进入后新开始的轮次都必须经得起单次快照消失。
    let mut pre_focus = turn(
        "t-pre",
        "inProgress",
        json!([{"type": "userMessage", "text": "进入前先发"}]),
    );
    pre_focus["startedAtMs"] = json!(now_ms() - 60_000);
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "active",
            json!([pre_focus.clone()]),
            json!([]),
        ),
    );
    say(&bridge, "me", "/进入 11111111").await;
    let before = texts_sent(&fixture).len();

    // 第一次轮询：进入前那条已记过，电脑追加一条新输入，转发一次。
    pre_focus["items"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "steeringUserMessage", "text": "电脑第一条"}));
    let mut post_focus = turn(
        "t-post",
        "inProgress",
        json!([{"type": "userMessage", "text": "进入后第一条"}]),
    );
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "active",
            json!([pre_focus.clone(), post_focus.clone()]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    assert_eq!(
        &texts_sent(&fixture)[before..],
        ["电脑端：电脑第一条", "电脑端：进入后第一条"]
    );

    // 第二次轮询：快照临时丢失这两个轮次（空列表），seen_inputs 不能立刻删除。
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "active", json!([]), json!([])),
    );
    bridge.poll_focus(true).await;
    assert_eq!(
        bridge.state().focus["me"].seen_inputs.get("t-pre"),
        Some(&2)
    );
    assert_eq!(
        bridge.state().focus["me"].seen_inputs.get("t-post"),
        Some(&1)
    );

    // 第三次轮询：两个轮次再次出现，带追加输入并完成；既不重发之前的输入，也不漏发新输入与回复。
    pre_focus["items"].as_array_mut().unwrap().extend([
        json!({"type": "steeringUserMessage", "text": "电脑第二条"}),
        agent("进入前那轮完成"),
    ]);
    pre_focus["status"] = json!("completed");
    post_focus["items"].as_array_mut().unwrap().extend([
        json!({"type": "steeringUserMessage", "text": "进入后第二条"}),
        agent("进入后那轮完成"),
    ]);
    post_focus["status"] = json!("completed");
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "idle",
            json!([pre_focus, post_focus]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    assert_eq!(
        &texts_sent(&fixture)[before..],
        [
            "电脑端：电脑第一条",
            "电脑端：进入后第一条",
            "电脑端：电脑第二条",
            "进入前那轮完成",
            "电脑端：进入后第二条",
            "进入后那轮完成",
        ]
    );
    // 轮次结束后 seen_inputs 正常移除，进入 seen_turns。
    let focus = &bridge.state().focus["me"];
    assert!(!focus.seen_inputs.contains_key("t-pre"));
    assert!(!focus.seen_inputs.contains_key("t-post"));
    assert!(focus.seen_turns.contains(&"t-pre".to_string()));
    assert!(focus.seen_turns.contains(&"t-post".to_string()));

    // 失踪条目超过容量上限时按 SEEN_LIMIT 淘汰，且不影响当前可见轮次。
    {
        let mut inner = bridge.inner();
        let focus = inner.state.focus.get_mut("me").unwrap();
        for index in 0..70 {
            focus.seen_inputs.insert(format!("ghost-{index:03}"), 1);
        }
        focus.seen_inputs.insert("visible-active".into(), 1);
    }
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "active",
            json!([turn(
                "visible-active",
                "inProgress",
                json!([{"type": "userMessage", "text": "已看过"}])
            )]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    let seen_inputs = &bridge.state().focus["me"].seen_inputs;
    assert_eq!(seen_inputs.get("visible-active"), Some(&1));
    assert_eq!(
        seen_inputs.len(),
        65,
        "可见轮次 1 个 + 不可见轮次上限 64 个"
    );
}

#[tokio::test]
async fn direct_watch_follows_only_the_owners_new_desktop_turn_until_mode_change() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "/直连").await;
    bridge.watch_direct("friend", T1).await;
    assert!(bridge.state().direct_watch.is_empty());
    bridge.watch_direct("me", T1).await;
    assert!(bridge.state().focus.is_empty());
    assert_eq!(bridge.focused_thread(&bridge.inner()).as_deref(), Some(T1));
    let before = texts_sent(&fixture).len();
    bridge.poll_focus(true).await;
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "idle",
            json!([turn(
                "desktop",
                "completed",
                json!([{"type":"userMessage","text":"继续"},agent("完成")])
            )]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    assert_eq!(&texts_sent(&fixture)[before..], ["电脑端：继续", "完成"]);
    say(&bridge, "me", "/加加").await;
    assert!(fixture.bridge().state().direct_watch.is_empty());
    assert!(bridge.focused_thread(&bridge.inner()).is_none());
    let before = texts_sent(&fixture).len();
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "idle",
            json!([turn("other", "completed", json!([agent("不应转发")]))]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    assert_eq!(texts_sent(&fixture).len(), before);
}

#[tokio::test]
async fn direct_restart_resumes_mid_turn_without_inbound_or_replaying_desktop_attachments() {
    let (fixture, bridge, cwd) = export_setup(2).await;
    say(&bridge, "me", "/直连").await;
    bridge.watch_direct("me", T1).await;
    let before = texts_sent(&fixture).len();
    let mut running = view(
        T1,
        "重构登录",
        &cwd,
        "active",
        json!([turn(
            "mixed",
            "inProgress",
            json!([{"type":"userMessage","text":"电脑先发"}])
        )]),
        json!([]),
    );
    fixture.sessions.set_view(T1, running.clone());
    bridge.poll_focus(true).await;
    assert_eq!(&texts_sent(&fixture)[before..], ["电脑端：电脑先发"]);
    drop(bridge);

    let tokens = BTreeMap::from([("me".into(), "saved".into())]);
    let threads = BTreeMap::from([("me".into(), T1.into())]);
    let restarted = fixture.bridge();
    restarted.seed_tokens(&tokens);
    restarted.sync_direct_thread(&threads);
    running["turns"][0]["items"]
        .as_array_mut()
        .unwrap()
        .extend([
            json!({"type":"steeringUserMessage","text":"电脑追加","attachments":[
                {"kind":"image","fsPath":Path::new(&cwd).join("apple.png")},
                {"kind":"file","fsPath":Path::new(&cwd).join("result.txt")}
            ]}),
            agent("完成"),
        ]);
    running["turns"][0]["status"] = json!("completed");
    running["runtime"] = json!("idle");
    fixture.sessions.set_view(T1, running);
    restarted.poll_focus(true).await;
    restarted.poll_focus(true).await;
    drop(restarted);
    let again = fixture.bridge();
    again.seed_tokens(&tokens);
    again.sync_direct_thread(&threads);
    again.poll_focus(true).await;
    assert_eq!(
        &texts_sent(&fixture)[before..],
        ["电脑端：电脑先发", "电脑端：电脑追加", "完成"]
    );
    let media = attachments_sent(&fixture).await;
    assert_eq!(media.len(), 2);
    assert_eq!(media[0]["msg"]["item_list"][0]["type"], 2);
    assert_eq!(media[1]["msg"]["item_list"][0]["type"], 4);
    assert!(again.focus_of("me").is_none());
    say(&again, "me", "/状态").await;
    let status = fixture.last_text();
    assert!(
        status.starts_with("当前模式：直连（手动选择）\n正在同步的直连会话：「重构登录」"),
        "{status}"
    );
    assert!(status.contains("\n当前专注会话：无\n"), "{status}");
    say(&again, "me", "/退出").await;
    assert_eq!(
        fixture.last_text(),
        "已停止同步「重构登录」。\n当前模式：直连"
    );
    assert!(fixture.bridge().state().direct_watch.is_empty());
}

#[tokio::test]
async fn direct_restart_discards_old_binding_when_owner_or_thread_changes() {
    for (peer, id) in [("friend", T1), ("me", T2)] {
        let fixture = Fixture::new().await;
        fixture.add_login_thread();
        let bridge = fixture.bridge_with(Some("me"), PeerMode::Direct, false);
        bridge.watch_direct("me", T1).await;
        let restarted = fixture.bridge_with(Some(peer), PeerMode::Direct, false);
        assert!(restarted.state().direct_watch.contains_key("me"));
        restarted.sync_direct_thread(&BTreeMap::from([("me".into(), id.into())]));
        assert!(fixture.bridge().state().direct_watch.is_empty());
    }
}

#[tokio::test]
async fn reselecting_same_thread_preserves_unpolled_turn_and_avoids_replaying_preview() {
    for direct in [false, true] {
        let (fixture, bridge, cwd) = export_setup(1).await;
        if direct {
            say(&bridge, "me", "/直连").await;
            bridge.watch_direct("me", T1).await;
        }
        let items = json!([{"type":"userMessage","text":"同步进度","attachments":[
            {"kind":"file","fsPath":Path::new(&cwd).join("result.txt")}
        ]},agent("已处理")]);
        fixture.sessions.set_view(
            T1,
            view(
                T1,
                "重构登录",
                &cwd,
                "idle",
                json!([turn("next", "completed", items)]),
                json!([]),
            ),
        );
        say(&bridge, "me", "/switch 11111111").await;
        assert!(
            fixture
                .last_text()
                .starts_with("已在同步此会话\n当前专注会话：「重构登录」")
        );
        assert!(!fixture.last_text().contains("已处理"));
        let before = texts_sent(&fixture).len();
        bridge.poll_focus(true).await;
        bridge.poll_focus(true).await;
        assert_eq!(
            &texts_sent(&fixture)[before..],
            ["电脑端：同步进度", "已处理"]
        );
        assert_eq!(attachments_sent(&fixture).await.len(), 1);
    }
}

#[tokio::test]
async fn native_composer_does_not_consume_same_text_weixin_echo_before_it_arrives() {
    for input in [
        json!({"type":"userMessage","text":"继续","clientId":"desktop"}),
        json!({"type":"steeringUserMessage","text":"继续","clientUserMessageId":"steer"}),
    ] {
        let fixture = Fixture::new().await;
        let cwd = fixture.add_login_thread();
        let bridge = fixture.bridge();
        say(&bridge, "me", "/focus 11111111").await;
        say(&bridge, "me", "继续").await;
        let before = texts_sent(&fixture).len();
        let mut items = vec![input];
        fixture.sessions.set_view(
            T1,
            view(
                T1,
                "重构登录",
                &cwd,
                "active",
                json!([turn("t", "inProgress", json!(items))]),
                json!([]),
            ),
        );
        bridge.poll_focus(true).await;
        assert_eq!(&texts_sent(&fixture)[before..], ["电脑端：继续"]);
        say(&bridge, "me", "/focus 11111111").await;
        let before = texts_sent(&fixture).len();
        items.extend([
            json!({"type":"userMessage","text":"继续","clientId":null}),
            agent("收到"),
        ]);
        fixture.sessions.set_view(
            T1,
            view(
                T1,
                "重构登录",
                &cwd,
                "idle",
                json!([turn("t", "completed", json!(items))]),
                json!([]),
            ),
        );
        bridge.poll_focus(true).await;
        assert_eq!(&texts_sent(&fixture)[before..], ["收到"]);
        assert!(bridge.inner().focus_sent_inputs.is_empty());
    }
}

#[tokio::test]
async fn follower_echo_matches_only_the_weixin_client_id_for_start_and_steer() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "/focus 11111111").await;
    say(&bridge, "me", "继续").await;
    let first = fixture.sessions.lock().last_client_id.clone();
    say(&bridge, "me", "继续").await;
    let second = fixture.sessions.lock().last_client_id.clone();
    assert_ne!(first, second);
    let before = texts_sent(&fixture).len();
    let items = json!([
        {"type":"userMessage","text":"继续","clientId":first},
        {"type":"steeringUserMessage","text":"继续","clientUserMessageId":"desktop"},
        {"type":"steeringUserMessage","text":"继续","clientUserMessageId":second},
        agent("收到")
    ]);
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "idle",
            json!([turn("t", "completed", items)]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    assert_eq!(&texts_sent(&fixture)[before..], ["电脑端：继续", "收到"]);
    assert!(bridge.inner().focus_sent_inputs.is_empty());
}

#[tokio::test]
async fn desktop_inputs_and_steering_are_forwarded_once_without_weixin_echo() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    let mut turns: Vec<_> = (0..80)
        .map(|i| {
            turn(
                &format!("old-{i}"),
                "completed",
                json!([{"type":"userMessage","text":"旧消息"},agent("旧回复")]),
            )
        })
        .collect();
    turns.push(turn(
        "active",
        "inProgress",
        json!([{"type":"userMessage","text":"进入前"}]),
    ));
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "active", json!(turns), json!([])),
    );
    say(&bridge, "me", "/switch 11111111").await;
    say(&bridge, "me", "微信插话").await;
    let before = texts_sent(&fixture).len();
    let active = turns.last_mut().unwrap();
    active["items"].as_array_mut().unwrap().extend([
        json!({"type":"steeringUserMessage","text":"微信插话"}),
        json!({"type":"steeringUserMessage","text":"电脑追加"}),
    ]);
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "active", json!(turns), json!([])),
    );
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    assert_eq!(&texts_sent(&fixture)[before..], ["电脑端：电脑追加"]);
    let restarted = fixture.bridge();
    say(&restarted, "me", "/status").await;
    let before = texts_sent(&fixture).len();
    let active = turns.last_mut().unwrap();
    active["status"] = json!("completed");
    active["items"]
        .as_array_mut()
        .unwrap()
        .push(agent("已完成"));
    turns.push(turn(
        "next",
        "completed",
        json!([{"type":"userMessage","text":"下一轮"},agent("收到")]),
    ));
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "idle", json!(turns), json!([])),
    );
    restarted.poll_focus(true).await;
    restarted.poll_focus(true).await;
    assert_eq!(
        &texts_sent(&fixture)[before..],
        ["已完成", "电脑端：下一轮", "收到"]
    );
}

#[tokio::test]
async fn expanded_history_never_sends_pre_focus_inputs_or_media() {
    let (fixture, bridge, cwd) = export_setup(0).await;
    let before = texts_sent(&fixture);
    let mut old = turn(
        "previous-page",
        "completed",
        json!([
            {"type":"userMessage","text":"历史消息","attachments":[{"fsPath":Path::new(&cwd).join("result.txt")}]},
            agent("历史回复")
        ]),
    );
    old["startedAtMs"] = json!(now_ms() - 60_000);
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "idle", json!([old]), json!([])),
    );
    bridge.poll_focus(true).await;
    assert_eq!(texts_sent(&fixture), before);
    assert!(attachments_sent(&fixture).await.is_empty());
}

#[tokio::test]
async fn desktop_steer_with_native_image_card_sends_image_once_not_as_a_file() {
    let (fixture, bridge, cwd) = export_setup(2).await;
    let before = texts_sent(&fixture).len();
    let dir = cwd.replace('\\', "/");
    let input = json!({
        "type":"steeringUserMessage", "status":"accepted",
        "input":[{"type":"text","text":"电脑补充"},{"type":"localImage","path":Path::new(&cwd).join("apple.png")}],
        "attachments":[
            {"label":"result.txt","fsPath":format!("{dir}/result.txt")},
            {"label":"apple.png","fsPath":format!("{dir}/apple.png"),"isImageAttachment":true}
        ]
    });
    let state = json!({"threadId":T1,"cwd":cwd,"threadRuntimeStatus":{"type":"active"},
        "turns":[{"turnId":"desktop","status":"inProgress","items":[input]}]});
    fixture.sessions.set_view(
        T1,
        crate::remote_control::follower::build_view(T1, &state, None),
    );
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    assert_eq!(&texts_sent(&fixture)[before..], ["电脑端：电脑补充"]);
    let media = attachments_sent(&fixture).await;
    assert_eq!(media.len(), 2);
    assert_eq!(
        media[0]["msg"]["item_list"][0]["file_item"]["file_name"],
        "result.txt"
    );
    assert_eq!(media[1]["msg"]["item_list"][0]["type"], 2);
}

#[tokio::test]
async fn desktop_mixed_steer_reaches_weixin_once_across_live_and_completed_views() {
    use crate::remote_control::follower::build_view;

    let (fixture, bridge, cwd) = export_setup(2).await;
    let (prompt, _) = ask(&fixture, &bridge, "微信开头", "mixed-context").await;
    let before = texts_sent(&fixture).len();
    let path = Path::new(&cwd).join("result.txt");
    let mut state = json!({
        "threadId": T1, "cwd": cwd, "threadRuntimeStatus": {"type":"active"},
        "turns":[{"turnId":"mixed-825", "status":"inProgress", "items":[
            {"type":"userMessage","content":[{"type":"text","text":prompt}]}
        ]}]
    });
    fixture.sessions.set_view(T1, build_view(T1, &state, None));
    bridge.poll_focus(true).await;
    let caption = format!(
        "# Files mentioned by the user:\n\n## result.txt: {}\n\n## My request:\n桌面测试 825",
        path.display()
    );
    use base64::Engine;
    let bytes = std::fs::read(Path::new(&cwd).join("apple.png")).unwrap();
    let image = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    );
    state["turns"][0]["items"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "type":"steeringUserMessage",
            "attachments":[{"label":"result.txt","fsPath":path,"path":path}],
            "input":[{"type":"text","text":caption},{"type":"image","imageUrl":image}]
        }));
    fixture.sessions.set_view(T1, build_view(T1, &state, None));
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    assert_eq!(&texts_sent(&fixture)[before..], ["电脑端：桌面测试 825"]);
    let media = attachments_sent(&fixture).await;
    assert_eq!(media.len(), 2);
    assert_eq!(media[0]["msg"]["item_list"][0]["type"], 4);
    assert_eq!(
        media[0]["msg"]["item_list"][0]["file_item"]["file_name"],
        "result.txt"
    );
    assert_eq!(media[1]["msg"]["item_list"][0]["type"], 2);
    for message in &media {
        assert_eq!(message["msg"]["to_user_id"], "me");
        assert_eq!(message["msg"]["context_token"], "mixed-context");
    }

    // 完成态从历史重读，插话会变成普通用户消息，文件只剩正文里的展示路径。
    state["threadRuntimeStatus"]["type"] = json!("idle");
    state["turns"][0]["status"] = json!("completed");
    state["turns"][0]["items"][1] = json!({"type":"userMessage", "content":[
        {"type":"text","text":caption}, {"type":"image","url":image}
    ]});
    state["turns"][0]["items"]
        .as_array_mut()
        .unwrap()
        .push(agent("收到 825"));
    fixture.sessions.set_view(T1, build_view(T1, &state, None));
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    assert_eq!(
        &texts_sent(&fixture)[before..],
        ["电脑端：桌面测试 825", "收到 825"]
    );
    assert_eq!(attachments_sent(&fixture).await, media);
}

#[tokio::test]
async fn native_clipboard_png_is_forwarded_once_only_as_a_desktop_image() {
    use crate::remote_control::follower::build_view;

    let (fixture, bridge, cwd) = export_setup(1).await;
    let clipboard = || {
        tempfile::Builder::new()
            .prefix(&format!("codex-clipboard-{}", uuid::Uuid::new_v4()))
            .rand_bytes(0)
            .suffix(".png")
            .tempfile()
            .unwrap()
            .into_temp_path()
    };
    let png = clipboard();
    image::RgbImage::new(2, 2).save(&png).unwrap();
    let path: &Path = png.as_ref();
    let display = path.to_string_lossy().replace('\\', "/");
    let caption = format!(
        "# Files mentioned by the user:\n\n## paste.png: {display}\nImage attachment: true\n\n## My request:\n"
    );
    let mut state = json!({"threadId":T1,"cwd":cwd,"threadRuntimeStatus":{"type":"active"},
    "turns":[{"turnId":"paste","status":"inProgress","items":[
        {"type":"userMessage","content":[{"type":"text","text":caption},{"type":"localImage","path":path}]}
    ]}]});
    let before = texts_sent(&fixture).len();
    fixture.sessions.set_view(T1, build_view(T1, &state, None));
    bridge.poll_focus(true).await;
    state["turns"][0]["status"] = json!("completed");
    fixture.sessions.set_view(T1, build_view(T1, &state, None));
    bridge.poll_focus(true).await;
    assert_eq!(&fixture.gateway.texts()[before..], ["电脑端：1 张图片", ""]);
    let messages = attachments_sent(&fixture).await;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["msg"]["item_list"][0]["type"], 2);

    let invalid = clipboard();
    std::fs::write(&invalid, b"\x89PNG\r\n\x1a\nnot a png").unwrap();
    let items = json!([
        {"type":"userMessage","content":[{"type":"text","text":caption}]},
        {"type":"userMessage","attachments":[{"kind":"image","path":path}]},
        {"type":"userMessage","content":[{"type":"localImage","path":invalid.to_str().unwrap()}]},
        {"type":"steeringUserMessage","input":[{"type":"mention","path":path}]}
    ]);
    state["turns"] = json!([turn("blocked", "completed", items)]);
    fixture.sessions.set_view(T1, build_view(T1, &state, None));
    bridge.poll_focus(true).await;
    assert_eq!(attachments_sent(&fixture).await, messages);
    assert!(crate::connect::outbound::read_workspace_file(path, Path::new(&cwd)).is_err());
}

#[tokio::test]
async fn selected_desktop_files_outside_workspace_send_source_before_media_only_once() {
    let (fixture, bridge, cwd) = export_setup(3).await;
    fixture.outbound.set(false, "me", "");
    let dir = fixture.dir.path().join("屏幕截图 (moss)");
    std::fs::create_dir(&dir).unwrap();
    let png = dir.join("截图.png");
    let jpg = dir.join("照片.jpg");
    let doc = dir.join("附件.txt");
    image::RgbImage::new(2, 2).save(&png).unwrap();
    image::RgbImage::new(2, 2).save(&jpg).unwrap();
    std::fs::write(&doc, "test").unwrap();
    let before = fixture.gateway.texts().len();
    let state = json!({"threadId":T1,"cwd":cwd,"threadRuntimeStatus":{"type":"active"},
    "turns":[{"turnId":"selected","status":"inProgress","items":[
        {"type":"userMessage","content":[{"type":"localImage","path":png},{"type":"localImage","path":jpg}]},
        {"type":"steeringUserMessage","input":[{"type":"text","text":"说明"}],
            "attachments":[{"kind":"file","path":doc,"fsPath":doc}]}
    ]}]});
    fixture.sessions.set_view(
        T1,
        crate::remote_control::follower::build_view(T1, &state, None),
    );
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    assert_eq!(
        &fixture.gateway.texts()[before..],
        ["电脑端：2 张图片", "", "", "电脑端：说明", ""]
    );
    let media = attachments_sent(&fixture).await;
    assert_eq!(
        media
            .iter()
            .map(|m| m["msg"]["item_list"][0]["type"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [2, 2, 4]
    );
    for path in [png, jpg, doc] {
        assert!(crate::connect::outbound::read_workspace_file(&path, Path::new(&cwd)).is_err());
    }
}

#[tokio::test]
async fn desktop_pasted_image_uploads_once_but_remote_or_mislabeled_images_never_upload() {
    let (fixture, bridge, cwd) = export_setup(1).await;
    fixture.outbound.set(false, "me", "");
    use base64::Engine;
    let bytes = std::fs::read(Path::new(&cwd).join("apple.png")).unwrap();
    let png = json!({"kind":"image","url":format!("data:image/png;base64,{}",base64::engine::general_purpose::STANDARD.encode(bytes))});
    let input = json!({"type":"steeringUserMessage","text":"粘贴图片","attachments":[png,png,
        {"kind":"image","url":"data:image/png;base64,iVBORw0KGgo="},
        {"kind":"image","url":"data:image/png;base64,not-valid!"},
        {"kind":"image","url":"https://example.invalid/paste.png"}
    ]});
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "active",
            json!([turn("paste", "inProgress", json!([input]))]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    let messages = attachments_sent(&fixture).await;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["msg"]["item_list"][0]["type"], 2);
    let text = texts_sent(&fixture).join("\n");
    assert!(text.contains("电脑端：粘贴图片") && text.contains("未同步"));
    assert!(!text.contains("base64") && !text.contains("example.invalid"));
}

#[tokio::test]
async fn desktop_attachments_follow_the_bound_peer_and_authorized_workspace_only() {
    let (fixture, bridge, cwd) = export_setup(2).await;
    let (prompt, _) = ask(&fixture, &bridge, "微信的消息", "fresh-context").await;
    let outside = fixture.dir.path().join("outside.txt");
    std::fs::write(&outside, b"not for sharing").unwrap();
    let image = Path::new(&cwd).join("apple.png");
    let file = Path::new(&cwd).join("result.txt");
    let input = json!({"type":"userMessage","text":"电脑附件","attachments":[
        {"kind":"image","fsPath":image},{"fsPath":file,"label":"result.txt"},{"kind":"file","path":file},
        {"kind":"file","path":outside},{"kind":"image","url":"https://example.invalid/no-fetch"}
    ]});
    let items = json!([input,{"type":"steeringUserMessage","text":prompt,"attachments":[{"kind":"file","path":file}]}]);
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "active",
            json!([turn("sync", "inProgress", items)]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    let messages = attachments_sent(&fixture).await;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["msg"]["item_list"][0]["type"], 2);
    assert_eq!(messages[1]["msg"]["item_list"][0]["type"], 4);
    for message in messages {
        assert_eq!(message["msg"]["to_user_id"], "me");
        assert_eq!(message["msg"]["context_token"], "fresh-context");
    }
    let text = texts_sent(&fixture).join("\n");
    assert!(
        text.contains("电脑端：电脑附件") && text.contains("未同步"),
        "{text}"
    );
    assert!(!text.contains("微信的消息") && !text.contains("WEIXIN_ATTACHMENTS"));
}

#[tokio::test]
async fn rejected_desktop_notice_precedes_queued_image_and_export() {
    let (fixture, bridge, cwd) = export_setup(2).await;
    let (prompt, marker) = ask(&fixture, &bridge, "回传文件", "old").await;
    let image = Path::new(&cwd).join("apple.png");
    let reply = format!(
        "完成\n{marker} {}",
        json!([{"kind":"file","path":"result.txt"}])
    );
    let items = json!([
        {"type":"userMessage","text":prompt},
        {"type":"steeringUserMessage","text":"电脑插话","attachments":[{"kind":"image","fsPath":image}]},
        agent(&reply)
    ]);
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "idle",
            json!([turn("mixed", "completed", items)]),
            json!([]),
        ),
    );
    fixture.gateway.fail.store(true, Ordering::SeqCst);
    bridge.poll_focus(true).await;
    assert_eq!(bridge.inner().pending_media.len(), 2);
    assert_eq!(bridge.state().pending.len(), 2);
    assert!(
        !std::fs::read_to_string(fixture.path())
            .unwrap()
            .contains("aes_key")
    );
    assert!(attachments_sent(&fixture).await.is_empty());
    say(&bridge, "friend", "/status").await;
    assert!(attachments_sent(&fixture).await.is_empty());
    say(&bridge, "me", "/status").await;
    assert_eq!(bridge.inner().pending_media.len(), 2);
    std::fs::write(image, b"changed after upload").unwrap();
    fixture.gateway.fail.store(false, Ordering::SeqCst);
    bridge
        .handle_inbound(&message("me", "/status", "fresh"), "/status")
        .await;
    say(&bridge, "me", "/status").await;
    bridge.poll_focus(true).await;
    let messages = attachments_sent(&fixture).await;
    assert_eq!(
        messages.len(),
        2,
        "来源提示被拒收，随后成功补发图片、文件各一次"
    );
    assert_eq!(messages[0]["msg"]["item_list"][0]["type"], 2);
    assert_eq!(messages[1]["msg"]["item_list"][0]["type"], 4);
    assert!(
        messages
            .iter()
            .all(|m| m["msg"]["context_token"] == "fresh")
    );
    let sent = fixture.gateway.texts();
    let notice = sent
        .iter()
        .position(|s| s.contains("电脑端：电脑插话"))
        .unwrap();
    assert_eq!(&sent[notice + 1..notice + 3], ["", ""]);
    assert!(bridge.inner().pending_media.is_empty() && bridge.state().pending.is_empty());
    let texts = texts_sent(&fixture);
    assert_eq!(
        texts
            .iter()
            .filter(|s| s.contains("电脑端：电脑插话") && s.contains("完成"))
            .count(),
        1
    );
}

#[tokio::test]
async fn rejected_media_reuses_upload_without_repeating_desktop_notice() {
    let (fixture, bridge, cwd) = export_setup(1).await;
    Mock::given(method("POST"))
        .and(path("/ilink/bot/sendmessage"))
        .and(|r: &wiremock::Request| {
            r.body_json::<Value>().unwrap()["msg"]["item_list"][0]["type"] == 2
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ret":-14})))
        .with_priority(1)
        .up_to_n_times(1)
        .expect(1)
        .mount(&fixture.gateway.server)
        .await;
    let image = Path::new(&cwd).join("apple.png");
    let input = json!({"type":"userMessage","attachments":[{"kind":"image","fsPath":image}]});
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "active",
            json!([turn("sync", "inProgress", json!([input]))]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    assert_eq!(bridge.inner().pending_media.len(), 1);
    std::fs::write(image, b"changed").unwrap();
    bridge
        .handle_inbound(&message("me", "/status", "fresh"), "/status")
        .await;
    let messages = attachments_sent(&fixture).await;
    assert_eq!(messages.len(), 2);
    assert_eq!(
        messages[0]["msg"]["item_list"],
        messages[1]["msg"]["item_list"]
    );
    assert_eq!(messages[1]["msg"]["context_token"], "fresh");
    assert_eq!(
        texts_sent(&fixture)
            .iter()
            .filter(|s| *s == "电脑端：1 张图片")
            .count(),
        1
    );
}

#[tokio::test]
async fn pending_media_respects_reselection_switch_exit_and_revoked_authorization() {
    for action in [
        "/退出",
        "/status",
        "/状态",
        "/switch 11111111",
        "/switch 22222222",
    ] {
        let (fixture, bridge, cwd) = export_setup(1).await;
        fixture.sessions.add(
            T2,
            "写文档",
            &cwd,
            "空闲",
            view(T2, "写文档", &cwd, "idle", json!([]), json!([])),
        );
        let file = Path::new(&cwd).join("result.txt");
        let items = json!([{"type":"userMessage","text":"电脑附件","attachments":[{"kind":"file","fsPath":file}]}]);
        fixture.sessions.set_view(
            T1,
            view(
                T1,
                "重构登录",
                &cwd,
                "active",
                json!([turn("sync", "inProgress", items)]),
                json!([]),
            ),
        );
        fixture.gateway.fail.store(true, Ordering::SeqCst);
        bridge.poll_focus(true).await;
        assert_eq!(bridge.inner().pending_media.len(), 1);
        fixture.gateway.fail.store(false, Ordering::SeqCst);
        if action == "/status" {
            fixture.outbound.set(false, "me", &cwd);
        } else if action == "/状态" {
            fixture.outbound.set(false, "other", &cwd);
        }
        if action == "/switch 11111111" {
            say(&bridge, "me", "/switch 99999999").await;
            assert_eq!(bridge.inner().pending_media.len(), 1);
            assert!(attachments_sent(&fixture).await.is_empty());
        }
        say(&bridge, "me", action).await;
        assert!(bridge.inner().pending_media.is_empty());
        bridge.poll_focus(true).await;
        let media = attachments_sent(&fixture).await;
        if matches!(action, "/switch 11111111" | "/status") {
            assert_eq!(media.len(), 1);
        } else {
            assert!(media.is_empty());
        }
        if action == "/状态" {
            assert!(
                texts_sent(&fixture)
                    .iter()
                    .any(|s| s.contains("附件未能补发"))
            );
        }
    }
}

#[tokio::test]
async fn desktop_plain_path_is_not_an_upload_and_changed_owner_stops_media() {
    let (fixture, bridge, cwd) = export_setup(0).await;
    let file = Path::new(&cwd).join("result.txt");
    let plain = json!({"type":"userMessage","text":format!("[result]({})",file.display()),
        "attachments":[{"kind":"file","path":file,"fromText":true},{"kind":"file","path":file}]});
    let attached =
        json!({"type":"userMessage","text":"附件","attachments":[{"kind":"file","fsPath":file}]});
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "active",
            json!([turn("plain", "inProgress", json!([plain]))]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    assert!(fixture.last_text().contains("电脑端：[result]"));
    fixture.outbound.set(false, "other", &cwd);
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "idle",
            json!([turn("revoked", "completed", json!([attached]))]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    assert!(fixture.last_text().contains("电脑端附件未同步"));
    assert!(attachments_sent(&fixture).await.is_empty());
}

#[tokio::test]
async fn focus_all_files_accepts_absolute_paths_but_not_old_declarations_or_secrets() {
    use crate::connect::outbound::{OutboundPolicy, OutboundScope};
    let (fixture, mut bridge, cwd) = export_setup(2).await;
    let (first, old) = ask(&fixture, &bridge, "发文件", "first").await;
    bridge.outbound = OutboundPolicy::with_scope(true, "me", "", OutboundScope::All, "");
    let (second, marker) = ask(&fixture, &bridge, "再发图片和文档", "last").await;
    assert!(second.contains("本机绝对路径"));
    let image = fixture.dir.path().join("图片.png");
    let file = fixture.dir.path().join("文档.txt");
    let secret = fixture.dir.path().join(".env");
    image::RgbImage::new(2, 2).save(&image).unwrap();
    std::fs::write(&file, "hello").unwrap();
    std::fs::write(&secret, "fake").unwrap();
    let reply = format!(
        "结果\n{old} {}\n{marker} {}",
        json!([{"kind":"file","path":Path::new(&cwd).join("result.txt")}]),
        json!([{"kind":"image","path":image},{"kind":"file","path":file},{"kind":"file","path":secret}])
    );
    let finished = turn(
        "mixed",
        "completed",
        json!([
            {"type":"userMessage","text":first},{"type":"steeringUserMessage","text":second},agent(&reply)
        ]),
    );
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "idle", json!([finished]), json!([])),
    );
    bridge.poll_focus(true).await;
    let messages = attachments_sent(&fixture).await;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["msg"]["item_list"][0]["type"], 2);
    assert_eq!(
        messages[1]["msg"]["item_list"][0]["file_item"]["file_name"],
        "文档.txt"
    );
    assert!(fixture.last_text().contains("权限已变更"));
    assert!(fixture.last_text().contains("敏感"));
}

#[tokio::test]
async fn focus_returns_only_authorized_attachments_from_the_matching_weixin_turn() {
    let (fixture, bridge, cwd) = export_setup(2).await;
    std::fs::write(fixture.dir.path().join("outside.txt"), b"outside").unwrap();
    let (prompt, marker) = ask(&fixture, &bridge, "生成并发送图片和文件", "request-token").await;
    let final_reply = format!(
        "成品已生成\n{marker} {}",
        json!([
            {"kind": "image", "path": "apple.png"},
            {"kind": "file", "path": "result.txt"},
            {"kind": "file", "path": "../outside.txt"}
        ])
    );
    // 同一会话里另一轮（比如桌面上发起的）：没有这条微信消息的回传说明，声明不算数，但声明行也不能转到微信。
    let unregistered_turn = turn("t-desktop", "completed", json!([agent(&final_reply)]));
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "idle",
            json!([unregistered_turn.clone()]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    assert!(attachments_sent(&fixture).await.is_empty());
    assert_eq!(
        fixture.last_text(),
        format!("成品已生成\n{NO_REGISTRATION}")
    );

    let focused_turn = turn(
        "t-weixin",
        "completed",
        json!([{"type": "userMessage", "text": prompt}, agent(&final_reply)]),
    );
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "idle",
            json!([unregistered_turn, focused_turn]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    let messages = attachments_sent(&fixture).await;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["msg"]["item_list"][0]["type"], 2);
    assert_eq!(messages[1]["msg"]["item_list"][0]["type"], 4);
    for message in messages {
        assert_eq!(message["msg"]["to_user_id"], "me");
        assert_eq!(message["msg"]["context_token"], "request-token");
    }
    assert!(fixture.last_text().contains("成品已生成"));
    assert!(fixture.last_text().contains("附件回传失败"));
    assert!(
        texts_sent(&fixture)
            .iter()
            .all(|text| !text.contains("WEIXIN_ATTACHMENTS"))
    );
}

#[tokio::test]
async fn declarations_are_stripped_even_when_the_registration_is_gone() {
    let (fixture, bridge, cwd) = export_setup(0).await;
    let (prompt, marker) = ask(&fixture, &bridge, "把图发我", "token-1").await;
    let image = json!([{"kind": "image", "path": "apple.png"}]);

    // 管理器重启：回传登记只在内存里，没了。回复只有声明一行时也不能退回去转发旁白。
    let restarted = fixture.bridge_with(Some("me"), PeerMode::Direct, false);
    say(&restarted, "me", "/状态").await; // 重启后先有一条消息，才有 context_token 可回
    let old = turn(
        "t-old",
        "completed",
        json!([{ "type": "userMessage", "text": "重构登录" }, agent("登录页改好了")]),
    );
    let declaration_only = turn(
        "t-1",
        "completed",
        json!([{"type": "userMessage", "text": prompt}, commentary("先看看目录"), agent("我先找找图在哪"), agent(&format!("`{marker} {image}`"))]),
    );
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "idle",
            json!([old.clone(), declaration_only.clone()]),
            json!([]),
        ),
    );
    restarted.poll_focus(true).await;
    assert_eq!(fixture.last_text(), NO_REGISTRATION);

    // 再进入时附上的上一条回复也不带声明行（只有声明的那一轮跳过）。
    say(&restarted, "me", "/退出").await;
    say(&restarted, "me", "/进入 11111111").await;
    assert!(
        fixture
            .last_text()
            .contains("上一条 Codex 回复：\n登录页改好了"),
        "{}",
        fixture.last_text()
    );

    // /退出 清掉了进行中那一轮的登记：照样去掉声明行，说明附件没发。
    let (prompt, marker) = ask(&fixture, &restarted, "再发一次", "token-2").await;
    say(&restarted, "me", "/退出").await;
    say(&restarted, "me", "/进入 11111111").await;
    let after_exit = turn(
        "t-2",
        "completed",
        json!([{"type": "userMessage", "text": prompt}, agent(&format!("做好了\n\n{marker} {image}\n"))]),
    );
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "idle",
            json!([old, declaration_only, after_exit]),
            json!([]),
        ),
    );
    restarted.poll_focus(true).await;
    assert_eq!(fixture.last_text(), format!("做好了\n{NO_REGISTRATION}"));

    let texts = texts_sent(&fixture);
    assert!(
        texts.iter().all(|text| !text.contains("WEIXIN_ATTACHMENTS")
            && !text.contains("先看看目录")
            && !text.contains("我先找找图在哪")),
        "{texts:?}"
    );
    assert!(attachments_sent(&fixture).await.is_empty());
}

#[tokio::test]
async fn a_declaration_only_reply_sends_just_the_attachments() {
    let (fixture, bridge, cwd) = export_setup(1).await;
    let (prompt, marker) = ask(&fixture, &bridge, "把图发我", "token-1").await;
    let before = texts_sent(&fixture).len();
    let finished = turn(
        "t-1",
        "completed",
        json!([
            {"type": "userMessage", "text": prompt},
            commentary("先看看目录"),
            agent("我先找找图在哪"),
            agent(&format!("{marker} {}", json!([{"kind": "image", "path": "apple.png"}])))
        ]),
    );
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "idle", json!([finished]), json!([])),
    );
    bridge.poll_focus(true).await;
    let messages = attachments_sent(&fixture).await;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["msg"]["item_list"][0]["type"], 2);
    assert_eq!(
        texts_sent(&fixture).len(),
        before,
        "没有文字可发：不拿旁白和前面的回复凑数"
    );
}

#[tokio::test]
async fn steered_messages_merge_their_declarations_and_use_the_latest_token() {
    let (fixture, bridge, cwd) = export_setup(2).await;
    let (first, first_marker) = ask(&fixture, &bridge, "生成图片", "token-1").await;
    let (second, second_marker) = ask(&fixture, &bridge, "顺便把结果文件也发来", "token-2").await;
    assert_ne!(first_marker, second_marker);
    let reply = format!(
        "都好了\n{first_marker} {}\n{second_marker} {}",
        json!([{"kind": "image", "path": "apple.png"}]),
        json!([{"kind": "file", "path": "result.txt"}, {"kind": "image", "path": "apple.png"}])
    );
    let finished = turn(
        "t-1",
        "completed",
        json!([{"type": "userMessage", "text": first}, {"type": "steeringUserMessage", "text": second}, agent(&reply)]),
    );
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "idle", json!([finished]), json!([])),
    );
    bridge.poll_focus(true).await;
    let messages = attachments_sent(&fixture).await;
    assert_eq!(messages.len(), 2, "两条声明合并，重复的图只发一次");
    assert_eq!(messages[0]["msg"]["item_list"][0]["type"], 2);
    assert_eq!(messages[1]["msg"]["item_list"][0]["type"], 4);
    assert!(
        messages
            .iter()
            .all(|message| message["msg"]["context_token"] == "token-2"),
        "用最新一条微信消息的 token"
    );
    assert_eq!(fixture.last_text(), "都好了");
    let logs = fixture.logs();
    let (_, detail) = logs
        .iter()
        .find(|(event, _)| event == "weixin.jiajia_focus_export")
        .expect("回传记日志");
    assert_eq!(
        detail,
        &json!({ "registrations": 2, "files": 2, "sent": 2, "problems": 0 })
    );
}

#[tokio::test]
async fn a_registration_only_matches_turns_of_its_own_session() {
    let (fixture, bridge, cwd) = export_setup(1).await;
    fixture.sessions.add(
        T2,
        "写文档",
        &cwd,
        "空闲",
        view(T2, "写文档", &cwd, "idle", json!([]), json!([])),
    );
    let (prompt, marker) = ask(&fixture, &bridge, "把图发我", "token-1").await;
    let reply = format!(
        "拿去\n{marker} {}",
        json!([{"kind": "image", "path": "apple.png"}])
    );
    let finished = |id: &str| {
        turn(
            id,
            "completed",
            json!([{"type": "userMessage", "text": prompt}, agent(&reply)]),
        )
    };

    // 另一个会话里出现了同样的说明和声明（比如提示被复制过去）：不认。
    bridge.inner().state.focus.get_mut("me").unwrap().thread_id = T2.into();
    fixture.sessions.set_view(
        T2,
        view(
            T2,
            "写文档",
            &cwd,
            "idle",
            json!([finished("t-other")]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    assert!(attachments_sent(&fixture).await.is_empty());
    assert_eq!(fixture.last_text(), format!("拿去\n{NO_REGISTRATION}"));

    // 登记没被别的会话领走：回到原会话那一轮照常发。
    bridge.inner().state.focus.get_mut("me").unwrap().thread_id = T1.into();
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "idle",
            json!([finished("t-mine")]),
            json!([]),
        ),
    );
    bridge.poll_focus(true).await;
    assert_eq!(attachments_sent(&fixture).await.len(), 1);
    assert_eq!(fixture.last_text(), "拿去");
}

#[tokio::test]
async fn bad_declarations_send_nothing_and_say_why() {
    let (fixture, bridge, cwd) = export_setup(0).await;
    let mut turns = Vec::new();
    let mut finish = |id: &str, status: &str, prompt: &str, reply: String| {
        turns.push(turn(
            id,
            status,
            json!([{"type": "userMessage", "text": prompt}, agent(&reply)]),
        ));
        fixture.sessions.set_view(
            T1,
            view(
                T1,
                "重构登录",
                &cwd,
                "idle",
                Value::Array(turns.clone()),
                json!([]),
            ),
        );
    };

    let (prompt, marker) = ask(&fixture, &bridge, "发图", "token-1").await;
    finish(
        "t-1",
        "completed",
        &prompt,
        format!("坏了\n{marker} [not json]"),
    );
    bridge.poll_focus(true).await;
    assert_eq!(
        fixture.last_text(),
        "坏了\n（附件回传失败：附件回传声明格式错误）"
    );

    let (prompt, marker) = ask(&fixture, &bridge, "发一堆", "token-2").await;
    let many: Vec<Value> = (0..11)
        .map(|index| json!({"kind": "file", "path": format!("f{index}.txt")}))
        .collect();
    finish(
        "t-2",
        "completed",
        &prompt,
        format!("太多了\n{marker} {}", Value::Array(many)),
    );
    bridge.poll_focus(true).await;
    assert_eq!(
        fixture.last_text(),
        "太多了\n（附件回传失败：一次最多回传 10 个附件，这次声明了 11 个，都没有发送）"
    );

    let (prompt, marker) = ask(&fixture, &bridge, "发个空的", "token-3").await;
    finish("t-3", "completed", &prompt, format!("空的\n{marker} []"));
    bridge.poll_focus(true).await;
    assert_eq!(
        fixture.last_text(),
        "空的\n（附件回传失败：声明里没有附件）"
    );

    // 用了上一轮的旧标记。
    let (prompt, _) = ask(&fixture, &bridge, "再来", "token-4").await;
    finish(
        "t-4",
        "completed",
        &prompt,
        format!(
            "旧的\n{marker} {}",
            json!([{"kind": "image", "path": "apple.png"}])
        ),
    );
    bridge.poll_focus(true).await;
    assert_eq!(
        fixture.last_text(),
        "旧的\n（附件回传失败：声明的标记不属于这一轮，没有发送）"
    );

    // 被停止的一轮：不发附件，声明行照样去掉。
    let (prompt, marker) = ask(&fixture, &bridge, "做一半", "token-5").await;
    finish(
        "t-5",
        "interrupted",
        &prompt,
        format!(
            "做到一半\n{marker} {}",
            json!([{"kind": "image", "path": "apple.png"}])
        ),
    );
    bridge.poll_focus(true).await;
    assert_eq!(fixture.last_text(), "做到一半\n\n（这一轮被停止了）");

    assert!(
        texts_sent(&fixture)
            .iter()
            .all(|text| !text.contains("WEIXIN_ATTACHMENTS"))
    );
    assert!(attachments_sent(&fixture).await.is_empty());
}

#[tokio::test]
async fn status_tells_where_returned_files_go() {
    let (fixture, bridge, cwd) = export_setup(0).await;
    say(&bridge, "me", "/状态").await;
    let text = fixture.last_text();
    let workspace = Path::new(&cwd).canonicalize().unwrap();
    let line = format!("附件回传可用，要回传的文件放在 {}", workspace.display());
    assert!(
        text.lines().any(|l| l == line),
        "回传目录就是项目目录时不加说明：{text}"
    );

    // 回传目录和会话的项目目录不是一个：点出来。
    let mut other = Fixture::new().await;
    other.add_login_thread();
    let outbox = other.dir.path().join("outbox");
    std::fs::create_dir(&outbox).unwrap();
    other.outbound =
        crate::connect::outbound::OutboundPolicy::new(true, "me", &outbox.display().to_string());
    let bridge = other.bridge();
    say(&bridge, "me", "/进入 11111111").await;
    say(&bridge, "me", "/状态").await;
    let text = other.last_text();
    assert!(
        text.contains(&format!(
            "附件回传可用，要回传的文件放在 {}（不是这个会话的项目目录）",
            outbox.canonicalize().unwrap().display()
        )),
        "{text}"
    );

    // 没开回传：说为什么不可用。
    let off = Fixture::new().await;
    off.add_login_thread();
    let bridge = off.bridge();
    say(&bridge, "me", "/进入 11111111").await;
    say(&bridge, "me", "/状态").await;
    assert!(
        off.last_text()
            .contains("附件回传不可用（微信附件回传未开启）"),
        "{}",
        off.last_text()
    );
}

#[tokio::test]
async fn a_vanished_focus_session_exits_automatically_and_says_so_once() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "/进入 11111111").await;
    fixture.sessions.remove(T1);
    // 重启后第一次看就发现没了。
    let restarted = fixture.bridge();
    restarted.seed_tokens(&BTreeMap::from([("me".to_string(), "saved".to_string())]));
    restarted.poll_focus(true).await;
    assert_eq!(
        fixture.last_text(),
        "专注的会话「重构登录」已经不在了，已退出专注，回到加加。"
    );
    assert!(restarted.state().focus.is_empty());
    let count = fixture.gateway.texts().len();
    restarted.poll_focus(true).await;
    assert_eq!(fixture.gateway.texts().len(), count, "只说一次");

    // 发消息时才发现没了：退出并说明这条没发出去。
    fixture.add_login_thread();
    say(&restarted, "me", "/进入 11111111").await;
    fixture.sessions.remove(T1);
    assert_eq!(say(&restarted, "me", "还在吗").await, Inbound::Handled);
    assert!(
        fixture
            .last_text()
            .contains("「重构登录」已经不在了，已退出专注，回到加加。这条没发出去"),
        "{}",
        fixture.last_text()
    );
    assert!(restarted.state().focus.is_empty());
}

// ---------- 附件 ----------

#[tokio::test]
async fn focus_forwards_weixin_images_and_reports_failed_downloads() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    Mock::given(method("GET"))
        .and(path("/image"))
        .respond_with(
            ResponseTemplate::new(200).set_body_bytes(b"\x89PNG\r\n\x1a\nfixture".to_vec()),
        )
        .mount(&fixture.gateway.server)
        .await;
    let bridge = fixture.bridge();
    say(&bridge, "me", "/进入 11111111").await;

    let image = |url: String, text: Option<&str>| -> WeixinMessage {
        let mut items = vec![json!({ "type": 2, "image_item": { "url": url } })];
        if let Some(text) = text {
            items.insert(0, json!({ "type": 1, "text_item": { "text": text } }));
        }
        serde_json::from_value(
            json!({ "from_user_id": "me", "context_token": "ctx-me", "item_list": items }),
        )
        .unwrap()
    };
    let ok = image(
        format!("{}/image", fixture.gateway.server.uri()),
        Some("看看这个报错"),
    );
    assert_eq!(
        bridge.handle_inbound(&ok, "看看这个报错").await,
        Inbound::Handled
    );
    let sent = fixture.sessions.lock().sent.clone();
    assert_eq!(sent.len(), 1);
    let (thread, text, attachments) = &sent[0];
    assert_eq!((thread.as_str(), text.as_str()), (T1, "看看这个报错"));
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].kind, AttachmentKind::Image);
    assert_eq!(
        std::fs::read(&attachments[0].path).unwrap(),
        b"\x89PNG\r\n\x1a\nfixture",
        "图片下载到会话目录交给会话"
    );
    assert!(
        attachments[0].path.starts_with(
            fixture
                .dir
                .path()
                .join("CodexPlusPlus")
                .canonicalize()
                .unwrap()
        )
    );

    // 下载失败：不悄悄丢掉，说一声。
    let broken = image("http://127.0.0.1:1/x".into(), None);
    assert_eq!(bridge.handle_inbound(&broken, "").await, Inbound::Handled);
    assert!(
        fixture
            .last_text()
            .starts_with("附件没收到，没发给「重构登录」"),
        "{}",
        fixture.last_text()
    );
    assert_eq!(fixture.sessions.sent().len(), 1);
}

// ---------- 加加切进专注 ----------

#[tokio::test]
async fn jiajia_focus_request_switches_weixin_into_focus() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "帮我进入重构登录那个会话").await;
    fixture.jiajia.lock().focus_request = Some(crate::remote_control::jiajia::FocusRequest {
        thread_id: T1.into(),
        title: "重构登录".into(),
        at: now_ms(),
    });
    bridge.take_focus_request().await;
    assert!(
        fixture
            .last_text()
            .starts_with("已进入专注模式\n当前专注会话：「重构登录」"),
        "{}",
        fixture.last_text()
    );
    assert_eq!(bridge.state().focus["me"].thread_id, T1);
    assert_eq!(say(&bridge, "me", "继续改").await, Inbound::Handled);
    assert_eq!(
        fixture.sessions.sent(),
        [(T1.to_string(), "继续改".to_string(), 0)]
    );
    assert_eq!(fixture.jiajia.sent().len(), 1, "专注后不再经过加加");
    // 请求只取一次。
    bridge.take_focus_request().await;
    assert!(fixture.jiajia.lock().focus_request.is_none());
}

#[tokio::test]
async fn vanished_focus_exit_lists_waiting_cards_and_requires_number() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Jiajia, true);
    bridge.forward_once().await;
    say(&bridge, "me", "/进入 11111111").await;
    fixture.jiajia.push_card(
        T2,
        "部署",
        command_request(json!(3), json!(["accept", "decline"])),
    );
    bridge.forward_once().await;
    fixture.sessions.remove(T1);
    bridge.poll_focus(true).await;
    let text = fixture.last_text();
    assert!(
        text.contains("已退出专注")
            && text.contains("#1")
            && text.contains("部署")
            && text.contains("1 #1"),
        "{text}"
    );
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert!(fixture.jiajia.lock().responded.is_empty());
    assert_eq!(say(&bridge, "me", "1 #1").await, Inbound::Handled);
    assert_eq!(
        fixture.jiajia.lock().responded,
        [(T2.to_string(), json!(3), json!({ "decision": "accept" }))]
    );
}

#[tokio::test]
async fn pending_flush_preserves_other_sessions_and_failed_deliveries_and_matches_status_count() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    fixture.sessions.add(
        T2,
        "写文档",
        "/work/docs",
        "空闲",
        view(T2, "写文档", "/work/docs", "idle", json!([]), json!([])),
    );
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Jiajia, true);
    say(&bridge, "me", "/会话").await;
    say(&bridge, "me", "/进入 11111111").await;

    // 队列含：失效卡片、全局提醒、其他会话提醒、当前会话提醒。
    bridge.enqueue("已处理卡片", Some(999), None);
    bridge.enqueue("全局提醒", None, None);
    bridge.enqueue("文档跑完了", None, Some(T2));
    bridge.enqueue("登录跑完了", None, Some(T1));
    assert!(
        bridge
            .status_text("me")
            .await
            .contains("还有 1 条推送没送达")
    );

    // 发送失败时全部保留（不删任何条目）。
    fixture.gateway.fail.store(true, Ordering::SeqCst);
    bridge.flush_pending("me").await;
    assert_eq!(bridge.state().pending.len(), 4, "补发失败时全部保留");
    assert!(
        bridge
            .status_text("me")
            .await
            .contains("还有 1 条推送没送达")
    );

    // 发送恢复：专注中只补发 T1，只删 T1 和已失效卡片，保留全局与 T2。
    fixture.gateway.fail.store(false, Ordering::SeqCst);
    let before = fixture.gateway.texts().len();
    bridge.flush_pending("me").await;
    assert_eq!(fixture.gateway.texts()[before], "你不在时：\n\n登录跑完了");
    let remaining: Vec<String> = bridge
        .state()
        .pending
        .iter()
        .map(|entry| entry.text.clone())
        .collect();
    assert_eq!(remaining, ["全局提醒", "文档跑完了"]);
    assert!(!bridge.status_text("me").await.contains("没送达"));

    // 退出专注后未专注状态：可补发数为 2（全部存着的有效条目）；补发失败仍全部保留。
    say(&bridge, "me", "/退出").await;
    assert!(
        bridge
            .status_text("me")
            .await
            .contains("还有 2 条推送没送达")
    );
    fixture.gateway.fail.store(true, Ordering::SeqCst);
    bridge.flush_pending("me").await;
    assert_eq!(
        bridge.state().pending.len(),
        2,
        "未专注补发失败同样全部保留"
    );

    // 恢复后补发全部，且属于 T2 的条目能看出是哪个会话。
    fixture.gateway.fail.store(false, Ordering::SeqCst);
    bridge.flush_pending("me").await;
    let backfill = fixture.last_text();
    assert_eq!(
        backfill,
        "你不在时：\n\n全局提醒\n\n会话「写文档」\n文档跑完了"
    );
    assert!(bridge.state().pending.is_empty());
}

#[tokio::test]
async fn switch_race_leaves_no_ghost_card_and_bare_digit_never_approves_unseen_card() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    fixture.sessions.add(
        T2,
        "写文档",
        &cwd,
        "空闲",
        view(T2, "写文档", &cwd, "idle", json!([]), json!([])),
    );
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Jiajia, true);
    bridge.forward_once().await;
    say(&bridge, "me", "/进入 11111111").await;

    // 场景 1：poll_focus 登记专注卡片后，deliver 前已切到 T2：不发送，但审批还在等，留作 unseen，退出时要能列出来。
    let request = command_request(json!(11), json!(["accept", "decline"]));
    let (card_text, card_no) = {
        let mut inner = bridge.inner();
        let res = super::focus::register_focus_card(&mut inner.state, T1, "重构登录", &request);
        inner.card_prompt = true;
        res
    };
    say(&bridge, "me", "/切换 22222222").await;
    assert!(!bridge.inner().card_prompt, "切换专注必须清零 card_prompt");
    let before = fixture.gateway.texts().len();
    bridge
        .deliver_focus(Kind::Card, card_text, card_no, T1)
        .await;
    assert_eq!(
        fixture.gateway.texts().len(),
        before,
        "已切换会话，不再发送旧会话卡片"
    );
    assert!(
        bridge.state().cards.iter().all(|card| card.unseen),
        "没发出去的卡片只能带编号批准"
    );
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert!(
        fixture.sessions.lock().responded.is_empty(),
        "光秃秃的 1 不能批准没见过的卡片"
    );

    // 场景 2：未专注时登记了 T2 的加加卡片，但 deliver 前已专注 T1：不发、保留为 unseen，退出后光秃秃的 1 不会批。
    say(&bridge, "me", "/退出").await;
    assert!(
        fixture.last_text().contains("仍有 1 个审批在等待")
            && fixture.last_text().contains("重构登录"),
        "{}",
        fixture.last_text()
    );
    bridge.inner().state.cards.clear();
    let msg_id = fixture.jiajia.push_card(
        T2,
        "写文档",
        command_request(json!(12), json!(["accept", "decline"])),
    );
    let msg = fixture
        .jiajia
        .changed_since(0)
        .into_iter()
        .find(|m| m.id == msg_id)
        .unwrap();
    let (text, card_id) = register_card(&mut bridge.inner().state, &msg).unwrap();
    say(&bridge, "me", "/进入 11111111").await;
    let before = fixture.gateway.texts().len();
    bridge.deliver(Kind::Card, text, card_id, None).await;
    assert_eq!(
        fixture.gateway.texts().len(),
        before,
        "已进入专注，不再发送加加卡片"
    );
    assert_eq!(bridge.state().cards.len(), 1);
    assert!(bridge.state().cards[0].unseen);
    say(&bridge, "me", "/退出").await;
    assert!(!bridge.inner().card_prompt, "退出专注必须清零 card_prompt");
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert!(
        fixture.jiajia.lock().responded.is_empty(),
        "光秃秃的 1 不能批准没见过的卡片"
    );
    assert_eq!(say(&bridge, "me", "1 #1").await, Inbound::Handled);
    assert_eq!(
        fixture.jiajia.lock().responded,
        [(T2.to_string(), json!(12), json!({ "decision": "accept" }))]
    );
    assert!(
        !bridge.inner().card_prompt,
        "处理完卡片必须清零 card_prompt"
    );

    // 场景 3：未专注时带 thread 的推送（如后续直连跟随 direct_watch）不被 matches_push 一律丢弃。
    let before = fixture.gateway.texts().len();
    bridge
        .deliver(Kind::Reply, "直连跟随回复".into(), None, Some(T2))
        .await;
    assert_eq!(fixture.gateway.texts().len(), before + 1);
    assert_eq!(fixture.last_text(), "直连跟随回复");
}

#[tokio::test]
async fn take_focus_request_aborts_when_user_manually_focuses_during_async_wait() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    fixture.sessions.add(
        T2,
        "写文档",
        &cwd,
        "空闲",
        view(T2, "写文档", &cwd, "idle", json!([]), json!([])),
    );
    let bridge = Arc::new(fixture.bridge());
    say(&bridge, "me", "先打个招呼").await;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    {
        let mut state = fixture.sessions.lock();
        state.view_started = Some(started_tx);
        state.view_resume = Some(resume_rx);
    }
    fixture.jiajia.lock().focus_request = Some(crate::remote_control::jiajia::FocusRequest {
        thread_id: T2.into(),
        title: "写文档".into(),
        at: now_ms(),
    });
    let task = {
        let bridge = bridge.clone();
        tokio::spawn(async move { bridge.take_focus_request().await })
    };
    started_rx.await.unwrap();
    // 异步等待期间，用户手动专注了 T1。
    say(&bridge, "me", "/进入 11111111").await;
    let texts_after_manual = fixture.gateway.texts().len();
    let _ = resume_tx.send(());
    task.await.unwrap();
    assert_eq!(
        bridge.state().focus["me"].thread_id,
        T1,
        "不覆盖用户手动专注的会话"
    );
    assert_eq!(
        fixture.gateway.texts().len(),
        texts_after_manual,
        "放弃且不发切换通知"
    );
}

#[tokio::test]
async fn poll_focus_ignores_null_error_message() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "/进入 11111111").await;
    let turns = json!([
        turn("t-old", "completed", json!([agent("登录页改好了")])),
        { "turnId": "t-ok", "status": "completed", "error": { "message": null }, "items": [agent("正常完成")] }
    ]);
    fixture
        .sessions
        .set_view(T1, view(T1, "重构登录", &cwd, "idle", turns, json!([])));
    bridge.poll_focus(true).await;
    assert_eq!(
        fixture.last_text(),
        "正常完成",
        "error.message 为 null 不算失败轮次"
    );
}

#[tokio::test]
async fn integration_direct_watch_delivers_desktop_input_reply_approval_once_and_queues_on_failure()
{
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    fixture.sessions.add(
        T2,
        "写文档",
        &cwd,
        "空闲",
        view(T2, "写文档", &cwd, "idle", json!([]), json!([])),
    );
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Direct, true);
    bridge.forward_once().await;
    say(&bridge, "me", "/直连").await;

    // 另一会话先有一张待审批卡片 #1，直连跟随下未屏蔽其他会话，编号与 others 应计入全部可见卡片。
    fixture.jiajia.push_card(
        T2,
        "写文档",
        command_request(json!(40), json!(["accept", "decline"])),
    );
    bridge.forward_once().await;
    assert_eq!(bridge.state().cards.len(), 1);
    assert_eq!(bridge.state().cards[0].no, 1);

    bridge.watch_direct("me", T1).await;
    let request = command_request(json!(41), json!(["accept", "decline"]));
    let turns = json!([
        turn(
            "t-old",
            "completed",
            json!([{ "type": "userMessage", "text": "重构登录" }, agent("登录页改好了")])
        ),
        turn(
            "t-live",
            "inProgress",
            json!([{ "type": "userMessage", "text": "电脑端直连输入" }])
        )
    ]);
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "active",
            turns,
            json!([request.clone()]),
        ),
    );
    // 加加聊天记录同时出现同一条 T1 审批请求：forward_once 必须跳过，由 poll_focus 只发一次。
    fixture.jiajia.push_card(T1, "重构登录", request.clone());

    let before = fixture.gateway.texts().len();
    bridge.forward_once().await;
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    let delivered = &fixture.gateway.texts()[before..];
    assert_eq!(
        delivered.len(),
        2,
        "应仅送达电脑端输入和审批卡各一次：{delivered:?}"
    );
    assert_eq!(delivered[0], "电脑端：电脑端直连输入");
    assert!(
        delivered[1].contains("#2") && delivered[1].contains("同时还有 1 张待处理"),
        "{}",
        delivered[1]
    );
    assert_eq!(bridge.state().cards.len(), 2, "同一审批请求不得重复登记");

    // 可用编号 #2 批准直连跟随会话的审批。
    assert_eq!(say(&bridge, "me", "1 #2").await, Inbound::Handled);
    assert_eq!(
        fixture.sessions.lock().responded,
        [(T1.to_string(), json!(41), json!({ "decision": "accept" }))]
    );
    assert!(
        fixture.last_text().contains("#2"),
        "{}",
        fixture.last_text()
    );

    // 发送失败时 AI 回复入队并带会话 ID，网络恢复后下次消息能补发一次。
    fixture.gateway.fail.store(true, Ordering::SeqCst);
    let done_turns = json!([
        turn(
            "t-old",
            "completed",
            json!([{ "type": "userMessage", "text": "重构登录" }, agent("登录页改好了")])
        ),
        turn(
            "t-live",
            "completed",
            json!([{ "type": "userMessage", "text": "电脑端直连输入" }, agent("直连跟随AI回复")])
        )
    ]);
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "idle", done_turns, json!([])),
    );
    bridge.poll_focus(true).await;
    assert_eq!(bridge.state().pending.len(), 1);
    assert_eq!(bridge.state().pending[0].thread_id.as_deref(), Some(T1));

    fixture.gateway.fail.store(false, Ordering::SeqCst);
    let before = fixture.gateway.texts().len();
    say(&bridge, "me", "/状态").await;
    let after = &fixture.gateway.texts()[before..];
    assert!(
        after[0].contains("你不在时：") && after[0].contains("直连跟随AI回复"),
        "{after:?}"
    );
    assert!(bridge.state().pending.is_empty());
}

#[tokio::test]
async fn integration_switching_from_direct_watch_to_another_focus_stops_old_watch_and_keeps_approvals()
 {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    fixture.sessions.add(
        T2,
        "写文档",
        &cwd,
        "空闲",
        view(T2, "写文档", &cwd, "idle", json!([]), json!([])),
    );
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Direct, true);
    bridge.forward_once().await;
    say(&bridge, "me", "/直连").await;
    bridge.watch_direct("me", T1).await;
    assert!(bridge.state().direct_watch.contains_key("me"));

    // 切到 T2 专注：停止 T1 直连跟随并清零 card_prompt。
    say(&bridge, "me", "/进入 22222222").await;
    assert!(bridge.state().direct_watch.is_empty());
    assert_eq!(bridge.state().focus["me"].thread_id, T2);
    assert!(!bridge.inner().card_prompt);

    // 旧直连会话 T1 产生新消息与回复，以及加加产生普通通知和 T1 审批卡：专注 T2 期间一律不推送。
    let t1_turns = json!([
        turn(
            "t-old",
            "completed",
            json!([{ "type": "userMessage", "text": "重构登录" }, agent("登录页改好了")])
        ),
        turn(
            "t-after",
            "completed",
            json!([{ "type": "userMessage", "text": "旧直连电脑输入" }, agent("旧直连回复")])
        )
    ]);
    fixture
        .sessions
        .set_view(T1, view(T1, "重构登录", &cwd, "idle", t1_turns, json!([])));
    fixture.jiajia.push("notice", "旧会话普通提醒", None, None);
    fixture.jiajia.push_card(
        T1,
        "重构登录",
        command_request(json!(51), json!(["accept", "decline"])),
    );

    let before = fixture.gateway.texts().len();
    bridge.poll_focus(true).await;
    bridge.forward_once().await;
    assert_eq!(
        fixture.gateway.texts().len(),
        before,
        "切到 T2 专注后旧直连会话与全局普通消息不得推送"
    );
    assert_eq!(bridge.state().cards.len(), 1);
    assert!(bridge.state().cards[0].unseen);

    // 退出专注后不重放普通消息，列出等待的审批；光秃秃的 1 不批准，带编号可批准。
    let before = fixture.gateway.texts().len();
    say(&bridge, "me", "/退出").await;
    bridge.forward_once().await;
    let exit_texts = &fixture.gateway.texts()[before..];
    assert_eq!(
        exit_texts.len(),
        1,
        "退出后不应重放普通消息：{exit_texts:?}"
    );
    assert!(
        exit_texts[0].contains("仍有 1 个审批在等待")
            && exit_texts[0].contains("#1")
            && exit_texts[0].contains("重构登录"),
        "{}",
        exit_texts[0]
    );
    assert!(!exit_texts[0].contains("旧会话普通提醒") && !exit_texts[0].contains("旧直连回复"));

    assert_eq!(
        say(&bridge, "me", "1").await,
        Inbound::Direct,
        "未见过的卡片不能被光秃秃的数字批准"
    );
    assert!(fixture.jiajia.lock().responded.is_empty());
    assert_eq!(say(&bridge, "me", "1 #1").await, Inbound::Handled);
    assert_eq!(
        fixture.jiajia.lock().responded,
        [(T1.to_string(), json!(51), json!({ "decision": "accept" }))]
    );
}

/// 专注 A 时 B 的审批静默登记；直接切到 B 后必须发出来，且能用光秃秃的数字批准。
#[tokio::test]
async fn integration_approval_registered_silently_is_shown_after_switching_to_its_session() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let request = command_request(json!(61), json!(["accept", "decline"]));
    fixture.sessions.add(
        T2,
        "写文档",
        &cwd,
        "等审批",
        view(
            T2,
            "写文档",
            &cwd,
            "active",
            json!([]),
            json!([request.clone()]),
        ),
    );
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Jiajia, true);
    bridge.forward_once().await;
    say(&bridge, "me", "/进入 11111111").await;
    fixture.jiajia.push_card(T2, "写文档", request);
    bridge.forward_once().await;
    assert!(bridge.state().cards[0].unseen);

    say(&bridge, "me", "/切换 22222222").await;
    let before = fixture.gateway.texts().len();
    bridge.poll_focus(true).await;
    bridge.poll_focus(true).await;
    let shown = fixture.gateway.texts()[before..].to_vec();
    assert_eq!(shown.len(), 1, "审批只发一次：{shown:?}");
    assert!(
        shown[0].contains("写文档") && shown[0].contains("回复 1 同意"),
        "{}",
        shown[0]
    );
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert_eq!(
        fixture.sessions.lock().responded,
        [(T2.to_string(), json!(61), json!({ "decision": "accept" }))]
    );
    assert!(
        fixture.sessions.sent().is_empty(),
        "数字不能当成普通消息发给会话"
    );
}

/// 加加已报审批、poll_focus 还没看到时本人就退出：审批不能丢，退出时照样列出。
#[tokio::test]
async fn integration_exit_before_poll_still_lists_the_current_session_approval() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Jiajia, true);
    bridge.forward_once().await;
    say(&bridge, "me", "/进入 11111111").await;
    fixture.jiajia.push_card(
        T1,
        "重构登录",
        command_request(json!(62), json!(["accept", "decline"])),
    );
    let before = fixture.gateway.texts().len();
    bridge.forward_once().await;
    assert_eq!(fixture.gateway.texts().len(), before);
    say(&bridge, "me", "/退出").await;
    assert!(
        fixture.last_text().contains("仍有 1 个审批在等待"),
        "{}",
        fixture.last_text()
    );
    say(&bridge, "me", "1 #1").await;
    assert_eq!(fixture.jiajia.lock().responded.len(), 1);
}

#[tokio::test]
async fn integration_bare_new_clears_direct_watch_and_stops_old_session_pushes() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Direct, true);
    say(&bridge, "me", "/直连").await;
    bridge.sync_direct_thread(&BTreeMap::from([("me".into(), T1.into())]));
    bridge.watch_direct("me", T1).await;
    bridge.inner().card_prompt = true;
    assert!(bridge.state().direct_watch.contains_key("me"));
    assert!(bridge.direct_options_for(T1).is_some());

    // 裸 /new 清掉 direct_watch、card_prompt，并返回 Inbound::NewDirect；调用方移除直连绑定后再同步。
    assert_eq!(say(&bridge, "me", "/new").await, Inbound::NewDirect);
    assert!(bridge.state().direct_watch.is_empty());
    assert!(!bridge.inner().card_prompt);
    bridge.sync_direct_thread(&BTreeMap::new());
    assert!(bridge.direct_options_for(T1).is_none());

    let t1_turns = json!([
        turn(
            "t-old",
            "completed",
            json!([{ "type": "userMessage", "text": "重构登录" }, agent("登录页改好了")])
        ),
        turn(
            "t-new",
            "completed",
            json!([{ "type": "userMessage", "text": "电脑端输入" }, agent("旧直连会话回复")])
        )
    ]);
    fixture
        .sessions
        .set_view(T1, view(T1, "重构登录", &cwd, "idle", t1_turns, json!([])));
    let before = fixture.gateway.texts().len();
    bridge.poll_focus(true).await;
    assert_eq!(
        fixture.gateway.texts().len(),
        before,
        "裸 /new 后旧直连会话不得继续推送"
    );
}

#[tokio::test]
async fn integration_forward_occupied_suppresses_self_echo_delivers_inflight_reply_and_blocks_wider_sandbox()
 {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let account = uuid::Uuid::new_v4().to_string();
    let bridge = fixture
        .bridge_with(Some("me"), PeerMode::Direct, true)
        .with_model_defaults(&account, "", "");
    say(&bridge, "me", "/直连").await;
    let config = crate::connect::WeixinConnectConfig {
        sandbox: "workspace-write".into(),
        ..Default::default()
    };
    let msg = message("me", "微信发出的任务", "ctx-me");

    // 1. 桌面沙箱更宽或无法识别时，不静默转交，回复说明原因和替代做法。
    for controls in [json!({"sandbox": "danger-full-access"}), json!({})] {
        let mut v = fixture.sessions.thread_view(T1).await.unwrap().unwrap();
        v["controls"] = controls;
        fixture.sessions.set_view(T1, v);
        assert!(
            !bridge
                .forward_occupied(&msg, "微信发出的任务", T1, &config)
                .await
                .unwrap()
        );
        assert!(bridge.focus_of("me").is_none());
        assert!(fixture.sessions.sent().is_empty());
        let reply = fixture.last_text();
        assert!(
            reply.contains("沙箱权限") && reply.contains("/进入 11111111"),
            "{reply}"
        );
    }

    // 2. 沙箱兼容时转交成功：清除旧 direct_watch，记住自己发送的 client_id 不回显，且不漏发送期间完成的回复。
    let mut v = fixture.sessions.thread_view(T1).await.unwrap().unwrap();
    v["controls"] = json!({"sandbox": "workspace-write"});
    fixture.sessions.set_view(T1, v);
    bridge.watch_direct("me", T1).await;
    assert!(bridge.state().direct_watch.contains_key("me"));

    let cwd_for_hook = cwd.clone();
    fixture.sessions.lock().on_send = Some(Box::new(move |views| {
        let turns = json!([
            turn(
                "t-old",
                "completed",
                json!([{ "type": "userMessage", "text": "重构登录" }, agent("登录页改好了")])
            ),
            turn(
                "t-during",
                "completed",
                json!([agent("发送期间完成的回复")])
            )
        ]);
        views.insert(
            T1.into(),
            view(T1, "重构登录", &cwd_for_hook, "idle", turns, json!([])),
        );
    }));
    assert!(
        bridge
            .forward_occupied(&msg, "微信发出的任务", T1, &config)
            .await
            .unwrap()
    );
    assert!(
        bridge.state().direct_watch.is_empty(),
        "转交专注后不得残留同会话 direct_watch"
    );
    assert_eq!(bridge.state().focus["me"].thread_id, T1);

    let client_id = fixture.sessions.lock().last_client_id.clone();
    assert!(!client_id.is_empty());
    let turns_with_echo = json!([
        turn(
            "t-old",
            "completed",
            json!([{ "type": "userMessage", "text": "重构登录" }, agent("登录页改好了")])
        ),
        turn(
            "t-during",
            "completed",
            json!([agent("发送期间完成的回复")])
        ),
        turn(
            "t-self",
            "inProgress",
            json!([{ "type": "userMessage", "text": "微信发出的任务", "clientUserMessageId": client_id }])
        )
    ]);
    fixture.sessions.set_view(
        T1,
        view(T1, "重构登录", &cwd, "active", turns_with_echo, json!([])),
    );

    let before = fixture.gateway.texts().len();
    bridge.poll_focus(true).await;
    assert_eq!(
        &fixture.gateway.texts()[before..],
        ["发送期间完成的回复"],
        "自己发的消息不得回显，发送期间完成的回复不能漏"
    );
}

#[tokio::test]
async fn integration_direct_watch_model_override_applies_to_desktop_and_uses_desktop_channel() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let account = uuid::Uuid::new_v4().to_string();
    let bridge = fixture
        .bridge_with(Some("me"), PeerMode::Direct, false)
        .with_model_defaults(&account, "", "");
    bridge.set_test_catalog(json!({
        "models": ["provider/old", "provider/new"],
        "modelMetadata": {
            "provider/old": {"supportedReasoningEfforts": ["low", "medium"]},
            "provider/new": {"supportedReasoningEfforts": ["low", "high"]}
        }
    }));
    let mut v = fixture.sessions.thread_view(T1).await.unwrap().unwrap();
    v["desktopManaged"] = json!(true);
    v["controls"] = json!({"model": "provider/old", "effort": "low", "sandbox": "workspace-write"});
    fixture.sessions.set_view(T1, v);

    say(&bridge, "me", "/直连").await;
    bridge.watch_direct("me", T1).await;

    // 在直连跟随中用 /model 改过设置。
    say(&bridge, "me", "/model provider/new high").await;
    assert!(
        fixture.last_text().contains("直连设置已更新"),
        "{}",
        fixture.last_text()
    );

    let store = crate::connect::controls::SessionOptionsStore::for_peer(&account, "me");
    let config = crate::connect::WeixinConnectConfig {
        sandbox: "workspace-write".into(),
        ..Default::default()
    };
    let next = message("me", "带着新模型继续", "ctx-me");

    // 写入桌面失败时应退回原直连路径，不走桌面通道。
    fixture.sessions.lock().update_model_failed = true;
    assert!(
        !bridge
            .continue_direct(&next, "带着新模型继续", &config, store.clone())
            .await
    );
    assert!(fixture.sessions.sent().is_empty());
    fixture.sessions.lock().update_model_failed = false;

    // 写入桌面成功后，下一条消息带着新设置走桌面通道。
    assert!(
        bridge
            .continue_direct(&next, "带着新模型继续", &config, store)
            .await
    );
    assert_eq!(
        fixture.sessions.lock().views[T1]["controls"],
        json!({"model": "provider/new", "effort": "high", "sandbox": "workspace-write"})
    );
    assert_eq!(
        fixture.sessions.sent(),
        [(T1.into(), "带着新模型继续".into(), 0)]
    );
}

#[tokio::test]
async fn reused_card_number_never_marks_an_undelivered_approval_as_seen() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "/进入 11111111").await;
    let with_request = |id: i64| {
        view(
            T1,
            "重构登录",
            &cwd,
            "active",
            json!([]),
            json!([command_request(json!(id), json!(["accept", "decline"]))]),
        )
    };

    // 审批 A 发送失败入队，编号 #1；桌面处理掉后，审批 B 复用 #1，也没发成功。
    fixture.gateway.fail.store(true, Ordering::SeqCst);
    fixture.sessions.set_view(T1, with_request(101));
    bridge.poll_focus(true).await;
    fixture.sessions.set_view(T1, with_request(102));
    bridge.poll_focus(true).await;
    let state = bridge.state();
    assert_eq!(
        state
            .cards
            .iter()
            .map(|card| (card.no, card.request_id.clone(), card.unseen))
            .collect::<Vec<_>>(),
        [(1, json!(102), true)]
    );
    assert_eq!(state.pending.len(), 2);
    {
        let inner = bridge.inner();
        assert!(
            inner.is_stale_pending(&inner.state.pending[0]),
            "已处理的审批不再补发"
        );
        assert!(!inner.is_stale_pending(&inner.state.pending[1]));
    }
    // 只有旧条目时，补发不得把新审批当成发过。
    bridge.inner().state.pending.pop_back();
    fixture.gateway.fail.store(false, Ordering::SeqCst);
    let before = fixture.gateway.texts().len();
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert!(
        fixture.gateway.texts()[before..]
            .iter()
            .all(|text| !text.starts_with("你不在时")),
        "{:?}",
        fixture.gateway.texts()
    );
    assert!(bridge.state().cards[0].unseen);
    assert!(
        fixture.sessions.lock().responded.is_empty(),
        "没见过的审批不能被光秃秃的数字批准"
    );
}

#[tokio::test]
async fn service_switching_mid_poll_queues_messages_instead_of_losing_them() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "/进入 11111111").await;
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "active",
            json!([turn(
                "t-new",
                "completed",
                json!([{"type":"userMessage","text":"电脑端问"}, agent("最终回复")])
            )]),
            json!([command_request(json!(7), json!(["accept", "decline"]))]),
        ),
    );
    let before = fixture.gateway.texts().len();
    fixture.sessions.lock().checks_before_busy = Some(2);
    bridge.poll_focus(true).await;
    assert_eq!(fixture.gateway.texts().len(), before);
    fixture.sessions.lock().busy = false;
    bridge.poll_focus(true).await;
    say(&bridge, "me", "继续").await;
    let sent = fixture.gateway.texts()[before..].join("\n");
    for text in ["电脑端：电脑端问", "最终回复", "等你审批"] {
        assert_eq!(sent.matches(text).count(), 1, "{text}: {sent}");
    }
    assert!(bridge.state().pending.is_empty());
    assert!(!bridge.state().cards[0].unseen);
}

#[tokio::test]
async fn settling_direct_watch_forwards_unpolled_desktop_reply_before_direct_takes_over() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Direct, false);
    say(&bridge, "me", "你好").await;
    bridge.watch_direct("me", T1).await;
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "idle",
            json!([turn("t-new", "completed", json!([agent("电脑端刚跑完")]))]),
            json!([]),
        ),
    );
    bridge.settle_direct_watch("me").await;
    assert!(bridge.state().direct_watch.is_empty());
    assert_eq!(fixture.last_text(), "电脑端刚跑完");
    bridge.watch_direct("me", T1).await;
    let before = fixture.gateway.texts().len();
    bridge.poll_focus(true).await;
    assert_eq!(fixture.gateway.texts().len(), before);
}

#[tokio::test]
async fn focus_card_resolved_on_desktop_after_exit_is_cleared() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    bridge.forward_once().await;
    say(&bridge, "me", "/进入 11111111").await;
    let request = command_request(json!(7), json!(["accept", "decline"]));
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "active",
            json!([]),
            json!([request.clone()]),
        ),
    );
    bridge.poll_focus(true).await;
    let id = fixture.jiajia.push_card(T1, "重构登录", request);
    bridge.forward_once().await;
    say(&bridge, "me", "/退出").await;
    assert_eq!(bridge.state().cards.len(), 1);
    assert_eq!(bridge.state().cards[0].message_id, 0);
    fixture.jiajia.resolve_elsewhere(id);
    bridge.forward_once().await;
    assert!(bridge.state().cards.is_empty());
}

#[tokio::test]
async fn backlog_keeps_each_entry_in_one_message_and_last_reply_disables_bare_approval() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "/进入 11111111").await;
    fixture.gateway.fail.store(true, Ordering::SeqCst);
    fixture.sessions.set_view(
        T1,
        view(
            T1,
            "重构登录",
            &cwd,
            "active",
            json!([]),
            json!([command_request(json!(7), json!(["accept", "decline"]))]),
        ),
    );
    bridge.poll_focus(true).await;
    bridge
        .deliver_focus(
            Kind::Reply,
            "长".repeat(crate::connect::weixin::MAX_REPLY_CHARS * 2),
            None,
            T1,
        )
        .await;
    say(&bridge, "me", "/退出").await;
    {
        let inner = bridge.inner();
        assert!(inner.state.pending.len() >= 4);
        for entry in &inner.state.pending {
            let text = inner.format_pending_entry(false, entry);
            assert!(
                BACKLOG_HEADER.chars().count() + text.chars().count()
                    <= crate::connect::weixin::MAX_REPLY_CHARS
            );
        }
    }
    fixture.gateway.fail.store(false, Ordering::SeqCst);
    bridge.flush_pending("me").await;
    assert!(bridge.state().pending.is_empty());
    assert!(
        !bridge.inner().card_prompt,
        "最后看到的是普通回复，光秃秃的数字不再指前面的卡片"
    );
}

#[tokio::test]
async fn focus_model_switch_keeps_a_supported_effort_for_the_shared_direct_settings() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let bridge = fixture
        .bridge()
        .with_model_defaults("", "m-astra", "persistent");
    let catalog = json!({
        "models": ["m-astra", "m-no-default"],
        "modelMetadata": {
            "m-astra": {"defaultReasoningEffort": "high", "supportedReasoningEfforts": ["low", "high", "persistent"]},
            "m-no-default": {"supportedReasoningEfforts": ["low", "high"]}
        }
    });
    let mut current = fixture.sessions.thread_view(T1).await.unwrap().unwrap();
    current["controls"] = json!({"model": "m-astra", "effort": "persistent"});
    fixture.sessions.set_view(T1, current);
    say(&bridge, "me", "/进入 11111111").await;
    let store = crate::connect::controls::SessionOptionsStore::test_store(
        fixture.dir.path().join("options.json"),
        "me",
    );
    bridge.inner().direct_thread = Some((T1.into(), store.clone()));
    let focus = bridge.focus_of("me").unwrap();
    bridge
        .change_model(Some(&focus), "model", "m-no-default", &catalog)
        .await
        .unwrap();
    let saved = store.load().unwrap();
    assert_eq!(
        (saved.model.as_str(), saved.reasoning_effort.as_str()),
        ("m-no-default", "low")
    );
}

#[test]
fn state_files_from_older_versions_still_load() {
    let state: BridgeState = serde_json::from_value(json!({
        "pending": [{ "at": 1, "text": "旧提醒" }, { "at": 2, "text": "旧卡片", "threadId": T1, "cardNo": 1 }],
        "cards": [{ "no": 1, "messageId": 5, "threadId": T1, "title": "重构登录", "requestId": 7, "options": [] }],
        "focus": { "me": { "threadId": T1, "title": "重构登录", "cwd": "/work", "since": 1 } }
    })).unwrap();
    assert!(!state.cards[0].unseen);
    assert!(state.direct_watch.is_empty());
    assert!(
        state.pending[1].is_card(&state.cards[0]),
        "旧条目没有请求 id，退回按编号认"
    );
}

#[tokio::test]
async fn direct_message_is_not_sent_when_desktop_widens_its_sandbox_before_delivery() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let account = uuid::Uuid::new_v4().to_string();
    let bridge = fixture
        .bridge_with(Some("me"), PeerMode::Direct, false)
        .with_model_defaults(&account, "", "");
    bridge.set_test_catalog(json!({ "models": ["provider/old", "provider/new"] }));
    let mut current = fixture.sessions.thread_view(T1).await.unwrap().unwrap();
    current["desktopManaged"] = json!(true);
    current["controls"] = json!({"model": "provider/old", "sandbox": "read-only"});
    fixture.sessions.set_view(T1, current.clone());
    say(&bridge, "me", "/直连").await;
    bridge.watch_direct("me", T1).await;
    let store = crate::connect::controls::SessionOptionsStore::for_peer(&account, "me");
    store
        .save(crate::connect::controls::SessionOptions {
            model: "provider/new".into(),
            ..Default::default()
        })
        .unwrap();
    fixture.sessions.lock().widen_on_update = Some("danger-full-access");
    let config = crate::connect::WeixinConnectConfig {
        sandbox: "read-only".into(),
        ..Default::default()
    };
    let msg = message("me", "继续", "ctx-me");

    assert!(bridge.continue_direct(&msg, "继续", &config, store).await);
    assert!(fixture.sessions.sent().is_empty());
    assert!(
        fixture.last_text().contains("没发给「重构登录」"),
        "{}",
        fixture.last_text()
    );

    fixture.sessions.set_view(T1, current);
    assert!(
        !bridge
            .forward_occupied(&msg, "继续", T1, &config)
            .await
            .unwrap()
    );
    assert!(fixture.sessions.sent().is_empty());
    assert!(bridge.focus_of("me").is_none());
}
