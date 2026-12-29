//! `agy acp` 进程：JSON-RPC（一行一条）收发，以及把调用方工具交给它的本机 MCP 端点。
//!
//! 登录归 `agy` 自己管（系统钥匙串或它自己的凭据文件），这里既不读也不存 Google 令牌。
//! 它跑在 Codex++ 状态目录下单独的数据目录里：不带用户平时用 `agy` 的会话、规则和 MCP 配置，
//! 并用它自己的权限规则关掉读写文件、终端和访问网页，模型只能用经 MCP 交过去的调用方工具。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use crate::gateway::subscriptions::editor_kit::{self, LineReader};
use crate::gateway::subscriptions::fail;

/// MCP 服务名：模型看到的工具名是 `mcp_codex_<工具名>`。
pub(super) const SERVER: &str = "codex";
/// 模型看到的工具名最长 64，去掉 `mcp_codex_` 前缀后剩下的。
const TOOL_NAME_MAX: usize = 54;
/// 1.5.26 起客户端给的 MCP 工具才能直接交给模型（`eagerMcpServers`）。
const MIN_VERSION: (u64, u64, u64) = (1, 5, 26);
/// `agy` 等一次 MCP 调用最多约 180 秒，之后它会当成失败继续往下说。赶在它之前结束这一轮，
/// 结果回来时用完整对话重开会话。
const CALL_WAIT: Duration = Duration::from_secs(170);
/// 数据目录里的会话和日志留多久。会话不跨进程恢复，留着只为排查问题。
const KEEP: Duration = Duration::from_secs(3 * 24 * 60 * 60);

pub(super) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// JSON-RPC 的错误答复。
#[derive(Debug, Clone)]
pub(super) struct RpcError {
    pub message: String,
}

type RpcResult = Result<Value, RpcError>;

/// 一个会话收到的东西。
pub(super) enum Event {
    /// `session/update` 的内容。
    Update(Value),
    /// 模型要调用一个工具（名字已换回调用方的），`reply` 等着结果。
    Call {
        name: String,
        arguments: Value,
        reply: oneshot::Sender<Vec<Value>>,
    },
    /// 这一轮结束。
    Done(RpcResult),
}

/// 交给模型的一个工具。
#[derive(Debug, Clone)]
pub(super) struct McpTool {
    /// 模型看到的名字。
    pub alias: String,
    pub name: String,
    pub description: String,
    pub schema: Value,
}

/// 工具名只能有字母、数字、`_`、`-`，太长的截短并带上摘要，免得重名。
pub(super) fn tool_alias(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if clean == name && clean.len() <= TOOL_NAME_MAX {
        return clean;
    }
    let digest = editor_kit::hex(&editor_kit::sha256(name.as_bytes())[..4]);
    format!("{}_{digest}", &clean[..clean.len().min(TOOL_NAME_MAX - 9)])
}

/// 一个 MCP 端点：路径里的口令 → 工具和会话。
struct Route {
    tools: Vec<McpTool>,
    events: mpsc::UnboundedSender<Event>,
    /// ACP 会话 id（`session/new` 返回之后才有）。
    session: OnceLock<String>,
}

#[derive(Default)]
struct Shared {
    waiters: Mutex<HashMap<u64, oneshot::Sender<RpcResult>>>,
    /// ACP 会话 id → 收件人。
    sessions: Mutex<HashMap<String, mpsc::UnboundedSender<Event>>>,
    routes: Mutex<HashMap<String, Arc<Route>>>,
    closed: AtomicBool,
}

impl Shared {
    /// 进程退出：所有等着的都收到失败。
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        locked(&self.waiters).clear();
        locked(&self.sessions).clear();
        locked(&self.routes).clear();
    }
}

/// 开着的一个会话；丢掉时停掉没说完的话并关闭。
pub(super) struct Opened {
    agent: Arc<Agent>,
    token: String,
    pub id: String,
    pub events: mpsc::UnboundedReceiver<Event>,
    sender: mpsc::UnboundedSender<Event>,
    /// `session/new` 的答复（模型列表、配置项）。
    pub info: Value,
}

