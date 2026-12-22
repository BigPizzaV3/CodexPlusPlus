//! 微信专注模式：假的远程控制会话（[`MockSessions`]）+ 假的加加 + 假微信网关，不碰真实微信和侧车。

use std::path::Path;

use super::*;
use crate::connect::jiajia_bridge::focus::{LIST_TTL_MS, SessionPort, ThreadSummary, pick_project, session_line, turn_report};
use crate::remote_control::uploads::{Attachment, AttachmentKind};
use crate::remote_control::{WEIXIN_FOCUS_BUSY, WEIXIN_FOCUS_DISABLED};

const T1: &str = "11111111-aaaa-4000-8000-000000000001";
const T2: &str = "22222222-bbbb-4000-8000-000000000002";

// ---------- 假的远程控制会话 ----------

#[derive(Default)]
struct SessionsState {
    off: bool,
    busy: bool,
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
        sessions.threads.insert(0, ThreadSummary { id: id.into(), title: title.into(), cwd: cwd.into(), state: state.into(), updated_at: now_ms() / 1000 - 180 });
        sessions.views.insert(id.into(), view);
    }

    fn set_view(&self, id: &str, view: Value) {
        self.lock().views.insert(id.into(), view);
    }

    /// 会话被删了。
    fn remove(&self, id: &str) {
        let mut sessions = self.lock();
        sessions.views.remove(id);
        sessions.threads.retain(|thread| thread.id != id);
    }

    fn sent(&self) -> Vec<(String, String, usize)> {
        self.lock().sent.iter().map(|(id, text, attachments)| (id.clone(), text.clone(), attachments.len())).collect()
    }
}

