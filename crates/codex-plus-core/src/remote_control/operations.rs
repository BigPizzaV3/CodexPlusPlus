//! 手机和网页共用的会话操作。前端只提交业务字段，不接收 RPC 名、配置覆盖或额外权限。
use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, bail, ensure};
use serde_json::{Value, json};

use super::native::Desktop;
use super::service::RemoteService;
use super::sidecar::Sidecar;

/// 一次操作固定在同一执行器上，避免校验和写入分别命中两个进程。
pub(super) enum Executor {
    Native(Desktop),
    Background(Arc<Sidecar>),
}

impl Executor {
    pub(super) async fn call(&self, method: &'static str, args: Value) -> anyhow::Result<Value> {
        match self {
            Self::Native(desktop) => desktop.call("operation", json!({"method":method,"args":args})).await?
                .context("桌面连接已变化，请刷新后重试") ,
            Self::Background(sidecar) => sidecar.call(method, args).await,
        }
    }

    pub(super) async fn thread(&self, id: &str) -> anyhow::Result<Value> {
        let result = self.call("thread/read", json!({"threadId":id,"includeTurns":false})).await?;
        let thread = &result["thread"];
        ensure!(thread["id"] == id && thread["ephemeral"] != true, "找不到可操作的本机会话");
        Ok(thread.clone())
    }

    async fn queue(&self, id: &str) -> anyhow::Result<Vec<Value>> {
        let mut rows = Vec::new();
        let mut cursor = Value::Null;
        loop {
            let result = self.call("thread/queue/list", json!({"threadId":id,"limit":100,"cursor":cursor})).await?;
            let page = result["data"].as_array().context("队列响应格式错误")?;
            rows.extend(page.iter().map(queue_item));
            let next = &result["nextCursor"];
            if next.is_null() { return Ok(rows); }
            ensure!(!page.is_empty() && next != &cursor && rows.len() < 1000, "队列分页异常");
            cursor = next.clone();
        }
    }
}

fn queue_item(item: &Value) -> Value {
    let input = item["input"].as_array().map(Vec::as_slice).unwrap_or_default();
    let editable = input.len() == 1 && input[0]["type"] == "text" && input[0]["text"].is_string()
        && ["text_elements", "textElements"].iter().all(|key| input[0][key].as_array().is_none_or(Vec::is_empty));
    let text = input.iter().map(|i| i["text"].as_str().unwrap_or("[附件]")).collect::<Vec<_>>().join("\n");
    json!({"id":item["id"],"text":text,"editable":editable})
}

pub(super) fn receipt(value: &Value) -> Value {
    match value["revision"].as_str() {
        Some(rev) if !rev.is_empty() => json!({"revision":rev,"unread":!value["firstUnread"].is_null()}),
        _ => Value::Null,
    }
}

fn field<'a>(body: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    body[key].as_str().map(str::trim).filter(|v| !v.is_empty()).with_context(|| format!("缺少 {key}"))
}

fn queue_mutation(id: &str, body: &Value, current: &[Value]) -> anyhow::Result<(&'static str, Value)> {
    let input = || -> anyhow::Result<Value> { Ok(json!([{"type":"text", "text":field(body, "text")?, "text_elements":[]}])) };
    let selected = || -> anyhow::Result<&Value> {
        let target = field(body, "id")?;
        current.iter().find(|item| item["id"] == target).context("队列已变化，请刷新")
    };
    Ok(match field(body, "action")? {
        "add" => ("thread/queue/add", json!({"threadId":id,"input":input()?,"clientUserMessageId":uuid::Uuid::new_v4().to_string()})),
        "update" => {
            let item = selected()?;
            ensure!(item["editable"] == true, "仅支持编辑纯文本排队消息");
            ("thread/queue/update", json!({"threadId":id,"queuedSubmissionId":item["id"],"input":input()?}))
        }
        "delete" => ("thread/queue/delete", json!({"threadId":id,"queuedSubmissionId":selected()?["id"]})),
        "start" => ("thread/queue/start", json!({"threadId":id,"queuedSubmissionId":selected()?["id"]})),
        "reorder" => {
            let ids = body["ids"].as_array().context("缺少队列顺序")?;
            let members: HashSet<_> = current.iter().filter_map(|v| v["id"].as_str()).collect();
            let next: HashSet<_> = ids.iter().filter_map(Value::as_str).collect();
            ensure!(!ids.is_empty() && members == next && ids.len() == next.len() && ids.len() == current.len(), "队列已变化，请刷新");
            ("thread/queue/reorder", json!({"threadId":id,"queuedSubmissionIds":ids}))
        }
        _ => bail!("不支持的队列操作"),
    })
}