impl Opened {
    pub fn alive(&self) -> bool {
        !self.agent.shared.closed.load(Ordering::SeqCst)
    }

    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    /// 发一轮对话；结果作为 [`Event::Done`] 排在这一轮的更新之后。
    pub fn prompt(&self, blocks: Vec<Value>) {
        let done = self.agent.request(
            "session/prompt",
            json!({ "sessionId": self.id, "prompt": blocks }),
        );
        let sender = self.sender.clone();
        tokio::spawn(async move {
            let result = done.await.unwrap_or_else(|_| Err(exited()));
            let _ = sender.send(Event::Done(result));
        });
    }

    pub async fn set_option(&self, option: &str, value: &str) -> anyhow::Result<RpcResult> {
        self.agent
            .call(
                "session/set_config_option",
                json!({ "sessionId": self.id, "configId": option, "value": value }),
                Duration::from_secs(30),
            )
            .await
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        locked(&self.agent.shared.sessions).remove(&self.id);
        locked(&self.agent.shared.routes).remove(&self.token);
        self.agent
            .notify("session/cancel", json!({ "sessionId": self.id }));
        drop(
            self.agent
                .request("session/close", json!({ "sessionId": self.id })),
        );
    }
}

fn exited() -> RpcError {
    RpcError {
        message: "agy 进程退出了".to_string(),
    }
}

