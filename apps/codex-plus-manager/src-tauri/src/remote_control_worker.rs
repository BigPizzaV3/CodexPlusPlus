//! 多开窗口把远程控制和微信连接请求交回持有运行状态的管理器。

use std::io::{self, BufRead, BufReader, Read, Write};
use std::time::Duration;

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

const FRAME_PREFIX: &[u8] = b"codex-plus-remote-control-v1 ";
const MAX_FRAME_BYTES: usize = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

type Reply = Result<Value, String>;

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Route {
    Control,
    Robots,
    Weixin,
    UserScriptsChanged { published_changed: bool },
}

const HOST_ROUTES: [(&str, Route); 3] = [
    ("/remote-control", Route::Control),
    ("/remote-control/robots", Route::Robots),
    (codex_plus_core::connect::page::BRIDGE_ROUTE, Route::Weixin),
];

#[derive(Serialize, Deserialize)]
struct RequestFrame {
    id: u64,
    route: Route,
    payload: Value,
}

#[derive(Debug, Serialize, Deserialize)]
struct ReplyFrame {
    id: u64,
    result: Reply,
}

struct PendingRequest {
    route: Route,
    payload: Value,
    reply: oneshot::Sender<anyhow::Result<Reply>>,
}

pub(crate) fn serve(requests: io::PipeReader, replies: io::PipeWriter) {
    std::thread::spawn(move || {
        let result = serve_requests(
            BufReader::new(requests),
            replies,
            |route, payload| match route {
                Route::Control => codex_plus_core::remote_control::bridge_route(payload),
                Route::Robots => tauri::async_runtime::block_on(
                    codex_plus_core::remote_control::robots_bridge_route(payload),
                ),
                Route::Weixin => tauri::async_runtime::block_on(
                    crate::weixin_connect_bridge::bridge_request(payload.clone()),
                ),
                Route::UserScriptsChanged { published_changed } => {
                    codex_plus_core::user_scripts::notify_user_scripts_changed(published_changed);
                    Ok(Value::Null)
                }
            },
        );
        if let Err(error) = result {
            if !error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
            {
                let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                    "manager.remote_control_worker_bridge_failed",
                    json!({ "message": error.to_string() }),
                );
            }
        }
    });
}

pub(crate) fn register_routes() -> anyhow::Result<()> {
    let (replies, requests) = codex_plus_core::multi_worker::detach_remote_control_stdio()
        .context("无法隔离多开 worker 的远程控制管道")?;
    let (sender, receiver) = mpsc::channel(8);
    std::thread::spawn(move || forward_requests(receiver, BufReader::new(replies), requests));
    for (path, route) in HOST_ROUTES {
        let sender = sender.clone();
        codex_plus_core::routes::register_host_route(
            path,
            std::sync::Arc::new(move |payload| {
                let sender = sender.clone();
                Box::pin(async move {
                    // 微信二维码接口自身最多等待 40 秒。
                    let timeout = match (route, payload["action"].as_str()) {
                        (Route::Weixin, Some("qrStart" | "qrStatus")) => Duration::from_secs(45),
                        _ => REQUEST_TIMEOUT,
                    };
                    call(&sender, route, payload, timeout).await
                })
            }),
        );
    }
    // 复用父进程管道，只转发失效信号。没有页面可调用的新路由。
    codex_plus_core::user_scripts::on_user_scripts_changed(move |published_changed| {
        let sender = sender.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(error) = call(&sender, Route::UserScriptsChanged { published_changed }, Value::Null, REQUEST_TIMEOUT).await {
                eprintln!("通知管理器刷新多开拓展状态失败：{error:#}");
            }
        });
    });
    Ok(())
}

async fn call(
    sender: &mpsc::Sender<PendingRequest>,
    route: Route,
    payload: Value,
    timeout: Duration,
) -> anyhow::Result<Value> {
    let (reply, response) = oneshot::channel();
    sender
        .try_send(PendingRequest {
            route,
            payload,
            reply,
        })
        .map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => anyhow::anyhow!("远程控制宿主请求队列已满"),
            mpsc::error::TrySendError::Closed(_) => anyhow::anyhow!("远程控制宿主连接已关闭"),
        })?;
    tokio::time::timeout(timeout, response)
        .await
        .context("等待远程控制宿主响应超时")?
        .context("远程控制宿主连接已关闭")??
        .map_err(anyhow::Error::msg)
}

