//! 用假的 `agy`（内存里的一对管道）跑完整流程，不碰真的 `agy`、账号和用户目录。

use super::*;
use crate::gateway::subscriptions::{SubscriptionError, chat};
use futures_util::StreamExt;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// 假 `agy` 收到的请求（方法、参数）。
type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// 按提示内容演：带 `use tool` 就调用第一个工具再把结果念出来，`silent` 什么都不说，
/// `stall` 一直不结束，其余原样答 `ok`。
async fn fake_agy(
    stream: tokio::io::DuplexStream,
    seen: Seen,
    log: std::path::PathBuf,
    version: &'static str,
) {
    let (read, write) = tokio::io::split(stream);
    let (out, mut lines) = tokio::sync::mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        let mut write = write;
        while let Some(line) = lines.recv().await {
            if write
                .write_all(format!("{line}\n").as_bytes())
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut read = BufReader::new(read).lines();
    let mut servers: std::collections::HashMap<String, String> = Default::default();
    while let Ok(Some(line)) = read.next_line().await {
        let message: Value = serde_json::from_str(&line).unwrap();
        let method = message["method"].as_str().unwrap_or_default().to_string();
        let params = message["params"].clone();
        locked(&seen).push((method.clone(), params.clone()));
        let id = message["id"].clone();
        let has_id = !id.is_null();
        let reply = move |result: Value| json!({ "jsonrpc": "2.0", "id": id, "result": result });
        let session = params["sessionId"].as_str().unwrap_or_default().to_string();
        match method.as_str() {
            "initialize" => {
                let _ = out.send(reply(json!({ "agentInfo": { "version": version } })));
            }
            "session/new" => {
                let name = format!("s{}", servers.len() + 1);
                let url = params["mcpServers"][0]["url"].as_str().unwrap_or_default();
                servers.insert(name.clone(), url.to_string());
                let _ = out.send(reply(json!({ "sessionId": name })));
            }
            "session/set_config_option" => {
                let _ = out.send(reply(json!({ "configOptions": [{
                    "category": "thought_level",
                    "options": [{ "value": "low" }, { "value": "high" }],
                }] })));
            }
            "session/prompt" => {
                let text = params["prompt"].to_string();
                let (out, http, url, log) = (
                    out.clone(),
                    http.clone(),
                    servers[&session].clone(),
                    log.clone(),
                );
                tokio::spawn(async move {
                    let update = |update: Value| {
                        let _ = out.send(json!({
                            "jsonrpc": "2.0", "method": "session/update",
                            "params": { "sessionId": session, "update": update },
                        }));
                    };
                    let usage = |input: u64, cached: u64, output: u64| {
                        update(
                            json!({ "sessionUpdate": "usage_update", "_meta": { "antigravity": { "turnUsage": {
                            "inputTokens": input, "cachedReadTokens": cached, "outputTokens": output, "thoughtTokens": 1,
                        } } } }),
                        );
                    };
                    let say = |text: &str| {
                        update(
                            json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } }),
                        );
                    };
                    let rpc = |method: &str, params: Value| {
                        http.post(&url)
                            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
                            .send()
                    };
                    if text.contains("stall") {
                        return;
                    }
                    if text.contains("silent") {
                        std::fs::write(&log, "I1228 x.go:1] attempt 9 failed: RESOURCE_EXHAUSTED (code 429): quota\n").unwrap();
                    } else if text.contains("use tool") {
                        let tools: Value = rpc("tools/list", json!({}))
                            .await
                            .unwrap()
                            .json()
                            .await
                            .unwrap();
                        let name = tools["result"]["tools"][0]["name"].clone();
                        usage(100, 0, 10);
                        let result: Value = rpc(
                            "tools/call",
                            json!({ "name": name, "arguments": { "cmd": "ls" } }),
                        )
                        .await
                        .unwrap()
                        .json()
                        .await
                        .unwrap();
                        update(
                            json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "想" } }),
                        );
                        say(&format!(
                            "got {}",
                            result["result"]["content"][0]["text"].as_str().unwrap()
                        ));
                        usage(130, 90, 15);
                    } else {
                        say("ok");
                    }
                    let _ = out.send(reply(json!({ "stopReason": "end_turn" })));
                });
            }
            _ if has_id => {
                let _ = out.send(reply(json!({})));
            }
            _ => {}
        }
    }
}

struct Rig {
    agent: Arc<Agent>,
    pool: Arc<Pool>,
    seen: Seen,
    _dir: tempfile::TempDir,
}