pub(super) struct Agent {
    shared: Arc<Shared>,
    out: mpsc::UnboundedSender<String>,
    next: AtomicU64,
    /// 本机 MCP 端点的端口。
    port: u16,
    cwd: PathBuf,
    /// `agy` 的日志：限流时它自己反复重试、不告诉客户端，只能从日志看出来。
    pub log: PathBuf,
    /// 丢掉时结束进程。
    _child: Option<tokio::process::Child>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.shared.close();
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Agent {
    /// 启动本机的 `agy acp`。
    pub async fn start() -> anyhow::Result<Arc<Self>> {
        let program =
            crate::agent_collaboration::executor::find_antigravity().ok_or_else(|| {
                fail(
                    503,
                    "没有找到 Antigravity 命令行工具 agy，请先从 antigravity.google 安装并登录",
                )
            })?;
        let dir = crate::paths::default_app_state_dir().join("antigravity");
        prepare_dir(&dir)?;
        let cwd = dir.join("workspace");
        let log = dir.join("logs").join(format!(
            "acp-{}-{}.log",
            std::process::id(),
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        let mut command = tokio::process::Command::new(program);
        #[cfg(windows)]
        command.creation_flags(crate::windows_integration::CREATE_NO_WINDOW);
        command
            .arg("acp")
            .arg(flag("--gemini-dir", &dir))
            .arg(flag("--log-file", &log))
            .arg("--include-default-customizations=false")
            .arg("--disable-telemetry")
            .current_dir(&cwd)
            // 用订阅登录，不让环境里的 Key 顶替。
            .env_remove("GEMINI_API_KEY")
            .env_remove("GOOGLE_API_KEY")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        // agy 只认代理环境变量；没有时用系统代理。
        let env: HashMap<String, String> = std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        if !crate::proxy::has_proxy_environment(&env)
            && let Some(proxy) = crate::proxy::detect_system_proxy_for_relay_url(
                "https://daily-cloudcode-pa.googleapis.com/",
            )
        {
            command
                .env("HTTPS_PROXY", &proxy)
                .env("HTTP_PROXY", &proxy)
                .env("NO_PROXY", "localhost,127.0.0.1,::1");
        }
        let mut child = command
            .spawn()
            .map_err(|error| fail(503, format!("启动 agy 失败：{error}")))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(fail(503, "启动 agy 失败：没有标准输入输出"));
        };
        Self::connect(stdout, stdin, Some(child), cwd, log).await
    }

    /// 在一对读写端上握手（测试时接到假的 `agy`）。
    pub async fn connect<R, W>(
        mut reader: R,
        mut writer: W,
        child: Option<tokio::process::Child>,
        cwd: PathBuf,
        log: PathBuf,
    ) -> anyhow::Result<Arc<Self>>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let shared = Arc::new(Shared::default());
        let (out, mut lines) = mpsc::unbounded_channel::<String>();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();

        let write = tokio::spawn(async move {
            while let Some(line) = lines.recv().await {
                if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err()
                {
                    break;
                }
            }
        });
        let read = tokio::spawn({
            let shared = shared.clone();
            let out = out.clone();
            async move {
                let mut buffer = vec![0_u8; 64 * 1024];
                let mut split = LineReader::default();
                while let Ok(count) = reader.read(&mut buffer).await {
                    if count == 0 {
                        break;
                    }
                    let lines = match split.push(&buffer[..count]) {
                        Ok(lines) => lines,
                        Err(_) => break,
                    };
                    for line in lines {
                        if let Ok(message) = serde_json::from_str::<Value>(&line) {
                            receive(&shared, &out, message);
                        }
                    }
                }
                shared.close();
            }
        });
        let serve = tokio::spawn(serve_mcp(listener, shared.clone(), out.clone()));
        let agent = Arc::new(Self {
            shared,
            out,
            next: AtomicU64::new(1),
            port,
            cwd,
            log,
            _child: child,
            tasks: vec![write, read, serve],
        });
        let hello = agent
            .call(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientInfo": {
                        "name": "codex-plus-plus",
                        "title": "Codex++",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "clientCapabilities": {
                        "fs": { "readTextFile": false, "writeTextFile": false },
                        "terminal": false,
                    },
                }),
                Duration::from_secs(60),
            )
            .await?
            .map_err(|error| fail(502, format!("agy 握手失败：{}", error.message)))?;
        let version = hello
            .pointer("/agentInfo/version")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if parse_version(version).is_none_or(|version| version < MIN_VERSION) {
            return Err(fail(
                503,
                format!(
                    "agy 版本太旧（{}），需要 {}.{}.{} 以上，请运行 agy update",
                    if version.is_empty() {
                        "未知"
                    } else {
                        version
                    },
                    MIN_VERSION.0,
                    MIN_VERSION.1,
                    MIN_VERSION.2
                ),
            ));
        }
        Ok(agent)
    }

    pub fn alive(&self) -> bool {
        !self.shared.closed.load(Ordering::SeqCst)
    }

    fn send(&self, message: Value) {
        let _ = self.out.send(format!("{message}\n"));
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn request(&self, method: &str, params: Value) -> oneshot::Receiver<RpcResult> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (reply, wait) = oneshot::channel();
        // 先登记再看进程在不在：进程正好这时退出也不会留下永远等不到的请求。
        locked(&self.shared.waiters).insert(id, reply);
        if !self.alive() {
            locked(&self.shared.waiters).remove(&id);
            return wait;
        }
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        wait
    }

    /// 发请求等答复。外层失败是进程没了或超时，内层是 `agy` 回的错误。
    pub async fn call(
        &self,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> anyhow::Result<RpcResult> {
        match tokio::time::timeout(limit, self.request(method, params)).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(_)) => Err(fail(502, exited().message)),
            Err(_) => Err(fail(504, format!("agy 没有响应（{method}）"))),
        }
    }

    /// 让 `agy` 自己走一遍 Google 登录（它会打开浏览器）；已经登录时马上返回。
    pub async fn authenticate(&self) -> anyhow::Result<()> {
        self.call(
            "authenticate",
            json!({ "methodId": "oauth-personal" }),
            Duration::from_secs(10 * 60),
        )
        .await?
        .map(|_| ())
        .map_err(|error| fail(401, format!("Antigravity 登录没有完成：{}", error.message)))
    }

    /// 新开一个会话，把 `tools` 经 MCP 交给它。
    pub async fn open(
        self: &Arc<Self>,
        tools: Vec<McpTool>,
        instructions: &str,
    ) -> anyhow::Result<Opened> {
        let token = editor_kit::hex(&editor_kit::random_bytes(24));
        let (sender, events) = mpsc::unbounded_channel();
        let mut servers = Vec::new();
        if !tools.is_empty() {
            servers.push(json!({
                "type": "http",
                "name": SERVER,
                "url": format!("http://127.0.0.1:{}/mcp/{token}", self.port),
                "headers": [],
            }));
        }
        let route = Arc::new(Route {
            tools,
            events: sender.clone(),
            session: OnceLock::new(),
        });
        locked(&self.shared.routes).insert(token.clone(), route.clone());
        let reply = self
            .call(
                "session/new",
                json!({
                    "cwd": self.cwd,
                    "mcpServers": servers,
                    "_meta": { "antigravity": {
                        "systemPrompt": { "append": instructions },
                        "eagerMcpServers": [SERVER],
                    } },
                }),
                Duration::from_secs(60),
            )
            .await;
        let info = match reply {
            Ok(Ok(info)) => info,
            failed => {
                locked(&self.shared.routes).remove(&token);
                let error = failed?.err().unwrap_or_else(exited);
                if error.message.contains("Authentication required") {
                    return Err(fail(
                        401,
                        "agy 还没有登录 Google 账号：请在供应商页重新登录，或在终端运行 agy login",
                    ));
                }
                return Err(failure("新建会话失败", &error.message));
            }
        };
        let id = info
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let _ = route.session.set(id.clone());
        locked(&self.shared.sessions).insert(id.clone(), sender.clone());
        Ok(Opened {
            agent: self.clone(),
            token,
            id,
            events,
            sender,
            info,
        })
    }
}