impl RemoteService {
    pub(super) async fn executor(&self, id: Option<&str>) -> anyhow::Result<Executor> {
        let desktop = match id { Some(id) => self.desktop_for(id).await, None => self.desktop().await };
        if let Some(desktop) = desktop {
            if desktop.call("probe", json!({})).await? == Some(Value::Bool(true)) { return Ok(Executor::Native(desktop)); }
        }
        Ok(Executor::Background(self.sidecar().await?))
    }

    pub(super) async fn set_read_state(&self, id: &str, body: &Value) -> anyhow::Result<Value> {
        let revision = field(body, "revision")?;
        let unread = body["unread"].as_bool().context("缺少已读状态")?;
        let op = if unread { "unread" } else { "read" };
        let executor = self.executor(Some(id)).await?;
        // 冲突必须返回给发起设备，不重读版本再写，避免清掉用户尚未看过的消息。
        let result = executor.call("thread/readState/update", json!({"threadId":id,"operation":{"type":op},"expectedRevision":revision})).await?;
        Ok(receipt(&result["readState"]))
    }

    pub(super) async fn queue_operation(&self, id: &str, mutation: Option<&Value>) -> anyhow::Result<Value> {
        let executor = self.executor(Some(id)).await?;
        if let Some(body) = mutation {
            // 入队在空闲时可能立即触发执行。没有桌面订阅时不能留下无人接收审批的轮次。
            ensure!(matches!(executor, Executor::Native(_)), "请先连接桌面 Codex 再管理队列");
            let thread = executor.thread(id).await?;
            let current = executor.queue(id).await?;
            let (method, params) = queue_mutation(id, body, &current)?;
            if matches!(method, "thread/queue/add" | "thread/queue/start") && thread.pointer("/status/type").and_then(Value::as_str) == Some("notLoaded") {
                executor.call("thread/resume", json!({"threadId":id,"excludeTurns":true})).await?;
            }
            let result = executor.call(method, params).await?;
            ensure!(result.get("deleted") != Some(&Value::Bool(false)), "排队消息已经被处理");
            if method == "thread/queue/add" {
                if let Some(text) = body["text"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    self.maybe_apply_auto_title(id, text, &[]).await;
                }
            }
        }
        let items = executor.queue(id).await.context("未能读取队列，请刷新确认，不要重复提交")?;
        Ok(json!({"items":items}))
    }

    pub(super) async fn thread_action(&self, id: &str, body: &Value) -> anyhow::Result<Value> {
        let action = field(body, "action")?;
        let executor = self.executor(Some(id)).await?;
        let thread = executor.thread(id).await?;
        let running = thread.pointer("/status/type").and_then(Value::as_str) == Some("active");
        match action {
            "rename" => {
                let name = field(body, "name")?;
                ensure!(name.chars().count() <= 200, "标题不能超过 200 个字符");
                self.cancel_auto_title(id);
                executor.call("thread/name/set", json!({"threadId":id,"name":name})).await?;
                self.changes.notify([id.to_string()]);
            }
            "fork" => {
                let response = executor.call("thread/fork", json!({"threadId":id,"excludeTurns":true})).await?;
                let fork = response.pointer("/thread/id").and_then(Value::as_str).context("未收到分叉会话 ID，请刷新确认")?;
                if let Executor::Background(sidecar) = executor { sidecar.release(fork).await?; }
                self.changes.notify([fork.to_string()]);
                return Ok(json!({"threadId":fork}));
            }
            "archive" | "unarchive" => {
                ensure!(!running, "会话正在运行，请先停止");
                let method = if action == "archive" { "thread/archive" } else { "thread/unarchive" };
                executor.call(method, json!({"threadId":id})).await?;
                if action == "archive" {
                    self.cancel_auto_title(id);
                }
                self.changes.notify([id.to_string()]);
            }
            "compact" | "revert" => {
                ensure!(matches!(executor, Executor::Native(_)), "请先连接桌面 Codex 再操作");
                ensure!(!running, "会话正在运行，请先停止");
                if action == "revert" {
                    let before = field(body,"beforeTurnId")?;
                    let expected = field(body,"expectedLastTurnId")?;
                    let latest = executor.call("thread/turns/list", json!({"threadId":id,"sortDirection":"desc","limit":1,"itemsView":"notLoaded"})).await?;
                    ensure!(latest.pointer("/data/0/id").and_then(Value::as_str) == Some(expected), "会话已变化，请刷新后重新确认回退");
                    executor.call("thread/revert", json!({"threadId":id,"beforeTurnId":before})).await?;
                    self.changes.notify([id.to_string()]);
                } else {
                    if thread.pointer("/status/type").and_then(Value::as_str) == Some("notLoaded") {
                        executor.call("thread/resume", json!({"threadId":id,"excludeTurns":true})).await?;
                    }
                    executor.call("thread/compact/start", json!({"threadId":id})).await?;
                }
            }
            _ => bail!("不支持的会话操作"),
        }
        Ok(json!({"ok":true}))
    }
}