impl Rig {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("agy.log");
        let seen = Seen::default();
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        tokio::spawn(fake_agy(theirs, seen.clone(), log.clone(), "1.6.4"));
        let (read, write) = tokio::io::split(ours);
        let agent = Agent::connect(read, write, None, dir.path().to_path_buf(), log)
            .await
            .unwrap();
        Self {
            agent,
            pool: Default::default(),
            seen,
            _dir: dir,
        }
    }

    async fn ask(&self, messages: &Value) -> anyhow::Result<Value> {
        let mut stream = chat_with(self.agent.clone(), self.pool.clone(), request(messages));
        let mut text = String::new();
        while let Some(chunk) = stream.next().await {
            text.push_str(&String::from_utf8(chunk?).unwrap());
        }
        chat::aggregate(&text, "m")
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        locked(&self.seen)
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, params)| params.clone())
            .collect()
    }
}

fn request(messages: &Value) -> Value {
    json!({
        "model": "gemini-4-carbon",
        "reasoning_effort": "medium",
        "messages": messages,
        "tools": [{ "type": "function", "function": {
            "name": "exec.command", "description": "run", "parameters": { "type": "object" },
        } }],
    })
}

fn status(error: &anyhow::Error) -> u16 {
    error.downcast_ref::<SubscriptionError>().unwrap().status
}

/// 模型要用工具：先以 tool_calls 结束，带着结果的下一次请求在同一轮里接着说。
#[tokio::test]
async fn tool_call_resumes_the_same_turn() {
    let rig = Rig::new().await;
    let mut messages = json!([
        { "role": "system", "content": "You are Codex, a coding agent based on GPT-5." },
        { "role": "system", "content": "Answer in Chinese." },
        { "role": "user", "content": "use tool" },
    ]);
    let first = rig.ask(&messages).await.unwrap();
    let choice = &first["choices"][0];
    assert_eq!(choice["finish_reason"], "tool_calls");
    let call = choice["message"]["tool_calls"][0].clone();
    // 名字换回调用方的。
    assert_eq!(call["function"]["name"], "exec.command");
    assert_eq!(call["function"]["arguments"], "{\"cmd\":\"ls\"}");
    assert_eq!(first["usage"]["prompt_tokens"], 100);

    let list = messages.as_array_mut().unwrap();
    list.push(json!({ "role": "assistant", "content": null, "tool_calls": [call.clone()] }));
    list.push(json!({ "role": "tool", "tool_call_id": call["id"], "content": "a.txt" }));
    let second = rig.ask(&messages).await.unwrap();
    assert_eq!(second["choices"][0]["message"]["content"], "got a.txt");
    assert_eq!(second["choices"][0]["message"]["reasoning_content"], "想");
    // 只算这一次模型调用的：输入 30 + 缓存 90，输出 5。
    assert_eq!(second["usage"]["prompt_tokens"], 120);
    assert_eq!(
        second["usage"]["prompt_tokens_details"]["cached_tokens"],
        90
    );
    assert_eq!(second["usage"]["completion_tokens"], 5);

    assert_eq!(rig.calls("session/new").len(), 1);
    assert_eq!(rig.calls("session/prompt").len(), 1);
    // 思考档位取不超过要求的最高一档。
    let options: Vec<Value> = rig
        .calls("session/set_config_option")
        .iter()
        .map(|call| call["value"].clone())
        .collect();
    assert_eq!(options, [json!("gemini-4-carbon"), json!("low")]);
    // 别家客户端的系统提示不转，用户的指令照转。
    let new = &rig.calls("session/new")[0];
    let append = new["_meta"]["antigravity"]["systemPrompt"]["append"]
        .as_str()
        .unwrap();
    assert!(append.contains("Codex++") && append.contains("Answer in Chinese."));
    assert!(!append.contains("GPT-5"));
}

/// 接得上就只发新增的话；历史被改过就新开会话，并带上之前的对话。
#[tokio::test]
async fn follow_ups_reuse_the_session_and_edits_start_over() {
    let rig = Rig::new().await;
    rig.ask(&json!([{ "role": "user", "content": "one" }]))
        .await
        .unwrap();
    let mut messages = json!([
        { "role": "user", "content": "one" },
        { "role": "assistant", "content": "ok" },
        { "role": "user", "content": "two" },
    ]);
    rig.ask(&messages).await.unwrap();
    assert_eq!(rig.calls("session/new").len(), 1);
    assert_eq!(
        rig.calls("session/prompt")[1]["prompt"],
        json!([{ "type": "text", "text": "two" }])
    );

    messages[0]["content"] = json!("changed");
    rig.ask(&messages).await.unwrap();
    assert_eq!(rig.calls("session/new").len(), 2);
    let prompt = &rig.calls("session/prompt")[2]["prompt"];
    let history = prompt[0]["text"].as_str().unwrap();
    assert!(history.contains("[user]\nchanged") && history.contains("[assistant]\nok"));
    assert_eq!(prompt[1], json!({ "type": "text", "text": "two" }));
}