/// `agy` 的错误文字 → 带状态码的失败。
pub(super) fn failure(context: &str, message: &str) -> anyhow::Error {
    let has = |needles: &[&str]| needles.iter().any(|needle| message.contains(needle));
    let status = if has(&[
        "RESOURCE_EXHAUSTED",
        "QUOTA_EXHAUSTED",
        "HTTP 429",
        "code 429",
    ]) {
        429
    } else if has(&[
        "Authentication required",
        "UNAUTHENTICATED",
        "HTTP 401",
        "code 401",
    ]) {
        401
    } else if has(&["PERMISSION_DENIED", "HTTP 403", "code 403"]) {
        403
    } else if has(&["INVALID_ARGUMENT", "HTTP 400", "code 400"]) {
        400
    } else {
        502
    };
    fail(status, format!("Antigravity {context}：{message}"))
}

fn flag(name: &str, path: &Path) -> std::ffi::OsString {
    let mut out = std::ffi::OsString::from(name);
    out.push("=");
    out.push(path);
    out
}

fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let mut parts = text.trim().trim_start_matches('v').splitn(3, '.');
    let mut next = || {
        let part = parts.next()?;
        let end = part
            .find(|ch: char| !ch.is_ascii_digit())
            .unwrap_or(part.len());
        part[..end].parse().ok()
    };
    Some((next()?, next()?, next()?))
}

/// 建好数据目录，写死权限规则，清掉过期的会话和日志。
fn prepare_dir(dir: &Path) -> anyhow::Result<()> {
    let app = dir.join("antigravity-cli");
    for path in [
        &app,
        &dir.join("config"),
        &dir.join("workspace"),
        &dir.join("logs"),
    ] {
        std::fs::create_dir_all(path)?;
    }
    // 命中 deny 时 agy 把错误交回给模型，模型接着用我们给的工具；
    // 靠拒绝权限请求来拦会直接结束这一轮，而且读工作目录里的文件根本不会问。
    let settings = json!({ "permissions": {
        "allow": [format!("mcp({SERVER}/*)")],
        "deny": ["command(*)", "unsandboxed(*)", "read_file(*)", "write_file(*)", "read_url(*)", "execute_url(*)"],
    } });
    std::fs::write(app.join("settings.json"), settings.to_string())?;
    std::fs::write(
        dir.join("config").join("config.json"),
        json!({ "plugins": { "swarm": { "enabled": false } } }).to_string(),
    )?;
    for folder in ["conversations", "brain", "implicit", "annotations", "log"] {
        prune(&app.join(folder));
    }
    prune(&dir.join("logs"));
    Ok(())
}

/// 删掉这个目录里过期的条目（只用于上面我们自己的数据目录）。
fn prune(dir: &Path) {
    let Some(limit) = SystemTime::now().checked_sub(KEEP) else {
        return;
    };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let (Ok(kind), Ok(meta)) = (entry.file_type(), entry.metadata()) else {
            continue;
        };
        if meta.modified().is_ok_and(|modified| modified < limit) {
            let _ = if kind.is_dir() {
                std::fs::remove_dir_all(entry.path())
            } else {
                std::fs::remove_file(entry.path())
            };
        }
    }
}