#[async_trait]
impl SessionPort for MockSessions {
    fn check_access(&self) -> anyhow::Result<()> {
        let state = self.lock();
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

    async fn send(&self, thread_id: &str, text: &str, attachments: &[Attachment]) -> anyhow::Result<bool> {
        let mut sessions = self.lock();
        if !sessions.views.contains_key(thread_id) {
            anyhow::bail!("找不到这个会话");
        }
        sessions.sent.push((thread_id.into(), text.into(), attachments.to_vec()));
        Ok(false)
    }

    async fn create_thread(&self, cwd: Option<&str>, project: Option<&Value>, title: &str) -> anyhow::Result<String> {
        let cwd = cwd.unwrap_or_default();
        let id = {
            let mut state = self.lock();
            let id = format!("c0ffee{:02x}-0000-4000-8000-000000000000", state.created.len());
            state.created.push((cwd.into(), title.into()));
            state.created_projects.push(project.map(|project| project["id"].as_str().unwrap().to_string()));
            id
        };
        self.add(&id, title, cwd, "空闲", view(&id, title, cwd, "idle", json!([]), json!([])));
        Ok(id)
    }

    async fn respond(&self, thread_id: &str, request_id: &Value, body: &Value) -> anyhow::Result<bool> {
        let mut sessions = self.lock();
        let key = request_id.to_string();
        if !sessions.views.get(thread_id).is_some_and(|view| {
            events::snapshot(view).requests.iter().any(|(id, _)| id == &key)
        }) {
            return Ok(false);
        }
        sessions.responded.push((thread_id.into(), request_id.clone(), body.clone()));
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
    fn add_login_thread(&self) -> String {
        let cwd = self.dir.path().join("CodexPlusPlus");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd = cwd.display().to_string();
        let turns = json!([turn("t-old", "completed", json!([{ "type": "userMessage", "text": "重构登录" }, agent("登录页改好了")]))]);
        self.sessions.add(T1, "重构登录", &cwd, "空闲", view(T1, "重构登录", &cwd, "idle", turns, json!([])));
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
    assert_eq!(parse_command("／进入3"), Some(Command::Focus("3".into())), "中文命令带数字可以不加空格");
    assert_eq!(parse_command("/FOCUS 1a2b3c4d"), Some(Command::Focus("1a2b3c4d".into())));
    assert_eq!(parse_command("/进入"), Some(Command::Focus(String::new())));
    assert_eq!(parse_command("/切换 2"), Some(Command::Switch("2".into())));
    assert_eq!(parse_command("/switch 2"), Some(Command::Switch("2".into())));
    assert_eq!(parse_command("/新会话 CodexPlusPlus 修登录"), Some(Command::NewSession("CodexPlusPlus 修登录".into())));
    assert_eq!(parse_command("/new Fix Login"), Some(Command::NewSession("Fix Login".into())), "参数保留大小写");
    assert_eq!(parse_command("/退出"), Some(Command::Exit));
    assert_eq!(parse_command("/Exit"), Some(Command::Exit));
    for text in ["/会话 列表", "/会话列表", "/退出 了", "/newfoo", "/进入abc", "/exit now", "进入 1", "/sessions2"] {
        assert_eq!(parse_command(text), None, "{text}");
    }
}

#[test]
fn session_lines_turn_reports_and_project_picking() {
    let thread = ThreadSummary { id: T1.into(), title: "重构登录".into(), cwd: "/work/CodexPlusPlus".into(), state: "运行中".into(), updated_at: 1000 };
    assert_eq!(session_line(1, &thread, 1000 + 180, false), "1. 重构登录 · CodexPlusPlus · 运行中 · 3 分钟前");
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
    assert_eq!(turn_report(&done).unwrap(), "改完了，测试都过了\n\n（本轮执行了 1 条命令，改了 2 个文件）");
    let failed = json!({ "turnId": "c", "status": "failed", "error": { "message": "上游 502" }, "items": [] });
    assert_eq!(turn_report(&failed).unwrap(), "（这一轮出错了：上游 502）");
    assert_eq!(turn_report(&turn("d", "interrupted", json!([agent("做到一半")]))).unwrap(), "做到一半\n\n（这一轮被停止了）");
    assert_eq!(turn_report(&turn("e", "completed", json!([]))), None);

    let dir = tempfile::tempdir().unwrap();
    let threads = vec![ThreadSummary { cwd: "/work/CodexPlusPlus".into(), ..thread.clone() }];
    assert_eq!(pick_project(&threads, "codexplusplus 修一下登录页"), Some(("/work/CodexPlusPlus".into(), "修一下登录页".into())));
    assert_eq!(pick_project(&threads, "修一下 CodexPlusPlus 登录页"), None, "第一个词对不上项目：整句都是任务");
    assert_eq!(pick_project(&threads, "CodexPlusPlus"), Some(("/work/CodexPlusPlus".into(), String::new())));
    let absolute = format!("{} 跑测试", dir.path().display());
    assert_eq!(pick_project(&[], &absolute), Some((dir.path().display().to_string(), "跑测试".into())));
}

// ---------- 列表、进入、切换、退出 ----------

#[tokio::test]
async fn sessions_are_listed_with_numbers_that_expire() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    assert_eq!(say(&bridge, "me", "/进入 1").await, Inbound::Handled);
    assert!(fixture.last_text().contains("先发 /会话"), "还没列过就让先列");

    for index in 0..12 {
        let id = format!("{index:08x}-0000-4000-8000-000000000000");
        fixture.sessions.add(&id, &format!("活 {index}"), "/work/proj", "空闲", view(&id, &format!("活 {index}"), "/work/proj", "idle", json!([]), json!([])));
    }
    fixture.add_login_thread();
    fixture.sessions.lock().threads[0].state = "运行中".into();
    assert_eq!(say(&bridge, "me", "/会话").await, Inbound::Handled);
    let text = fixture.last_text();
    let lines: Vec<&str> = text.lines().filter(|line| line.chars().next().is_some_and(|c| c.is_ascii_digit())).collect();
    assert_eq!(lines.len(), 10, "最多 10 条：{text}");
    assert_eq!(lines[0], "1. 重构登录 · CodexPlusPlus · 运行中 · 3 分钟前");
    assert!(text.ends_with("回复 /进入 编号"), "{text}");
    assert!(fixture.jiajia.sent().is_empty(), "命令不发给加加");
    assert_eq!(fixture.bridge().state().session_lists["me"].threads[1].title, "活 11", "编号对应的列表落盘");

    // 列表外的编号、过期的列表都给明确提示。
    say(&bridge, "me", "/进入 11").await;
    assert!(fixture.last_text().contains("列表里没有第 11 个（共 10 个）"));
    bridge.inner().state.session_lists.get_mut("me").unwrap().at -= LIST_TTL_MS + 1;
    say(&bridge, "me", "/进入 1").await;
    assert!(fixture.last_text().contains("会话列表已经过期了，重新发 /会话"));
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
    fixture.sessions.add(T2, "写文档", "/work/docs", "空闲", view(T2, "写文档", "/work/docs", "idle", json!([]), json!([])));
    let bridge = fixture.bridge();

    // 会话 ID 前 8 位也能进入；附上它最近一条回复。
    assert_eq!(say(&bridge, "me", "/进入 11111111").await, Inbound::Handled);
    let text = fixture.last_text();
    assert!(text.starts_with("已进入「重构登录」，之后的消息直接发给它；/退出 回到加加"), "{text}");
    assert!(text.contains("上次 Codex 说：登录页改好了"), "{text}");
    let focus = fixture.bridge().state().focus["me"].clone();
    assert_eq!((focus.thread_id.as_str(), focus.seen_turns.clone()), (T1, vec!["t-old".to_string()]), "专注状态落盘，进入前的轮次记为已看过");

    // 专注中：消息直接发给会话，不给加加也不走直连；/reset 仍交给直连。
    assert_eq!(say(&bridge, "me", "再加个测试").await, Inbound::Handled);
    assert_eq!(fixture.sessions.sent(), [(T1.to_string(), "再加个测试".to_string(), 0)]);
    assert!(fixture.jiajia.sent().is_empty());
    assert_eq!(say(&bridge, "me", "/reset").await, Inbound::Direct);

    // 重启后还在专注。
    let restarted = fixture.bridge();
    assert_eq!(say(&restarted, "me", "接着来").await, Inbound::Handled);
    assert_eq!(fixture.sessions.sent().last().unwrap().0, T1);

    say(&restarted, "me", "/会话").await;
    assert!(fixture.last_text().contains("1. 写文档"), "新加的会话排最前");
    assert!(fixture.last_text().contains("「重构登录」 · CodexPlusPlus · 空闲 · 3 分钟前（当前专注会话）"));
    say(&restarted, "me", "/切换 1").await;
    assert!(fixture.last_text().starts_with("已切换到「写文档」"), "{}", fixture.last_text());
    say(&restarted, "me", "改一下 README").await;
    assert_eq!(fixture.sessions.sent().last().unwrap(), &(T2.to_string(), "改一下 README".to_string(), 0));

    say(&restarted, "me", "/退出").await;
    assert_eq!(fixture.last_text(), "已退出「写文档」，回到加加。");
    assert!(restarted.state().focus.is_empty());
    assert_eq!(say(&restarted, "me", "现在给加加").await, Inbound::Handled);
    assert_eq!(fixture.jiajia.sent().len(), 1);
    say(&restarted, "me", "/exit").await;
    assert!(fixture.last_text().contains("现在没有专注的会话"));

    // 原来是直连的：退出后回到直连。
    let direct = Fixture::new().await;
    direct.add_login_thread();
    let bridge = direct.bridge_with(Some("me"), PeerMode::Direct, false);
    say(&bridge, "me", "/focus 11111111").await;
    assert!(direct.last_text().contains("/退出 回到直连"));
    assert_eq!(say(&bridge, "me", "跑测试").await, Inbound::Handled);
    say(&bridge, "me", "/退出").await;
    assert_eq!(direct.last_text(), "已退出「重构登录」，回到直连。");
    assert_eq!(say(&bridge, "me", "跑测试").await, Inbound::Direct);
}

#[tokio::test]
async fn clearing_configured_work_dir_does_not_reuse_the_directory_from_startup() {
    let fixture = Fixture::new().await;
    let bridge = fixture.bridge();
    fixture.settings.set_defaults(crate::connect::SessionDefaults {
        model: String::new(),
        reasoning_effort: String::new(),
        project_id: String::new(),
        work_dir: String::new(),
        sandbox: "read-only".into(),
        default_mode: "jiajia".into(),
        push_to_weixin: false,
    });

    say(&bridge, "me", "/new").await;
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
    assert!(text.starts_with("已在 CodexPlusPlus 新开「修一下登录页」并发出任务，之后的消息直接发给它"), "{text}");
    let created = fixture.sessions.lock().created.clone();
    assert_eq!(created, [(cwd.clone(), "修一下登录页".to_string())]);
    let new_id = bridge.state().focus["me"].thread_id.clone();
    assert_eq!(fixture.sessions.sent(), [(new_id.clone(), "修一下登录页".to_string(), 0)]);
    assert_eq!(fixture.sessions.lock().created_projects, [None]);

    // 不写项目：不继承上一个会话的目录。
    say(&bridge, "me", "/new 再写个测试").await;
    assert_eq!(fixture.sessions.lock().created.last().unwrap(), &(fixture.dir.path().display().to_string(), "再写个测试".to_string()));

    // 没用过项目：退回微信连接配置的工作目录。
    let fresh = Fixture::new().await;
    let bridge = fresh.bridge();
    say(&bridge, "me", "/新会话 随便干点啥").await;
    assert_eq!(fresh.sessions.lock().created, [(fresh.dir.path().display().to_string(), "随便干点啥".to_string())]);
    assert!(fresh.last_text().contains("新开「随便干点啥」"));
}

#[tokio::test]
async fn new_session_assigns_the_selected_native_project_even_without_a_configured_directory() {
    let fixture = Fixture::new().await;
    let cwd = fixture.dir.path().display().to_string();
    fixture.sessions.lock().projects.push(json!({
        "id": "project-id", "name": "Codex Test", "roots": [{"path": ""}, {"path": "  "}, {"path": cwd}],
    }));
    fixture.settings.set_defaults(crate::connect::SessionDefaults {
        model: String::new(), reasoning_effort: String::new(), project_id: "project-id".into(),
        work_dir: String::new(), sandbox: "read-only".into(), default_mode: "jiajia".into(), push_to_weixin: false,
    });
    let bridge = fixture.bridge();

    say(&bridge, "me", "/new").await;
    assert!(fixture.last_text().contains("在 Codex Test 新开空白会话"));
    say(&bridge, "me", "/new codex test").await;
    assert!(fixture.last_text().contains("在 Codex Test 新开空白会话"));
    assert!(fixture.sessions.sent().is_empty());
    say(&bridge, "me", "/new Codex Test 修登录").await;
    assert_eq!(fixture.sessions.sent(), [(bridge.state().focus["me"].thread_id.clone(), "修登录".into(), 0)]);
    let state = fixture.sessions.lock();
    assert_eq!(state.created_projects, vec![Some("project-id".into()); 3]);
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
async fn bare_new_switches_focus_to_a_fresh_chat_without_sending_a_turn() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    fixture.settings.set_defaults(crate::connect::SessionDefaults {
        model: String::new(), reasoning_effort: String::new(), project_id: String::new(),
        work_dir: String::new(), sandbox: "read-only".into(), default_mode: "jiajia".into(), push_to_weixin: false,
    });
    let bridge = fixture.bridge();
    say(&bridge, "me", "/focus 11111111").await;

    assert_eq!(say(&bridge, "me", "/new").await, Inbound::Handled);
    assert!(fixture.last_text().contains("新开空白会话"));
    let new_id = bridge.state().focus["me"].thread_id.clone();
    assert_ne!(new_id, T1);
    assert_eq!(fixture.sessions.lock().created, [(String::new(), "微信新会话".to_string())]);
    assert_eq!(fixture.sessions.lock().created_projects, [None]);
    assert!(fixture.sessions.thread_view(T1).await.unwrap().is_some());
    assert!(fixture.sessions.sent().is_empty());
    assert!(fixture.jiajia.sent().is_empty());

    say(&bridge, "me", "这是一条新消息").await;
    assert_eq!(fixture.sessions.sent(), [(new_id, "这是一条新消息".to_string(), 0)]);
}

#[tokio::test]
async fn help_is_handled_locally_and_lists_commands_available_to_the_sender() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "/进入 11111111").await;