fn forward_requests(
    mut pending: mpsc::Receiver<PendingRequest>,
    mut replies: impl BufRead,
    mut requests: impl Write,
) {
    // 始终读完当前请求的回复，即使调用方超时，也不会把旧回复交给下一条请求。
    let mut id = 0;
    while let Some(PendingRequest {
        route,
        payload,
        reply,
    }) = pending.blocking_recv()
    {
        if reply.is_closed() {
            continue;
        }
        id += 1;
        let frame = RequestFrame { id, route, payload };
        let encoded = match encode_frame(&frame) {
            Ok(encoded) => encoded,
            Err(error) => {
                let _ = reply.send(Err(error));
                continue;
            }
        };
        let result = exchange(&mut replies, &mut requests, frame.id, &encoded)
            .context("无法通过多开进程连接远程控制宿主");
        let failed = result.is_err();
        let _ = reply.send(result);
        if failed {
            // 部分写入或协议错误后不可重用连接，也不能自动重试可能已生效的动作。
            break;
        }
    }
}

fn serve_requests(
    mut requests: impl BufRead,
    mut replies: impl Write,
    dispatch: impl Fn(Route, &Value) -> anyhow::Result<Value>,
) -> anyhow::Result<()> {
    while let Some(RequestFrame { id, route, payload }) = read_frame(&mut requests)? {
        let result = dispatch(route, &payload).map_err(|error| error.to_string());
        let frame = encode_frame(&ReplyFrame { id, result }).or_else(|error| {
            encode_frame(&ReplyFrame {
                id,
                result: Err(error.to_string()),
            })
        })?;
        write_frame(&mut replies, &frame)?;
    }
    Ok(())
}

fn encode_frame(frame: &impl Serialize) -> anyhow::Result<Vec<u8>> {
    let body = serde_json::to_vec(frame)?;
    ensure!(
        FRAME_PREFIX.len() + body.len() + 1 <= MAX_FRAME_BYTES,
        "远程控制消息超过单帧大小限制"
    );
    Ok(body)
}

fn write_frame(writer: &mut impl Write, body: &[u8]) -> io::Result<()> {
    writer.write_all(FRAME_PREFIX)?;
    writer.write_all(body)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn read_frame<T: DeserializeOwned>(reader: &mut impl BufRead) -> anyhow::Result<Option<T>> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut *reader)
            .take(MAX_FRAME_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(None);
        }
        if let Some(body) = line.strip_prefix(FRAME_PREFIX) {
            ensure!(
                line.len() <= MAX_FRAME_BYTES,
                "远程控制消息超过单帧大小限制"
            );
            ensure!(line.ends_with(b"\n"), "远程控制消息不完整");
            return Ok(Some(serde_json::from_slice(body)?));
        }
        if !line.ends_with(b"\n") {
            reader.skip_until(b'\n')?;
        }
    }
}