/// 处理 `agy` 发来的一条消息。
fn receive(shared: &Shared, out: &mpsc::UnboundedSender<String>, message: Value) {
    let method = message.get("method").and_then(Value::as_str);
    let session = message.pointer("/params/sessionId").and_then(Value::as_str);
    match (method, message.get("id")) {
        (Some("session/update"), None) => {
            if let (Some(session), Some(update)) = (session, message.pointer("/params/update"))
                && let Some(events) = locked(&shared.sessions).get(session)
            {
                let _ = events.send(Event::Update(update.clone()));
            }
        }
        (Some(_), None) => {}
        (Some(method), Some(id)) => {
            let reply = if method == "session/request_permission" {
                json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": decide(&message) } })
            } else {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "not supported" } })
            };
            let _ = out.send(format!("{reply}\n"));
        }
        (None, Some(id)) => {
            let Some(waiter) = id
                .as_u64()
                .and_then(|id| locked(&shared.waiters).remove(&id))
            else {
                return;
            };
            let _ = waiter.send(match message.get("error") {
                Some(error) => Err(RpcError {
                    message: error_text(error),
                }),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            });
        }
        (None, None) => {}
    }
}

fn error_text(error: &Value) -> String {
    let text = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("未知错误");
    match error.get("data") {
        None | Some(Value::Null) => text.to_string(),
        Some(Value::String(data)) => format!("{text}（{data}）"),
        Some(data) => format!("{text}（{data}）"),
    }
}

/// 权限请求：只放行调用方的工具（真正的审批在调用方那边），其余一律拒绝。
fn decide(message: &Value) -> Value {
    let ours = message
        .pointer("/params/toolCall/name")
        .and_then(Value::as_str)
        .is_some_and(|name| name.starts_with(&format!("mcp_{SERVER}_")));
    let wanted = if ours { "allow" } else { "reject" };
    message
        .pointer("/params/options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|option| {
            option
                .get("kind")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.starts_with(wanted))
        })
        .and_then(|option| option.get("optionId"))
        .map(|option| json!({ "outcome": "selected", "optionId": option }))
        .unwrap_or_else(|| json!({ "outcome": "cancelled" }))
}