    assert_eq!(say(&bridge, "me", " ／HELP ").await, Inbound::Handled);
    let help = fixture.last_text();
    for command in ["/help", "/status", "/direct", "/reset", "/reset-session",
        "/reset-attachments", "/jiajia", "/sessions", "/focus", "/switch", "/new", "/exit"] {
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
    assert!(fixture.last_text().contains("\n当前专注会话：无\n"), "{}", fixture.last_text());
    say(&bridge, "me", "/进入 11111111").await;
    say(&bridge, "me", "/状态").await;
    let text = fixture.last_text();
    assert!(text.contains("当前专注会话：「重构登录」\n会话状态：空闲"), "{text}");
    assert!(text.contains("/会话"), "命令列表带上专注命令：{text}");
    say(&bridge, "friend", "/状态").await;
    assert!(!fixture.last_text().contains("专注"), "非本人不显示专注");
}

// ---------- 转发回复与审批 ----------

#[tokio::test]
async fn only_replies_that_finish_after_entering_are_forwarded_once() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    let running = json!([
        turn("t-old", "completed", json!([agent("登录页改好了")])),
        turn("t-run", "inProgress", json!([agent("正在改")]))
    ]);
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "active", running, json!([])));
    say(&bridge, "me", "/进入 11111111").await;
    assert!(fixture.last_text().contains("它正在跑"), "{}", fixture.last_text());
    let before = fixture.gateway.texts().len();
    bridge.poll_focus(true).await;
    assert_eq!(fixture.gateway.texts().len(), before, "旧回复不重发，跑着的这一轮还没结束");

    let finished = json!([
        turn("t-old", "completed", json!([agent("登录页改好了")])),
        turn("t-run", "completed", json!([
            { "type": "commandExecution", "command": "cargo test", "status": "completed" },
            { "type": "fileChange", "status": "completed", "changes": [{ "path": "a.rs" }, { "path": "b.rs" }] },
            agent("改完了")
        ]))
    ]);
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "idle", finished.clone(), json!([])));
    bridge.poll_focus(true).await;
    assert_eq!(fixture.last_text(), "改完了\n\n（本轮执行了 1 条命令，改了 2 个文件）");
    assert_eq!(fixture.gateway.tokens.lock().unwrap().last().unwrap(), "ctx-me", "用本人最近的 token");
    let count = fixture.gateway.texts().len();
    bridge.poll_focus(true).await;
    fixture.bridge().poll_focus(true).await;
    assert_eq!(fixture.gateway.texts().len(), count, "同一轮不重复转发，重启也不重发");

    // 在桌面上开的新一轮（出错了）也转过来。
    let mut turns = finished.as_array().unwrap().clone();
    turns.push(json!({ "turnId": "t-3", "status": "failed", "error": { "message": "上游 502" }, "items": [] }));
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "idle", json!(turns), json!([])));
    bridge.poll_focus(true).await;
    assert_eq!(fixture.last_text(), "会话「重构登录」\n（这一轮出错了：上游 502）");

    // 退出后不再转。
    say(&bridge, "me", "/退出").await;
    turns.push(turn("t-4", "completed", json!([agent("又一条")])));
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "idle", json!(turns), json!([])));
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
    fixture.jiajia.push("event", "「上下文长度问题」出错了", None, None);
    fixture.jiajia.push("bot", "「上下文长度问题」这轮报了 503", None, None);
    fixture.jiajia.push("notice", "「部署」跑完了", None, None);
    let kept_card = fixture.jiajia.push_card(T2, "部署", command_request(json!(3), json!(["accept", "decline"])));
    let resolved_card = fixture.jiajia.push_card(T2, "已处理任务", command_request(json!(4), json!(["accept", "decline"])));
    // 当前专注会话自己的卡片由 poll_focus 管，forward_once 跳过且不登记。
    fixture.jiajia.push_card(T1, "重构登录", command_request(json!(9), json!(["accept", "decline"])));
    bridge.forward_once().await;
    assert_eq!(fixture.gateway.texts().len(), before, "专注期间不打扰");
    assert_eq!(bridge.state().cards.len(), 2, "只登记其他会话的审批，跳过当前专注会话");
    assert!(bridge.state().cards.iter().all(|card| card.thread_id == T2 && card.unseen));
    fixture.jiajia.resolve_elsewhere(resolved_card);
    bridge.forward_once().await;
    assert_eq!(bridge.state().cards.len(), 1, "专注期间在别处处理掉的卡片照常清理");
    assert_eq!(bridge.state().cards[0].message_id, kept_card);
    fixture.jiajia.lock().focus_request = Some(crate::remote_control::jiajia::FocusRequest { thread_id: T2.into(), title: "部署".into(), at: now_ms() });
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
    assert!(!status.contains("部署"), "专注期间 /状态 隐藏其他会话审批：{status}");
    assert!(!status.contains("没送达"), "本会话已补发完，不把其他会话算进可补发数：{status}");
    assert_eq!(bridge.state().pending.len(), 2, "队列里全局和其他会话条目不丢");
    say(&bridge, "me", "/退出").await;
    let exit_reply = fixture.last_text();
    assert!(exit_reply.contains("#1") && exit_reply.contains("部署") && exit_reply.contains("1 #1"), "退出时列出仍在等待的审批：{exit_reply}");
    assert!(!exit_reply.contains("已处理任务"), "已处理的审批不列出：{exit_reply}");
    let before = fixture.gateway.texts().len();
    bridge.forward_once().await;
    assert_eq!(fixture.gateway.texts().len(), before, "普通事件和提醒不重放");
    // 没见过的审批不能用光秃秃的数字批准，必须带编号。
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert!(fixture.jiajia.lock().responded.is_empty(), "光秃秃的 1 不批准没见过的卡片");
    assert_eq!(fixture.jiajia.sent().last().unwrap().0, "1");
    // 退出后发消息，之前队列里保留的全局和其他会话条目一起补发，且其他会话带会话标识。
    let backfill = fixture.gateway.texts().last().cloned().unwrap_or_default();
    assert!(backfill.contains("旧的全局提醒") && backfill.contains("会话「部署」\n其他会话"), "{backfill}");
    assert!(bridge.state().pending.is_empty());
    // 用带编号的回复可以正常批准。
    assert_eq!(say(&bridge, "me", "1 #1").await, Inbound::Handled);
    assert_eq!(fixture.jiajia.lock().responded, [(T2.to_string(), json!(3), json!({ "decision": "accept" }))]);
    assert!(bridge.state().cards.is_empty());
    fixture.jiajia.push("event", "「上下文长度问题」出错了", None, None);
    fixture.jiajia.push("bot", "「上下文长度问题」这轮报了 503", None, None);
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
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "active", json!([]), json!(requests)));
    bridge.poll_focus(true).await;
    assert!(fixture.last_text().contains("#2"));
    say(&bridge, "me", "1 #2").await;
    assert_eq!(fixture.sessions.lock().responded, [(T1.to_string(), json!(2), json!({"decision":"accept"}))]);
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
    fixture.jiajia.push_card(T2, "部署", command_request(json!(3), json!(["accept", "decline"])));
    bridge.forward_once().await;
    assert!(fixture.last_text().starts_with("⚠️ #1 会话「部署」"));

    // 专注的会话等审批：专注这边发卡片，不带编号；加加那边贴的同一张不重复发。
    let request = command_request(json!(7), json!(["accept", "decline"]));
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "active", json!([]), json!([request.clone()])));
    say(&bridge, "me", "/进入 11111111").await;
    assert!(fixture.last_text().contains("它在等你处理"));
    say(&bridge, "me", "/状态").await;
    assert!(!fixture.last_text().contains("部署"));
    fixture.jiajia.push_card(T1, "重构登录", request.clone());
    let before = fixture.gateway.texts().len();
    bridge.forward_once().await;
    assert_eq!(fixture.gateway.texts().len(), before, "加加贴的专注会话卡片不发");
    bridge.poll_focus(true).await;
    let card = fixture.last_text();
    assert!(card.starts_with("⚠️ 会话「重构登录」等你审批：要运行命令 `cargo test`"), "{card}");
    assert!(!card.contains('#'), "专注会话的卡片不带编号：{card}");
    bridge.poll_focus(true).await;
    assert_eq!(fixture.gateway.texts().len(), before + 1, "同一个请求只发一次");

    // 还有别的卡片，光秃秃的数字也是答专注会话的。
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert_eq!(fixture.sessions.lock().responded, [(T1.to_string(), json!(7), json!({ "decision": "accept" }))]);
    assert!(fixture.jiajia.lock().responded.is_empty());
    assert_eq!(fixture.last_text(), "已回复「同意」：会话「重构登录」。");
    let cards = bridge.state().cards;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].thread_id, T2, "别的会话的卡片还在");
    assert!(fixture.sessions.sent().is_empty(), "审批不当消息发给会话");

    // 在桌面上处理掉的请求：微信里的卡片跟着拿掉。
    let request = command_request(json!(8), json!(["accept", "decline"]));
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "active", json!([]), json!([request])));
    bridge.poll_focus(true).await;
    assert_eq!(bridge.state().cards.len(), 2);
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "active", json!([]), json!([])));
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
        assert!(fixture.last_text().contains("专注模式只对扫码绑定的本人开放"), "{command}");
    }
    assert!(bridge.state().session_lists.is_empty());
    let unknown = fixture.bridge_with(None, PeerMode::Jiajia, false);
    say(&unknown, "me", "/会话").await;
    assert!(fixture.last_text().contains("重新扫码"));

    say(&bridge, "me", "/进入 11111111").await;
    let request = command_request(json!(7), json!(["accept", "decline"]));
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "active", json!([]), json!([request])));
    bridge.poll_focus(true).await;
    assert_eq!(bridge.state().cards.len(), 1);
    let approval = format!("1 #{}", bridge.state().cards[0].no);
    fixture.sessions.lock().off = true;
    for command in ["/会话", "/进入 11111111", "/切换 1", "/新会话 修 bug"] {
        say(&bridge, "me", command).await;
        assert!(fixture.last_text().contains("请先在 Codex++ 打开远程控制"), "{command}");
    }
    // 专注中远程控制关了：说明没发出去，不悄悄交给别人。
    assert_eq!(say(&bridge, "me", "继续").await, Inbound::Handled);
    assert!(fixture.last_text().contains("这条没发给「重构登录」") && fixture.last_text().contains("请先在 Codex++ 打开远程控制"));
    assert!(fixture.sessions.sent().is_empty() && fixture.jiajia.sent().is_empty());
    assert_eq!(say(&bridge, "me", &approval).await, Inbound::Handled);
    assert_eq!(fixture.last_text(), WEIXIN_FOCUS_DISABLED);
    assert!(fixture.sessions.lock().responded.is_empty() && fixture.jiajia.lock().responded.is_empty());
    assert_eq!(bridge.state().cards.len(), 1, "权限关闭不删除待处理卡片");
    say(&bridge, "me", "/状态").await;
    assert!(fixture.last_text().contains(&format!("当前专注会话：「重构登录」\n会话状态：{WEIXIN_FOCUS_DISABLED}")));
    bridge.poll_focus(true).await;
    assert!(bridge.state().focus.contains_key("me"), "远程控制没开不算会话没了");
    fixture.sessions.lock().off = false;
    assert_eq!(say(&bridge, "me", &approval).await, Inbound::Handled);
    assert_eq!(fixture.sessions.lock().responded.len(), 1);
    assert_eq!(say(&bridge, "me", "继续").await, Inbound::Handled);
    assert_eq!(fixture.sessions.sent(), [(T1.into(), "继续".into(), 0)]);
    fixture.sessions.lock().off = true;
    say(&bridge, "me", "/退出").await;
    assert!(fixture.last_text().starts_with("已退出「重构登录」"), "退出不需要远程控制");
}

