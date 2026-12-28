//! Antigravity：经官方命令行工具 `agy` 的 ACP 接口（`agy acp`）使用本机登录的 Antigravity。
//!
//! 不直连 Google 的接口，也不读、不存 Google 令牌：请求全部由官方 `agy` 自己发出，登录也归它管。
//! 以前那种拿 Antigravity 的 OAuth 身份直接调 Code Assist 的做法会导致账号被停用，已经去掉；
//! 用那种方式添加的旧账号不再发请求，提示重新登录。
//!
//! ```text
//! Chat 请求 ──► ACP 会话（agy acp）──► 模型
//!                 ▲                      │ 要用工具
//!                 └── 本机 MCP 端点 ◄────┘  → 转成 Chat tool_calls 结束这次答复，
//!                     （调用方的工具）         调用方执行完，下一次请求带着结果来，这一轮接着往下走
//! ```
//!
//! - `agy` 自带的读写文件、终端等工具用它自己的权限规则关掉（见 [`agent`]），改动都经过调用方的
//!   沙箱和审批。
//! - 会话按对话内容对上号：新请求正好是上次的对话再加几条，就只把新增的发过去；对不上（重启、
//!   改了历史、压缩过）就新开会话，把之前的对话整理成文字带上。
//! - `agy` 有自己的系统提示，这里只在后面附一段说明和调用方的指令。别家客户端自己的系统提示
//!   （「You are Codex…」这类）描述的是另一套程序和模型，不转过去。

mod agent;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::bail;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::gateway::subscriptions::chat::Usage;
use crate::gateway::subscriptions::cursor::tools_of;
use crate::gateway::subscriptions::editor_kit::{self, Emitter, content_text};
use crate::gateway::subscriptions::{
    ChatStream, LoginDone, LoginMethod, LoginStart, Subscription, fail,
};
use agent::{Agent, Event, McpTool, Opened, failure, locked, tool_alias};

pub struct Antigravity;

/// 会话闲置多久就关掉。
const SESSION_IDLE: Duration = Duration::from_secs(30 * 60);
/// 没有会话之后，`agy` 进程再留多久。
const AGENT_IDLE: Duration = Duration::from_secs(10 * 60);
/// 最多同时留多少个会话。
const MAX_SESSIONS: usize = 16;
/// 一直没有动静时等多久。
const QUIET: Duration = Duration::from_secs(5 * 60);

/// 附在 `agy` 系统提示后面的说明。
const PREAMBLE: &str = "You are running inside Codex++, a desktop client that shows this conversation to the user. The user's project lives in the client's workspace, not in your current directory. Your built-in file, terminal and browser tools are turned off here: work on the project only through the tools of the MCP server `codex`, which the client runs under its own sandbox and approval rules. Don't start sub-agents, workflows or scheduled tasks.";

/* —————————————— 请求 —————————————— */

type Digest = [u8; 32];