/// `agy` 碰到限流也会正常收尾、什么都不说：从日志认出 429，让网关冷却这个账号。
#[tokio::test]
async fn blank_reply_reports_the_logged_error() {
    let rig = Rig::new().await;
    let error = rig
        .ask(&json!([{ "role": "user", "content": "silent" }]))
        .await
        .unwrap_err();
    assert_eq!(status(&error), 429, "{error:#}");
    assert!(locked(&rig.pool.0).is_empty());
}

/// 对方中途断开：停掉这一轮并关闭会话。
#[tokio::test]
async fn disconnect_cancels_the_turn() {
    let rig = Rig::new().await;
    let stream = chat_with(
        rig.agent.clone(),
        rig.pool.clone(),
        request(&json!([{ "role": "user", "content": "stall" }])),
    );
    let wait = |method: &'static str| {
        let seen = rig.seen.clone();
        async move {
            while !locked(&seen).iter().any(|(name, _)| name == method) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait("session/prompt"))
        .await
        .unwrap();
    drop(stream);
    tokio::time::timeout(Duration::from_secs(20), wait("session/close"))
        .await
        .unwrap();
    assert_eq!(rig.calls("session/cancel").len(), 1);
}

/// 旧的直连账号一律不再发请求。
#[tokio::test]
async fn accounts_added_by_direct_login_are_refused() {
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let old = json!({ "access_token": "ya29.x", "refresh_token": "1//x", "project_id": "p" });
    assert_eq!(
        status(&Antigravity.refresh(&http, &old).await.unwrap_err()),
        401
    );
    assert_eq!(
        status(&Antigravity.list_models(&http, &old).await.unwrap_err()),
        401
    );
    let chat = Antigravity.chat(&http, &old, json!({})).await;
    assert_eq!(status(&chat.err().unwrap()), 401);
    let new = json!({ "source": "agy" });
    assert!(Antigravity.refresh(&http, &new).await.unwrap().is_none());
}

#[tokio::test]
async fn outdated_agy_is_rejected() {
    let (ours, theirs) = tokio::io::duplex(4096);
    tokio::spawn(fake_agy(theirs, Seen::default(), "unused".into(), "1.5.9"));
    let (read, write) = tokio::io::split(ours);
    let error = Agent::connect(read, write, None, ".".into(), "unused".into())
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("agy update"), "{error:#}");
}

#[test]
fn harness_prompts_are_told_apart_from_user_instructions() {
    for prompt in [
        "You are Codex, a coding agent based on GPT-5.\nmore",
        "\nYou are a coding agent running in the Codex CLI, a terminal-based coding assistant.",
        "You are Claude Code, Anthropic's official CLI for Claude.\n\nmore",
    ] {
        assert!(is_harness_prompt(prompt), "{prompt}");
    }
    for own in [
        "You are a strict reviewer.\nUse Codex.",
        "Codex rules: be brief.",
        "",
    ] {
        assert!(!is_harness_prompt(own), "{own}");
    }
}

#[test]
fn models_are_listed_by_family() {
    let info = json!({ "configOptions": [
        { "category": "model", "options": [
            { "value": "gemini-4-neon" }, { "value": "gemini-pro-orchestrator" }, { "value": "claude-opus-5-5" },
        ] },
        { "category": "thought_level", "options": [{ "value": "low" }] },
    ] });
    assert_eq!(models_of(&info), ["gemini-4-neon", "claude-opus-5-5"]);
    assert!(has_effort("gemini-4-neon-xhigh") && !has_effort("gemini-4-neon"));
}

#[test]
fn effort_falls_back_to_what_is_offered() {
    let offered: Vec<String> = ["high", "low", "medium"].map(String::from).to_vec();
    let pick = |wanted: &str| nearest_effort(wanted, &offered);
    assert_eq!(pick("medium").as_deref(), Some("medium"));
    assert_eq!(pick("max").as_deref(), Some("high"));
    assert_eq!(pick("none").as_deref(), Some("low"));
    assert_eq!(pick("whatever"), None);
}

#[test]
fn restart_in_the_middle_of_a_tool_call_keeps_the_result() {
    let blocks = first_prompt(&[
        json!({ "role": "user", "content": "go" }),
        json!({ "role": "assistant", "tool_calls": [{ "id": "c", "function": { "name": "ls", "arguments": "{}" } }] }),
        json!({ "role": "tool", "tool_call_id": "c", "content": "a.txt" }),
    ]);
    let text = blocks[0]["text"].as_str().unwrap();
    assert!(text.contains("[assistant called ls]") && text.contains("[result of ls]\na.txt"));
    assert!(text.contains("without repeating"));
    // 图片原样带上。
    let image = blocks_of(
        &json!({ "content": [{ "type": "image_url", "image_url": { "url": "data:image/png;base64,QUJD" } }] }),
    );
    assert_eq!(
        image,
        [json!({ "type": "image", "mimeType": "image/png", "data": "QUJD" })]
    );
}