#[tokio::test]
async fn focus_busy_asks_to_retry_without_rerouting_or_discarding_the_card() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "/进入 11111111").await;
    let request = command_request(json!(7), json!(["accept", "decline"]));
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "active", json!([]), json!([request])));
    bridge.poll_focus(true).await;
    let approval = format!("1 #{}", bridge.state().cards[0].no);

    fixture.sessions.lock().busy = true;
    assert_eq!(say(&bridge, "me", "继续").await, Inbound::Handled);
    let reply = fixture.last_text();
    assert!(reply.contains(WEIXIN_FOCUS_BUSY) && !reply.contains(WEIXIN_FOCUS_DISABLED), "{reply}");
    assert_eq!(say(&bridge, "me", &approval).await, Inbound::Handled);
    assert_eq!(fixture.last_text(), WEIXIN_FOCUS_BUSY);
    assert!(fixture.sessions.sent().is_empty() && fixture.jiajia.sent().is_empty());
    assert!(fixture.sessions.lock().responded.is_empty() && fixture.jiajia.lock().responded.is_empty());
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
    std::fs::write(Path::new(&cwd).join("apple.png"), b"\x89PNG\r\n\x1a\nfixture").unwrap();
    std::fs::write(Path::new(&cwd).join("result.txt"), b"completed").unwrap();
    let gateway = &fixture.gateway.server;
    Mock::given(method("POST"))
        .and(path("/ilink/bot/getuploadurl"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"upload_full_url": format!("{}/cdn/upload", gateway.uri())})))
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
async fn ask(fixture: &Fixture, bridge: &JiajiaBridge, text: &str, token: &str) -> (String, String) {
    bridge.handle_inbound(&message("me", text, token), text).await;
    let prompt = fixture.sessions.sent().last().unwrap().1.clone();
    let marker = prompt.lines().find_map(|line| line.strip_prefix("[微信专注回传 ").and_then(|rest| rest.strip_suffix(']'))).unwrap().to_string();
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
        .filter(|message: &Value| matches!(message["msg"]["item_list"][0]["type"].as_i64(), Some(2 | 4)))
        .collect()
}