fn role(message: &Value) -> &str {
    message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn is_system(message: &Value) -> bool {
    matches!(role(message), "system" | "developer")
}

/// 别家客户端给自己写的系统提示：开头一句就说明自己是哪个程序
/// （「You are Codex, …」「You are a coding agent running in the Codex CLI, …」「You are Claude Code, …」）。
fn is_harness_prompt(text: &str) -> bool {
    let opening = text.trim_start().lines().next().unwrap_or_default();
    opening.starts_with("You are ")
        && ["Codex", "Claude Code", "Claude Agent SDK"]
            .iter()
            .any(|program| opening.contains(program))
}

/// 一次 Chat 请求里我们要用的东西。
struct Turn {
    model: String,
    effort: Option<String>,
    instructions: String,
    tools: Vec<McpTool>,
    /// 开头系统消息之后的对话。
    messages: Vec<Value>,
    /// 指令和工具的摘要：变了就得重开会话。
    setup: Digest,
}

impl Turn {
    fn parse(request: &Value) -> Self {
        let all: Vec<Value> = request
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let lead = all.iter().take_while(|message| is_system(message)).count();
        let mut instructions = PREAMBLE.to_string();
        for text in all[..lead].iter().map(content_text) {
            if !text.trim().is_empty() && !is_harness_prompt(&text) {
                instructions.push_str("\n\n");
                instructions.push_str(text.trim());
            }
        }
        let tools: Vec<McpTool> = tools_of(request)
            .into_iter()
            .map(|tool| McpTool {
                alias: tool_alias(&tool.name),
                name: tool.name,
                description: tool.description,
                schema: tool.schema,
            })
            .collect();
        let mut setup = instructions.clone();
        for tool in &tools {
            setup.push_str(&format!(
                "\0{}\0{}\0{}",
                tool.name, tool.description, tool.schema
            ));
        }
        Self {
            model: request
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            effort: editor_kit::reasoning_effort(request),
            instructions,
            tools,
            messages: all[lead..].to_vec(),
            setup: editor_kit::sha256(setup.as_bytes()),
        }
    }

    /// 调用方发来的消息的摘要。模型说的话不算：它们经过协议转换，不一定原样回来。
    fn marks(&self) -> Vec<Digest> {
        self.messages
            .iter()
            .filter(|message| role(message) != "assistant")
            .map(|message| {
                let key = json!([
                    role(message),
                    message.get("tool_call_id"),
                    message.get("content")
                ]);
                editor_kit::sha256(key.to_string().as_bytes())
            })
            .collect()
    }
}

/// `data:image/png;base64,…` → (类型, 数据)。
fn data_image(part: &Value) -> Option<(String, String)> {
    let url = part
        .pointer("/image_url/url")
        .or_else(|| part.get("image_url"))
        .and_then(Value::as_str)?;
    let (kind, data) = url.strip_prefix("data:")?.split_once(";base64,")?;
    Some((kind.to_string(), data.to_string()))
}

/// 一条消息的内容 → ACP / MCP 的内容块（两边的文字和图片写法一样）。
fn blocks_of(message: &Value) -> Vec<Value> {
    let Some(Value::Array(parts)) = message.get("content") else {
        let text = content_text(message);
        return if text.is_empty() {
            Vec::new()
        } else {
            vec![json!({ "type": "text", "text": text })]
        };
    };
    parts
        .iter()
        .filter_map(|part| {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                return (!text.is_empty()).then(|| json!({ "type": "text", "text": text }));
            }
            if let Some((kind, data)) = data_image(part) {
                return Some(json!({ "type": "image", "mimeType": kind, "data": data }));
            }
            part.pointer("/image_url/url")
                .and_then(Value::as_str)
                .map(|url| json!({ "type": "text", "text": format!("[image: {url}]") }))
        })
        .collect()
}

/// 新会话的第一条提示：只有用户的话时原样发；已经聊过的，把之前的对话整理成文字放在前面。
fn first_prompt(messages: &[Value]) -> Vec<Value> {
    // 最后一条模型消息或工具结果之后的才是这次新说的。
    let fresh = messages
        .iter()
        .rposition(|message| matches!(role(message), "assistant" | "tool"))
        .map_or(0, |at| at + 1);
    let mut blocks = Vec::new();
    if fresh > 0 {
        let names = editor_kit::tool_names(messages);
        let mut text = String::from(
            "<conversation_history>\nThis conversation started earlier. What was said and done so far:\n",
        );
        for message in &messages[..fresh] {
            let body = content_text(message);
            match role(message) {
                "assistant" => {
                    if !body.trim().is_empty() {
                        text.push_str(&format!("\n[assistant]\n{body}\n"));
                    }
                    for call in message
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        text.push_str(&format!(
                            "\n[assistant called {}]\n{}\n",
                            call.pointer("/function/name")
                                .and_then(Value::as_str)
                                .unwrap_or("tool"),
                            call.pointer("/function/arguments")
                                .and_then(Value::as_str)
                                .unwrap_or("{}"),
                        ));
                    }
                }
                "tool" => {
                    let name = message
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                        .and_then(|id| names.get(id))
                        .map_or("tool", String::as_str);
                    text.push_str(&format!("\n[result of {name}]\n{body}\n"));
                }
                other => text.push_str(&format!("\n[{other}]\n{body}\n")),
            }
        }
        text.push_str("</conversation_history>\n");
        if fresh == messages.len() {
            text.push_str(
                "\nThe calls above already ran. Continue the task from there without repeating them.",
            );
        }
        blocks.push(json!({ "type": "text", "text": text }));
    }
    blocks.extend(messages[fresh..].iter().flat_map(blocks_of));
    if blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": "Continue." }));
    }
    blocks
}