/// 本机 MCP 端点（streamable HTTP，每个请求一个 JSON 答复）。路径里的随机口令就是凭证。
async fn serve_mcp(
    listener: tokio::net::TcpListener,
    shared: Arc<Shared>,
    out: mpsc::UnboundedSender<String>,
) {
    loop {
        let (mut stream, request) = match editor_kit::next_request(&listener).await {
            Ok(next) => next,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let route = request
            .path
            .strip_prefix("/mcp/")
            .and_then(|token| locked(&shared.routes).get(token).cloned());
        let out = out.clone();
        tokio::spawn(async move {
            let Some(route) = route else {
                return editor_kit::respond(&mut stream, "404 Not Found", &[], "", b"").await;
            };
            if request.method != "POST" {
                return editor_kit::respond(&mut stream, "405 Method Not Allowed", &[], "", b"")
                    .await;
            }
            let message: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            let Some(id) = message.get("id").filter(|id| !id.is_null()) else {
                return editor_kit::respond(&mut stream, "202 Accepted", &[], "", b"").await;
            };
            let reply = match answer(&route, &message, &out).await {
                Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                Err((code, text)) => {
                    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": text } })
                }
            };
            editor_kit::respond(
                &mut stream,
                "200 OK",
                &[],
                "application/json",
                reply.to_string().as_bytes(),
            )
            .await;
        });
    }
}

async fn answer(
    route: &Route,
    message: &Value,
    out: &mpsc::UnboundedSender<String>,
) -> Result<Value, (i64, &'static str)> {
    let params = message.get("params").unwrap_or(&Value::Null);
    match message.get("method").and_then(Value::as_str) {
        Some("initialize") => Ok(json!({
            "protocolVersion": params.get("protocolVersion").cloned().unwrap_or_else(|| json!("2025-06-18")),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": SERVER, "version": env!("CARGO_PKG_VERSION") },
        })),
        Some("ping") => Ok(json!({})),
        Some("tools/list") => Ok(json!({ "tools": route.tools.iter().map(|tool| json!({
            "name": tool.alias,
            "description": tool.description,
            "inputSchema": tool.schema,
        })).collect::<Vec<_>>() })),
        Some("tools/call") => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let tool = route
                .tools
                .iter()
                .find(|tool| tool.alias == name)
                .ok_or((-32602, "unknown tool"))?;
            let (reply, wait) = oneshot::channel();
            let call = Event::Call {
                name: tool.name.clone(),
                arguments: params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
                reply,
            };
            route
                .events
                .send(call)
                .map_err(|_| (-32000, "session closed"))?;
            match tokio::time::timeout(CALL_WAIT, wait).await {
                Ok(Ok(content)) => Ok(json!({ "content": content })),
                Ok(Err(_)) => Err((-32000, "session closed")),
                Err(_) => {
                    // 等不到结果：停掉这一轮，别让模型拿着失败接着说。
                    if let Some(session) = route.session.get() {
                        let cancel = json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": session } });
                        let _ = out.send(format!("{cancel}\n"));
                    }
                    Err((-32000, "timed out"))
                }
            }
        }
        _ => Err((-32601, "method not found")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_aliases_fit_the_model_limit() {
        assert_eq!(tool_alias("exec_command"), "exec_command");
        let long = "mcp__a_very_long_server_name_here__and_a_really_long_tool_name";
        let alias = tool_alias(long);
        assert!(alias.len() <= TOOL_NAME_MAX, "{alias}");
        assert_ne!(alias, tool_alias(&format!("{long}2")));
        // 换掉了字符的也带摘要，免得 `a.b` 和 `a_b` 撞名。
        assert_ne!(tool_alias("a.b"), tool_alias("a_b"));
        assert!(!tool_alias("工具").contains('工'));
    }

    #[test]
    fn versions_are_compared_by_number() {
        assert_eq!(parse_version("1.6.4"), Some((1, 6, 4)));
        assert_eq!(parse_version("1.5.26-rc1"), Some((1, 5, 26)));
        assert!(parse_version("1.5.9").unwrap() < MIN_VERSION);
        assert_eq!(parse_version("agy_acp_server_1.1.1"), None);
    }

    #[test]
    fn only_caller_tools_are_allowed() {
        let ask = |name: &str| {
            json!({ "params": {
                "toolCall": { "name": name },
                "options": [
                    { "optionId": "yes", "kind": "allow_once" },
                    { "optionId": "no", "kind": "reject_once" },
                ],
            } })
        };
        assert_eq!(decide(&ask("mcp_codex_exec_command"))["optionId"], "yes");
        assert_eq!(decide(&ask("run_command"))["optionId"], "no");
        assert_eq!(decide(&ask("mcp_other_tool"))["optionId"], "no");
        assert_eq!(decide(&json!({}))["outcome"], "cancelled");
    }

    #[test]
    fn data_dir_turns_off_builtin_tools() {
        let dir = tempfile::tempdir().unwrap();
        prepare_dir(dir.path()).unwrap();
        let settings: Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("antigravity-cli/settings.json")).unwrap(),
        )
        .unwrap();
        let deny = settings["permissions"]["deny"].as_array().unwrap();
        for rule in [
            "command(*)",
            "unsandboxed(*)",
            "read_file(*)",
            "write_file(*)",
        ] {
            assert!(deny.contains(&json!(rule)), "{rule}");
        }
        assert_eq!(settings["permissions"]["allow"], json!(["mcp(codex/*)"]));
    }

    #[test]
    fn failures_carry_a_status() {
        let status = |text: &str| {
            failure("x", text)
                .downcast_ref::<crate::gateway::subscriptions::SubscriptionError>()
                .unwrap()
                .status
        };
        assert_eq!(status("RESOURCE_EXHAUSTED (code 429): quota"), 429);
        assert_eq!(status("Authentication required"), 401);
        assert_eq!(status("PERMISSION_DENIED (code 403): no"), 403);
        assert_eq!(status("line 429 of the file"), 502);
    }
}