/// 发到微信的文字（附件消息不算）。
fn texts_sent(fixture: &Fixture) -> Vec<String> {
    fixture.gateway.texts().into_iter().filter(|text| !text.is_empty()).collect()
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
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "idle", json!([unregistered_turn.clone()]), json!([])));
    bridge.poll_focus(true).await;
    assert!(attachments_sent(&fixture).await.is_empty());
    assert_eq!(fixture.last_text(), format!("成品已生成\n{NO_REGISTRATION}"));

    let focused_turn = turn(
        "t-weixin",
        "completed",
        json!([{"type": "userMessage", "text": prompt}, agent(&final_reply)]),
    );
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "idle", json!([unregistered_turn, focused_turn]), json!([])));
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
    assert!(texts_sent(&fixture).iter().all(|text| !text.contains("WEIXIN_ATTACHMENTS")));
}

#[tokio::test]
async fn declarations_are_stripped_even_when_the_registration_is_gone() {
    let (fixture, bridge, cwd) = export_setup(0).await;
    let (prompt, marker) = ask(&fixture, &bridge, "把图发我", "token-1").await;
    let image = json!([{"kind": "image", "path": "apple.png"}]);

    // 管理器重启：回传登记只在内存里，没了。回复只有声明一行时也不能退回去转发旁白。
    let restarted = fixture.bridge_with(Some("me"), PeerMode::Direct, false);
    say(&restarted, "me", "/状态").await; // 重启后先有一条消息，才有 context_token 可回
    let old = turn("t-old", "completed", json!([{ "type": "userMessage", "text": "重构登录" }, agent("登录页改好了")]));
    let declaration_only = turn(
        "t-1",
        "completed",
        json!([{"type": "userMessage", "text": prompt}, commentary("先看看目录"), agent("我先找找图在哪"), agent(&format!("`{marker} {image}`"))]),
    );
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "idle", json!([old.clone(), declaration_only.clone()]), json!([])));
    restarted.poll_focus(true).await;
    assert_eq!(fixture.last_text(), NO_REGISTRATION);

    // 再进入时附上的上一条回复也不带声明行（只有声明的那一轮跳过）。
    say(&restarted, "me", "/退出").await;
    say(&restarted, "me", "/进入 11111111").await;
    assert!(fixture.last_text().contains("上次 Codex 说：登录页改好了"), "{}", fixture.last_text());

    // /退出 清掉了进行中那一轮的登记：照样去掉声明行，说明附件没发。
    let (prompt, marker) = ask(&fixture, &restarted, "再发一次", "token-2").await;
    say(&restarted, "me", "/退出").await;
    say(&restarted, "me", "/进入 11111111").await;
    let after_exit = turn("t-2", "completed", json!([{"type": "userMessage", "text": prompt}, agent(&format!("做好了\n\n{marker} {image}\n"))]));
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "idle", json!([old, declaration_only, after_exit]), json!([])));
    restarted.poll_focus(true).await;
    assert_eq!(fixture.last_text(), format!("做好了\n{NO_REGISTRATION}"));

    let texts = texts_sent(&fixture);
    assert!(texts.iter().all(|text| !text.contains("WEIXIN_ATTACHMENTS") && !text.contains("先看看目录") && !text.contains("我先找找图在哪")), "{texts:?}");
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
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "idle", json!([finished]), json!([])));
    bridge.poll_focus(true).await;
    let messages = attachments_sent(&fixture).await;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["msg"]["item_list"][0]["type"], 2);
    assert_eq!(texts_sent(&fixture).len(), before, "没有文字可发：不拿旁白和前面的回复凑数");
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
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "idle", json!([finished]), json!([])));
    bridge.poll_focus(true).await;
    let messages = attachments_sent(&fixture).await;
    assert_eq!(messages.len(), 2, "两条声明合并，重复的图只发一次");
    assert_eq!(messages[0]["msg"]["item_list"][0]["type"], 2);
    assert_eq!(messages[1]["msg"]["item_list"][0]["type"], 4);
    assert!(messages.iter().all(|message| message["msg"]["context_token"] == "token-2"), "用最新一条微信消息的 token");
    assert_eq!(fixture.last_text(), "都好了");
    let logs = fixture.logs();
    let (_, detail) = logs.iter().find(|(event, _)| event == "weixin.jiajia_focus_export").expect("回传记日志");
    assert_eq!(detail, &json!({ "registrations": 2, "files": 2, "sent": 2, "problems": 0 }));
}