fn exchange(
    replies: &mut impl BufRead,
    requests: &mut impl Write,
    id: u64,
    body: &[u8],
) -> anyhow::Result<Reply> {
    write_frame(requests, body)?;
    let reply: ReplyFrame = read_frame(replies)?.context("管理器已关闭连接")?;
    ensure!(reply.id == id, "远程控制回复编号不匹配");
    Ok(reply.result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn routes_status_robots_weixin_and_action_errors_over_parent_pipes() {
        let (requests, worker_output) = io::pipe().unwrap();
        let (worker_input, replies) = io::pipe().unwrap();
        let manager = std::thread::spawn(move || {
            serve_requests(BufReader::new(requests), replies, |route, payload| {
                match (route, payload["action"].as_str()) {
                    (Route::Control, Some("status")) => Ok(json!({ "lan": { "port": 1234 } })),
                    (Route::Robots, Some("status")) => Ok(json!({ "dingtalk": {}, "feishu": {} })),
                    (Route::Weixin, Some("state")) => Ok(json!({"connection": {"state": "running"}})),
                    (Route::UserScriptsChanged { published_changed }, None) if payload.is_null() => Ok(Value::Bool(published_changed)),
                    _ => anyhow::bail!("action rejected"),
                }
            })
            .unwrap();
        });
        let (sender, receiver) = mpsc::channel(8);
        let worker = std::thread::spawn(move || {
            forward_requests(receiver, BufReader::new(worker_input), worker_output);
        });
        let status = json!({ "action": "status" });
        for published_changed in [false, true] {
            assert_eq!(call(&sender, Route::UserScriptsChanged { published_changed }, Value::Null, REQUEST_TIMEOUT)
                .await.unwrap(), published_changed);
        }
        assert_eq!(
            call(&sender, Route::Control, status.clone(), REQUEST_TIMEOUT)
                .await
                .unwrap(),
            json!({ "lan": { "port": 1234 } }),
        );
        assert_eq!(
            call(&sender, Route::Robots, status, REQUEST_TIMEOUT)
                .await
                .unwrap(),
            json!({ "dingtalk": {}, "feishu": {} }),
        );
        let (_, weixin) = HOST_ROUTES.into_iter().find(|(path, _)| *path == "/weixin-connect").unwrap();
        assert_eq!(
            call(&sender, weixin, json!({"action": "state"}), REQUEST_TIMEOUT)
                .await
                .unwrap(),
            json!({"connection": {"state": "running"}}),
        );
        assert_eq!(
            call(
                &sender,
                Route::Control,
                json!({ "action": "bad" }),
                REQUEST_TIMEOUT
            )
            .await
            .unwrap_err()
            .to_string(),
            "action rejected",
        );
        drop(sender);
        worker.join().unwrap();
        manager.join().unwrap();
    }

    #[test]
    fn skips_non_protocol_lines_including_oversized_logs() {
        let mut input = b"ordinary output\n{\"id\":1}\n".to_vec();
        input.extend(std::iter::repeat_n(b'x', MAX_FRAME_BYTES + 1));
        input.push(b'\n');
        let reply = ReplyFrame {
            id: 7,
            result: Ok(json!("ok")),
        };
        write_frame(&mut input, &encode_frame(&reply).unwrap()).unwrap();
        let actual: ReplyFrame = read_frame(&mut input.as_slice()).unwrap().unwrap();
        assert_eq!(actual.id, 7);
        assert_eq!(actual.result, reply.result);
    }

    #[test]
    fn rejects_oversized_protocol_lines() {
        let mut input = FRAME_PREFIX.to_vec();
        input.resize(MAX_FRAME_BYTES + 1, b'x');
        let error = read_frame::<ReplyFrame>(&mut input.as_slice()).unwrap_err();
        assert!(error.to_string().contains("单帧大小限制"));
    }

    #[test]
    fn rejects_mismatched_reply_ids_and_closed_pipes() {
        let mut input = Vec::new();
        let reply = ReplyFrame {
            id: 2,
            result: Ok(Value::Null),
        };
        write_frame(&mut input, &encode_frame(&reply).unwrap()).unwrap();
        assert_eq!(
            exchange(&mut input.as_slice(), &mut Vec::new(), 1, b"{}")
                .unwrap_err()
                .to_string(),
            "远程控制回复编号不匹配",
        );
        let (input, replies) = io::pipe().unwrap();
        drop(replies);
        assert_eq!(
            exchange(&mut BufReader::new(input), &mut Vec::new(), 1, b"{}")
                .unwrap_err()
                .to_string(),
            "管理器已关闭连接",
        );
    }

    #[tokio::test]
    async fn times_out_and_skips_cancelled_queued_requests() {
        let (sender, receiver) = mpsc::channel(1);
        let error = call(
            &sender,
            Route::Control,
            Value::Null,
            Duration::from_millis(10),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("超时"));
        drop(sender);
        let output = std::thread::spawn(move || {
            let mut output = Vec::new();
            forward_requests(receiver, io::empty(), &mut output);
            output
        })
        .join()
        .unwrap();
        assert!(output.is_empty());
    }
}