/* —————————————— 模型 —————————————— */

const EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// `gemini-4-carbon-low` 这种 id 自己带着思考档位。
fn has_effort(model: &str) -> bool {
    model
        .rsplit_once('-')
        .is_some_and(|(_, tail)| EFFORTS.contains(&tail))
}

/// 配置项（`model` / `thought_level`）能选的值。
fn option_values(info: &Value, category: &str) -> Vec<String> {
    info.get("configOptions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|option| option.get("category").and_then(Value::as_str) == Some(category))
        .filter_map(|option| option.get("options").and_then(Value::as_array))
        .flatten()
        .filter_map(|option| option.get("value").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// 要的思考档位没有时，用能用的里面不超过它的最高一档，再没有就用最低一档。
fn nearest_effort(wanted: &str, offered: &[String]) -> Option<String> {
    let rank = |effort: &str| EFFORTS.iter().position(|known| *known == effort);
    let wanted = rank(wanted)?;
    let mut known: Vec<(usize, &String)> = offered
        .iter()
        .filter_map(|effort| Some((rank(effort)?, effort)))
        .collect();
    known.sort();
    known
        .iter()
        .rev()
        .find(|(rank, _)| *rank <= wanted)
        .or_else(|| known.first())
        .map(|(_, effort)| (*effort).clone())
}

/// 能给用户选的模型：按系列列（思考档位跟着请求走）。编排类的会自己派一群子任务，用不了调用方的
/// 工具，不列。
fn models_of(info: &Value) -> Vec<String> {
    let mut models = option_values(info, "model");
    if models.is_empty() {
        models = info
            .pointer("/models/availableModels")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|model| model.get("modelId").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
    }
    models.retain(|model| !model.contains("orchestrator"));
    models
}

async fn choose_model(opened: &Opened, turn: &Turn) -> anyhow::Result<()> {
    if turn.model.is_empty() {
        return Ok(());
    }
    let info = opened
        .set_option("model", &turn.model)
        .await?
        .map_err(|error| {
            fail(
                400,
                format!("Antigravity 没有模型 {}：{}", turn.model, error.message),
            )
        })?;
    if has_effort(&turn.model) {
        return Ok(());
    }
    if let Some(effort) = turn
        .effort
        .as_deref()
        .and_then(|effort| nearest_effort(effort, &option_values(&info, "thought_level")))
    {
        opened
            .set_option("thought_level", &effort)
            .await?
            .map_err(|error| failure("设置思考档位失败", &error.message))?;
    }
    Ok(())
}

/* —————————————— 会话 —————————————— */

/// 等着调用方执行的工具调用。
struct Pending {
    call_id: String,
    reply: oneshot::Sender<Vec<Value>>,
}

/// 这一轮到目前为止的累计用量（`turnUsage`）。`inputTokens` 不含命中缓存的，`outputTokens` 含思考。
#[derive(Clone, Copy, Default)]
struct Spent {
    input: u64,
    cached: u64,
    output: u64,
    thought: u64,
}

impl Spent {
    fn read(usage: &Value) -> Self {
        let number = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
        Self {
            input: number("inputTokens") + number("cachedWriteTokens"),
            cached: number("cachedReadTokens"),
            output: number("outputTokens"),
            thought: number("thoughtTokens"),
        }
    }
}

struct Session {
    opened: Opened,
    setup: Digest,
    /// 选好的模型和思考档位。
    choice: (String, Option<String>),
    /// 已经交给它的消息。
    seen: Vec<Digest>,
    pending: Option<Pending>,
    spent: Spent,
    used_at: Instant,
}

impl Session {
    /// 这次请求是不是接着这个会话说的。
    fn continues(&self, turn: &Turn, marks: &[Digest]) -> bool {
        if !self.opened.alive()
            || self.setup != turn.setup
            || marks.len() <= self.seen.len()
            || !marks.starts_with(&self.seen)
        {
            return false;
        }
        let new = new_messages(turn, self.seen.len());
        let results: Vec<&str> = new
            .iter()
            .filter(|message| role(message) == "tool")
            .map(|message| {
                message
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            })
            .collect();
        match &self.pending {
            // 等得太久、`agy` 已经放弃的接不上了。
            Some(pending) => !pending.reply.is_closed() && results == [pending.call_id.as_str()],
            None => results.is_empty(),
        }
    }
}

/// 除掉模型说的话，从第 `skip` 条起的消息。
fn new_messages(turn: &Turn, skip: usize) -> Vec<&Value> {
    turn.messages
        .iter()
        .filter(|message| role(message) != "assistant")
        .skip(skip)
        .collect()
}

/// 留着的会话。
#[derive(Default)]
struct Pool(Mutex<Vec<Session>>);

impl Pool {
    fn take(&self, turn: &Turn, marks: &[Digest]) -> Option<Session> {
        let mut sessions = locked(&self.0);
        let at = sessions
            .iter()
            .position(|session| session.continues(turn, marks))?;
        Some(sessions.remove(at))
    }

    fn put(&self, mut session: Session) {
        session.used_at = Instant::now();
        let mut sessions = locked(&self.0);
        sessions.push(session);
        // 新的总在后面，多出来的从最旧的关起。
        if sessions.len() > MAX_SESSIONS {
            sessions.remove(0);
        }
    }

    /// 关掉闲置的、进程已经没了的、工具结果等不到的。
    fn sweep(&self) {
        locked(&self.0).retain(|session| {
            session.opened.alive()
                && session.used_at.elapsed() < SESSION_IDLE
                && session
                    .pending
                    .as_ref()
                    .is_none_or(|pending| !pending.reply.is_closed())
        });
    }
}

fn pool() -> &'static Arc<Pool> {
    static POOL: std::sync::OnceLock<Arc<Pool>> = std::sync::OnceLock::new();
    POOL.get_or_init(Default::default)
}

/// 本进程共用的 `agy`：第一次用时启动，没有会话一段时间后退出。
async fn shared_agent() -> anyhow::Result<Arc<Agent>> {
    static AGENT: tokio::sync::Mutex<Option<Arc<Agent>>> = tokio::sync::Mutex::const_new(None);
    let mut slot = AGENT.lock().await;
    if let Some(agent) = slot.as_ref().filter(|agent| agent.alive()) {
        return Ok(agent.clone());
    }
    let agent = Agent::start().await?;
    *slot = Some(agent.clone());
    let watched = Arc::downgrade(&agent);
    tokio::spawn(async move {
        let mut idle = Duration::ZERO;
        let step = Duration::from_secs(30);
        loop {
            tokio::time::sleep(step).await;
            pool().sweep();
            let mut slot = AGENT.lock().await;
            let Some(current) = slot
                .as_ref()
                .filter(|current| Arc::as_ptr(current) == watched.as_ptr())
            else {
                return;
            };
            // 只剩这里拿着，说明没有会话在用。
            idle = if Arc::strong_count(current) == 1 {
                idle + step
            } else {
                Duration::ZERO
            };
            if !current.alive() || idle >= AGENT_IDLE {
                *slot = None;
                return;
            }
        }
    });
    Ok(agent)
}

/// `agy` 的日志：它碰到限流会自己反复重试，客户端这边看不到任何动静。
struct LogTail {
    path: std::path::PathBuf,
    from: u64,
}

impl LogTail {
    fn new(path: &std::path::Path) -> Self {
        Self {
            path: path.to_path_buf(),
            from: std::fs::metadata(path).map_or(0, |meta| meta.len()),
        }
    }

    /// 从这次请求开始到现在的内容（最多看最后 256 KB）。
    fn read(&self) -> String {
        use std::io::{Read, Seek, SeekFrom};
        let read = || {
            let mut file = std::fs::File::open(&self.path)?;
            let end = file.metadata()?.len();
            file.seek(SeekFrom::Start(
                self.from.max(end.saturating_sub(256 * 1024)),
            ))?;
            let mut bytes = Vec::new();
            file.take(256 * 1024).read_to_end(&mut bytes)?;
            std::io::Result::Ok(bytes)
        };
        String::from_utf8_lossy(&read().unwrap_or_default()).to_string()
    }

    /// 已经被限流重试了好几次。
    fn throttled(&self) -> bool {
        self.read()
            .lines()
            .filter(|line| line.contains("failed") && line.contains("HTTP 429"))
            .count()
            >= 3
    }

    /// 最后一个上游错误。
    fn last_error(&self) -> Option<String> {
        const MARKS: &[&str] = &["(code 4", "(code 5", "HTTP 4", "HTTP 5"];
        let log = self.read();
        let line = log
            .lines()
            .rev()
            .find(|line| MARKS.iter().any(|mark| line.contains(mark)))?;
        // 去掉日志前缀（时间、源码位置）。
        let text = line.split_once("] ").map_or(line, |(_, text)| text);
        Some(text.chars().take(300).collect())
    }
}

/* —————————————— 对话 —————————————— */

/// 接上旧会话或新开一个，把这次的内容交过去。
async fn begin(agent: &Arc<Agent>, pool: &Pool, turn: Turn) -> anyhow::Result<Session> {
    let marks = turn.marks();
    let choice = (turn.model.clone(), turn.effort.clone());
    if let Some(mut session) = pool.take(&turn, &marks) {
        let new = new_messages(&turn, session.seen.len());
        if session.choice != choice {
            choose_model(&session.opened, &turn).await?;
            session.choice = choice;
        }
        let (results, others): (Vec<&Value>, Vec<&Value>) =
            new.into_iter().partition(|message| role(message) == "tool");
        let mut content: Vec<Value> = results.into_iter().flat_map(blocks_of).collect();
        let rest: Vec<Value> = others.into_iter().flat_map(blocks_of).collect();
        match session.pending.take() {
            Some(pending) => {
                if content.is_empty() {
                    content.push(json!({ "type": "text", "text": "(no output)" }));
                }
                // 工具跑的时候用户又说了话：和结果一起交过去。
                if !rest.is_empty() {
                    content.push(json!({ "type": "text", "text": "\nThe user sent this while the tool was running:" }));
                    content.extend(rest);
                }
                if pending.reply.send(content).is_err() {
                    return Err(fail(502, "Antigravity 已经结束了这一轮，请重试"));
                }
            }
            None => {
                session.spent = Spent::default();
                session.opened.prompt(rest);
            }
        }
        session.seen = marks;
        return Ok(session);
    }
    let opened = agent.open(turn.tools.clone(), &turn.instructions).await?;
    choose_model(&opened, &turn).await?;
    opened.prompt(first_prompt(&turn.messages));
    Ok(Session {
        opened,
        setup: turn.setup,
        choice,
        seen: marks,
        pending: None,
        spent: Spent::default(),
        used_at: Instant::now(),
    })
}

/// 把会话的动静转成 Chat SSE，直到要用工具或这一轮结束。
async fn pump(mut session: Session, pool: &Pool, mut out: Emitter) {
    let log = LogTail::new(&session.opened.agent().log);
    let mut usage = Usage::default();
    let mut quiet = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let result = loop {
        let event = tokio::select! {
            event = session.opened.events.recv() => event,
            _ = tick.tick() => {
                // 对方断开了：丢掉会话，正在说的话随之停掉。
                if !out.send(Vec::new()).await {
                    return;
                }
                let waited = quiet.elapsed();
                if waited > Duration::from_secs(10) && log.throttled() {
                    break Err(failure("限流", "RESOURCE_EXHAUSTED，请稍后再试或换个模型"));
                }
                if waited > QUIET {
                    break Err(fail(504, "Antigravity 长时间没有响应"));
                }
                continue;
            }
        };
        quiet = Instant::now();
        match event {
            Some(Event::Update(update)) => {
                let text = update
                    .pointer("/content/text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let bytes = match update.get("sessionUpdate").and_then(Value::as_str) {
                    Some("agent_message_chunk") => out.sse.text(text),
                    Some("agent_thought_chunk") => out.sse.reasoning(text),
                    Some("usage_update") => {
                        if let Some(total) = update.pointer("/_meta/antigravity/turnUsage") {
                            let now = Spent::read(total);
                            let before = std::mem::replace(&mut session.spent, now);
                            // 输入取最后一次模型调用的（调用方拿它当上下文大小），输出累加。
                            usage.cached_tokens = now.cached.saturating_sub(before.cached);
                            usage.prompt_tokens =
                                now.input.saturating_sub(before.input) + usage.cached_tokens;
                            usage.completion_tokens += now.output.saturating_sub(before.output);
                            usage.reasoning_tokens += now.thought.saturating_sub(before.thought);
                        }
                        continue;
                    }
                    _ => continue,
                };
                if !out.send(bytes).await {
                    return;
                }
            }
            Some(Event::Call {
                name,
                arguments,
                reply,
            }) => {
                let call_id = editor_kit::new_call_id();
                let bytes = out.sse.tool_call(&call_id, &name, &arguments.to_string());
                if !out.send(bytes).await {
                    return;
                }
                session.pending = Some(Pending { call_id, reply });
                break Ok(None);
            }
            Some(Event::Done(Ok(done))) => {
                break match done.get("stopReason").and_then(Value::as_str) {
                    Some("max_tokens") => Ok(Some("length")),
                    Some("refusal") if !out.started() => {
                        Err(fail(400, "Antigravity 拒绝回答这个请求"))
                    }
                    Some("cancelled") => Err(fail(502, "Antigravity 中断了这一轮")),
                    // 上游报错时它也可能正常收尾，什么都没说。
                    _ if !out.started() => Err(match log.last_error() {
                        Some(error) => failure("请求失败", &error),
                        None => fail(502, "Antigravity 没有返回任何内容"),
                    }),
                    _ => Ok(Some("stop")),
                };
            }
            Some(Event::Done(Err(error))) => break Err(failure("请求失败", &error.message)),
            None => break Err(fail(502, "agy 进程退出了")),
        }
    };
    match result {
        Ok(reason) => {
            // 先放回会话再收尾：调用方收到结尾马上就会带着工具结果来。
            pool.put(session);
            let bytes = out.sse.finish(reason, Some(usage));
            out.send(bytes).await;
        }
        Err(error) => out.fail(error).await,
    }
}

fn chat_with(agent: Arc<Agent>, pool: Arc<Pool>, request: Value) -> ChatStream {
    let turn = Turn::parse(&request);
    editor_kit::spawn_chat(&turn.model.clone(), move |mut out| async move {
        // 开会话要几秒，这期间对方断开就不用再问模型了。
        let session = begin(&agent, &pool, turn).await;
        drop(agent);
        match session {
            Ok(session) => pump(session, &pool, out).await,
            Err(error) => out.fail(error).await,
        }
    })
}

/* —————————————— 订阅 —————————————— */

/// 登录信息在 `agy` 那里，这里只记来源。
fn is_agy(credentials: &Value) -> bool {
    credentials.get("source").and_then(Value::as_str) == Some("agy")
}

fn check(credentials: &Value) -> anyhow::Result<()> {
    if is_agy(credentials) {
        return Ok(());
    }
    Err(fail(
        401,
        "这个 Antigravity 账号是用旧的直连方式添加的，那种方式会导致账号被封，已经停用。请重新登录 Antigravity（改走官方 agy 命令行工具），再删掉这个旧账号",
    ))
}

/// 用一个单独的 `agy` 进程问一次模型列表，问完就退出。
async fn fetch_models(sign_in: bool) -> anyhow::Result<Vec<String>> {
    let agent = Agent::start().await?;
    if sign_in {
        agent.authenticate().await?;
    }
    let opened = agent.open(Vec::new(), "").await?;
    let models = models_of(&opened.info);
    if models.is_empty() {
        bail!("agy 没有列出可用的模型");
    }
    Ok(models)
}

#[async_trait::async_trait]
impl Subscription for Antigravity {
    fn id(&self) -> &'static str {
        "antigravity"
    }

    fn name(&self) -> &'static str {
        "Antigravity"
    }

    fn login_methods(&self) -> &'static [LoginMethod] {
        &[LoginMethod::ImportLocal, LoginMethod::Browser]
    }

    fn note(&self) -> &'static str {
        "通过官方命令行工具 agy 的 ACP 接口使用 Antigravity 里的 Gemini、Claude 等模型，不直连 Google 接口，也不保存你的 Google 令牌。需要先安装 agy（1.5.26 以上）；已经在 agy 里登录过的直接导入，没有就用浏览器登录。"
    }

    async fn begin_login(
        &self,
        _http: &reqwest::Client,
        method: LoginMethod,
        _input: &str,
    ) -> anyhow::Result<LoginStart> {
        let (sign_in, message) = match method {
            LoginMethod::ImportLocal => (false, "正在检查本机 agy 的登录…"),
            LoginMethod::Browser => (true, "agy 会打开浏览器，请在里面完成 Google 登录。"),
            LoginMethod::DeviceCode | LoginMethod::Paste => {
                bail!("Antigravity 只支持导入本机 agy 的登录或浏览器登录")
            }
        };
        Ok(LoginStart {
            message: message.to_string(),
            state: json!({ "signIn": sign_in }),
            ..LoginStart::default()
        })
    }

    async fn finish_login(
        &self,
        _http: &reqwest::Client,
        start: &LoginStart,
    ) -> anyhow::Result<LoginDone> {
        fetch_models(start.state["signIn"] == true).await?;
        Ok(LoginDone {
            credentials: json!({ "source": "agy" }),
            // agy 只有一个登录，也不告诉我们邮箱：用固定的名字，重复登录时更新同一条。
            account: "agy".to_string(),
        })
    }

    async fn refresh(
        &self,
        _http: &reqwest::Client,
        credentials: &Value,
    ) -> anyhow::Result<Option<Value>> {
        check(credentials).map(|()| None)
    }

    async fn models(
        &self,
        http: &reqwest::Client,
        credentials: &Value,
    ) -> anyhow::Result<Vec<String>> {
        self.list_models(http, credentials).await
    }

    async fn list_models(
        &self,
        _http: &reqwest::Client,
        credentials: &Value,
    ) -> anyhow::Result<Vec<String>> {
        check(credentials)?;
        fetch_models(false).await
    }

    async fn chat(
        &self,
        _http: &reqwest::Client,
        credentials: &Value,
        request: Value,
    ) -> anyhow::Result<ChatStream> {
        check(credentials)?;
        Ok(chat_with(shared_agent().await?, pool().clone(), request))
    }
}

#[cfg(test)]
mod tests;