#[tokio::test]
async fn a_registration_only_matches_turns_of_its_own_session() {
    let (fixture, bridge, cwd) = export_setup(1).await;
    fixture.sessions.add(T2, "写文档", &cwd, "空闲", view(T2, "写文档", &cwd, "idle", json!([]), json!([])));
    let (prompt, marker) = ask(&fixture, &bridge, "把图发我", "token-1").await;
    let reply = format!("拿去\n{marker} {}", json!([{"kind": "image", "path": "apple.png"}]));
    let finished = |id: &str| turn(id, "completed", json!([{"type": "userMessage", "text": prompt}, agent(&reply)]));

    // 另一个会话里出现了同样的说明和声明（比如提示被复制过去）：不认。
    bridge.inner().state.focus.get_mut("me").unwrap().thread_id = T2.into();
    fixture.sessions.set_view(T2, view(T2, "写文档", &cwd, "idle", json!([finished("t-other")]), json!([])));
    bridge.poll_focus(true).await;
    assert!(attachments_sent(&fixture).await.is_empty());
    assert_eq!(fixture.last_text(), format!("拿去\n{NO_REGISTRATION}"));

    // 登记没被别的会话领走：回到原会话那一轮照常发。
    bridge.inner().state.focus.get_mut("me").unwrap().thread_id = T1.into();
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "idle", json!([finished("t-mine")]), json!([])));
    bridge.poll_focus(true).await;
    assert_eq!(attachments_sent(&fixture).await.len(), 1);
    assert_eq!(fixture.last_text(), "拿去");
}

#[tokio::test]
async fn bad_declarations_send_nothing_and_say_why() {
    let (fixture, bridge, cwd) = export_setup(0).await;
    let mut turns = Vec::new();
    let mut finish = |id: &str, status: &str, prompt: &str, reply: String| {
        turns.push(turn(id, status, json!([{"type": "userMessage", "text": prompt}, agent(&reply)])));
        fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "idle", Value::Array(turns.clone()), json!([])));
    };

    let (prompt, marker) = ask(&fixture, &bridge, "发图", "token-1").await;
    finish("t-1", "completed", &prompt, format!("坏了\n{marker} [not json]"));
    bridge.poll_focus(true).await;
    assert_eq!(fixture.last_text(), "坏了\n（附件回传失败：附件回传声明格式错误）");

    let (prompt, marker) = ask(&fixture, &bridge, "发一堆", "token-2").await;
    let many: Vec<Value> = (0..11).map(|index| json!({"kind": "file", "path": format!("f{index}.txt")})).collect();
    finish("t-2", "completed", &prompt, format!("太多了\n{marker} {}", Value::Array(many)));
    bridge.poll_focus(true).await;
    assert_eq!(fixture.last_text(), "太多了\n（附件回传失败：一次最多回传 10 个附件，这次声明了 11 个，都没有发送）");

    let (prompt, marker) = ask(&fixture, &bridge, "发个空的", "token-3").await;
    finish("t-3", "completed", &prompt, format!("空的\n{marker} []"));
    bridge.poll_focus(true).await;
    assert_eq!(fixture.last_text(), "空的\n（附件回传失败：声明里没有附件）");

    // 用了上一轮的旧标记。
    let (prompt, _) = ask(&fixture, &bridge, "再来", "token-4").await;
    finish("t-4", "completed", &prompt, format!("旧的\n{marker} {}", json!([{"kind": "image", "path": "apple.png"}])));
    bridge.poll_focus(true).await;
    assert_eq!(fixture.last_text(), "旧的\n（附件回传失败：声明的标记不属于这一轮，没有发送）");

    // 被停止的一轮：不发附件，声明行照样去掉。
    let (prompt, marker) = ask(&fixture, &bridge, "做一半", "token-5").await;
    finish("t-5", "interrupted", &prompt, format!("做到一半\n{marker} {}", json!([{"kind": "image", "path": "apple.png"}])));
    bridge.poll_focus(true).await;
    assert_eq!(fixture.last_text(), "做到一半\n\n（这一轮被停止了）");

    assert!(texts_sent(&fixture).iter().all(|text| !text.contains("WEIXIN_ATTACHMENTS")));
    assert!(attachments_sent(&fixture).await.is_empty());
}

#[tokio::test]
async fn status_tells_where_returned_files_go() {
    let (fixture, bridge, cwd) = export_setup(0).await;
    say(&bridge, "me", "/状态").await;
    let text = fixture.last_text();
    let workspace = Path::new(&cwd).canonicalize().unwrap();
    let line = format!("附件回传可用，要回传的文件放在 {}", workspace.display());
    assert!(text.lines().any(|l| l == line), "回传目录就是项目目录时不加说明：{text}");

    // 回传目录和会话的项目目录不是一个：点出来。
    let mut other = Fixture::new().await;
    other.add_login_thread();
    let outbox = other.dir.path().join("outbox");
    std::fs::create_dir(&outbox).unwrap();
    other.outbound = crate::connect::outbound::OutboundPolicy::new(true, "me", &outbox.display().to_string());
    let bridge = other.bridge();
    say(&bridge, "me", "/进入 11111111").await;
    say(&bridge, "me", "/状态").await;
    let text = other.last_text();
    assert!(text.contains(&format!("附件回传可用，要回传的文件放在 {}（不是这个会话的项目目录）", outbox.canonicalize().unwrap().display())), "{text}");

    // 没开回传：说为什么不可用。
    let off = Fixture::new().await;
    off.add_login_thread();
    let bridge = off.bridge();
    say(&bridge, "me", "/进入 11111111").await;
    say(&bridge, "me", "/状态").await;
    assert!(off.last_text().contains("附件回传不可用（微信附件回传未开启）"), "{}", off.last_text());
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
    assert_eq!(fixture.last_text(), "专注的会话「重构登录」已经不在了，已退出专注，回到加加。");
    assert!(restarted.state().focus.is_empty());
    let count = fixture.gateway.texts().len();
    restarted.poll_focus(true).await;
    assert_eq!(fixture.gateway.texts().len(), count, "只说一次");

    // 发消息时才发现没了：退出并说明这条没发出去。
    fixture.add_login_thread();
    say(&restarted, "me", "/进入 11111111").await;
    fixture.sessions.remove(T1);
    assert_eq!(say(&restarted, "me", "还在吗").await, Inbound::Handled);
    assert!(fixture.last_text().contains("「重构登录」已经不在了，已退出专注，回到加加。这条没发出去"), "{}", fixture.last_text());
    assert!(restarted.state().focus.is_empty());
}

// ---------- 附件 ----------

#[tokio::test]
async fn focus_forwards_weixin_images_and_reports_failed_downloads() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    Mock::given(method("GET")).and(path("/image")).respond_with(ResponseTemplate::new(200).set_body_bytes(b"\x89PNG\r\n\x1a\nfixture".to_vec())).mount(&fixture.gateway.server).await;
    let bridge = fixture.bridge();
    say(&bridge, "me", "/进入 11111111").await;

    let image = |url: String, text: Option<&str>| -> WeixinMessage {
        let mut items = vec![json!({ "type": 2, "image_item": { "url": url } })];
        if let Some(text) = text {
            items.insert(0, json!({ "type": 1, "text_item": { "text": text } }));
        }
        serde_json::from_value(json!({ "from_user_id": "me", "context_token": "ctx-me", "item_list": items })).unwrap()
    };
    let ok = image(format!("{}/image", fixture.gateway.server.uri()), Some("看看这个报错"));
    assert_eq!(bridge.handle_inbound(&ok, "看看这个报错").await, Inbound::Handled);
    let sent = fixture.sessions.lock().sent.clone();
    assert_eq!(sent.len(), 1);
    let (thread, text, attachments) = &sent[0];
    assert_eq!((thread.as_str(), text.as_str()), (T1, "看看这个报错"));
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].kind, AttachmentKind::Image);
    assert_eq!(std::fs::read(&attachments[0].path).unwrap(), b"\x89PNG\r\n\x1a\nfixture", "图片下载到会话目录交给会话");
    assert!(attachments[0].path.starts_with(fixture.dir.path().join("CodexPlusPlus").canonicalize().unwrap()));

    // 下载失败：不悄悄丢掉，说一声。
    let broken = image("http://127.0.0.1:1/x".into(), None);
    assert_eq!(bridge.handle_inbound(&broken, "").await, Inbound::Handled);
    assert!(fixture.last_text().starts_with("附件没收到，没发给「重构登录」"), "{}", fixture.last_text());
    assert_eq!(fixture.sessions.sent().len(), 1);
}

// ---------- 加加切进专注 ----------

#[tokio::test]
async fn jiajia_focus_request_switches_weixin_into_focus() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    let bridge = fixture.bridge();
    say(&bridge, "me", "帮我进入重构登录那个会话").await;
    fixture.jiajia.lock().focus_request = Some(crate::remote_control::jiajia::FocusRequest { thread_id: T1.into(), title: "重构登录".into(), at: now_ms() });
    bridge.take_focus_request().await;
    assert!(fixture.last_text().starts_with("已进入「重构登录」，之后的消息直接发给它；/退出 回到加加"), "{}", fixture.last_text());
    assert_eq!(bridge.state().focus["me"].thread_id, T1);
    assert_eq!(say(&bridge, "me", "继续改").await, Inbound::Handled);
    assert_eq!(fixture.sessions.sent(), [(T1.to_string(), "继续改".to_string(), 0)]);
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
    fixture.jiajia.push_card(T2, "部署", command_request(json!(3), json!(["accept", "decline"])));
    bridge.forward_once().await;
    fixture.sessions.remove(T1);
    bridge.poll_focus(true).await;
    let text = fixture.last_text();
    assert!(text.contains("已退出专注") && text.contains("#1") && text.contains("部署") && text.contains("1 #1"), "{text}");
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert!(fixture.jiajia.lock().responded.is_empty());
    assert_eq!(say(&bridge, "me", "1 #1").await, Inbound::Handled);
    assert_eq!(fixture.jiajia.lock().responded, [(T2.to_string(), json!(3), json!({ "decision": "accept" }))]);
}

#[tokio::test]
async fn pending_flush_preserves_other_sessions_and_failed_deliveries_and_matches_status_count() {
    let fixture = Fixture::new().await;
    fixture.add_login_thread();
    fixture.sessions.add(T2, "写文档", "/work/docs", "空闲", view(T2, "写文档", "/work/docs", "idle", json!([]), json!([])));
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Jiajia, true);
    say(&bridge, "me", "/会话").await;
    say(&bridge, "me", "/进入 11111111").await;

    // 队列含：失效卡片、全局提醒、其他会话提醒、当前会话提醒。
    bridge.enqueue("已处理卡片", Some(999), None);
    bridge.enqueue("全局提醒", None, None);
    bridge.enqueue("文档跑完了", None, Some(T2));
    bridge.enqueue("登录跑完了", None, Some(T1));
    assert!(bridge.status_text("me").await.contains("还有 1 条推送没送达"));

    // 发送失败时全部保留（不删任何条目）。
    fixture.gateway.fail.store(true, Ordering::SeqCst);
    bridge.flush_pending("me").await;
    assert_eq!(bridge.state().pending.len(), 4, "补发失败时全部保留");
    assert!(bridge.status_text("me").await.contains("还有 1 条推送没送达"));

    // 发送恢复：专注中只补发 T1，只删 T1 和已失效卡片，保留全局与 T2。
    fixture.gateway.fail.store(false, Ordering::SeqCst);
    let before = fixture.gateway.texts().len();
    bridge.flush_pending("me").await;
    assert_eq!(fixture.gateway.texts()[before], "你不在时：\n\n登录跑完了");
    let remaining: Vec<String> = bridge.state().pending.iter().map(|entry| entry.text.clone()).collect();
    assert_eq!(remaining, ["全局提醒", "文档跑完了"]);
    assert!(!bridge.status_text("me").await.contains("没送达"));

    // 退出专注后未专注状态：可补发数为 2（全部存着的有效条目）；补发失败仍全部保留。
    say(&bridge, "me", "/退出").await;
    assert!(bridge.status_text("me").await.contains("还有 2 条推送没送达"));
    fixture.gateway.fail.store(true, Ordering::SeqCst);
    bridge.flush_pending("me").await;
    assert_eq!(bridge.state().pending.len(), 2, "未专注补发失败同样全部保留");

    // 恢复后补发全部，且属于 T2 的条目能看出是哪个会话。
    fixture.gateway.fail.store(false, Ordering::SeqCst);
    bridge.flush_pending("me").await;
    let backfill = fixture.last_text();
    assert_eq!(backfill, "你不在时：\n\n全局提醒\n\n会话「写文档」\n文档跑完了");
    assert!(bridge.state().pending.is_empty());
}

#[tokio::test]
async fn switch_race_leaves_no_ghost_card_and_bare_digit_never_approves_unseen_card() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    fixture.sessions.add(T2, "写文档", &cwd, "空闲", view(T2, "写文档", &cwd, "idle", json!([]), json!([])));
    let bridge = fixture.bridge_with(Some("me"), PeerMode::Jiajia, true);
    bridge.forward_once().await;
    say(&bridge, "me", "/进入 11111111").await;

    // 场景 1：模拟 poll_focus 登记专注卡片后，deliver 前已切到 T2：不发送且撤掉幽灵卡片。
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
    bridge.deliver_focus(Kind::Card, card_text, card_no, T1).await;
    assert_eq!(fixture.gateway.texts().len(), before, "已切换会话，不再发送旧会话卡片");
    assert!(bridge.state().cards.is_empty(), "不留下没见过的专注幽灵卡片");

    // 场景 2：未专注时登记了 T2 的加加卡片，但 deliver 前已专注 T1：不发、保留为 unseen，退出后光秃秃的 1 不会批。
    say(&bridge, "me", "/退出").await;
    let msg_id = fixture.jiajia.push_card(T2, "写文档", command_request(json!(12), json!(["accept", "decline"])));
    let msg = fixture.jiajia.changed_since(0).into_iter().find(|m| m.id == msg_id).unwrap();
    let (text, card_id) = register_card(&mut bridge.inner().state, &msg).unwrap();
    say(&bridge, "me", "/进入 11111111").await;
    let before = fixture.gateway.texts().len();
    bridge.deliver(Kind::Card, text, card_id, None).await;
    assert_eq!(fixture.gateway.texts().len(), before, "已进入专注，不再发送加加卡片");
    assert_eq!(bridge.state().cards.len(), 1);
    assert!(bridge.state().cards[0].unseen);
    say(&bridge, "me", "/退出").await;
    assert!(!bridge.inner().card_prompt, "退出专注必须清零 card_prompt");
    assert_eq!(say(&bridge, "me", "1").await, Inbound::Handled);
    assert!(fixture.jiajia.lock().responded.is_empty(), "光秃秃的 1 不能批准没见过的卡片");
    assert_eq!(say(&bridge, "me", "1 #1").await, Inbound::Handled);
    assert_eq!(fixture.jiajia.lock().responded, [(T2.to_string(), json!(12), json!({ "decision": "accept" }))]);
    assert!(!bridge.inner().card_prompt, "处理完卡片必须清零 card_prompt");

    // 场景 3：未专注时带 thread 的推送（如后续直连跟随 direct_watch）不被 matches_push 一律丢弃。
    let before = fixture.gateway.texts().len();
    bridge.deliver(Kind::Reply, "直连跟随回复".into(), None, Some(T2)).await;
    assert_eq!(fixture.gateway.texts().len(), before + 1);
    assert_eq!(fixture.last_text(), "直连跟随回复");
}

#[tokio::test]
async fn take_focus_request_aborts_when_user_manually_focuses_during_async_wait() {
    let fixture = Fixture::new().await;
    let cwd = fixture.add_login_thread();
    fixture.sessions.add(T2, "写文档", &cwd, "空闲", view(T2, "写文档", &cwd, "idle", json!([]), json!([])));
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
    assert_eq!(bridge.state().focus["me"].thread_id, T1, "不覆盖用户手动专注的会话");
    assert_eq!(fixture.gateway.texts().len(), texts_after_manual, "放弃且不发切换通知");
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
    fixture.sessions.set_view(T1, view(T1, "重构登录", &cwd, "idle", turns, json!([])));
    bridge.poll_focus(true).await;
    assert_eq!(fixture.last_text(), "正常完成", "error.message 为 null 不算失败轮次");
}
