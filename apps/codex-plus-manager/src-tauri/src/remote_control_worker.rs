//! 多开窗口把远程控制请求交回唯一持有监听服务的管理器。

use std::io::{self, BufRead, BufReader, Write};
use std::process::Child;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use serde_json::{Value, json};

type Reply = Result<Value, String>;

pub(crate) fn serve(child: &mut Child) {
    let requests = BufReader::new(child.stdout.take().expect("worker stdout is piped"));
    let replies = child.stdin.take().expect("worker stdin is piped");
    std::thread::spawn(move || {
        if let Err(error) = serve_requests(
            requests,
            replies,
            codex_plus_core::remote_control::bridge_route,
        ) {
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

pub(crate) fn register_route() {
    // 同一根管道上一次只发一条请求，保证轮询与开关动作拿到各自的回复。
    let channel = Arc::new(Mutex::new((io::stdin(), io::stdout())));
    codex_plus_core::routes::register_host_route(
        "/remote-control",
        Arc::new(move |payload| {
            let channel = channel.clone();
            Box::pin(async move {
                tokio::task::spawn_blocking(move || {
                    let mut channel = channel.lock().expect("remote-control channel lock");
                    let (replies, requests) = &mut *channel;
                    request(&mut replies.lock(), requests, &payload)
                        .context("无法通过多开进程连接远程控制宿主")?
                        .map_err(anyhow::Error::msg)
                })
                .await?
            })
        }),
    );
}

fn serve_requests(
    mut requests: impl BufRead,
    mut replies: impl Write,
    dispatch: impl Fn(&Value) -> anyhow::Result<Value>,
) -> anyhow::Result<()> {
    let mut line = String::new();
    while requests.read_line(&mut line)? != 0 {
        let payload = serde_json::from_str(&line)?;
        let reply: Reply = dispatch(&payload).map_err(|error| error.to_string());
        serde_json::to_writer(&mut replies, &reply)?;
        replies.write_all(b"\n")?;
        replies.flush()?;
        line.clear();
    }
    Ok(())
}

fn request(
    replies: &mut impl BufRead,
    requests: &mut impl Write,
    payload: &Value,
) -> anyhow::Result<Reply> {
    serde_json::to_writer(&mut *requests, payload)?;
    requests.write_all(b"\n")?;
    requests.flush()?;
    let mut line = String::new();
    anyhow::ensure!(replies.read_line(&mut line)? != 0, "管理器已关闭连接");
    Ok(serde_json::from_str(&line)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_round_trips_status_and_action_errors_over_parent_pipes() {
        let (requests, mut worker_output) = io::pipe().unwrap();
        let (worker_input, replies) = io::pipe().unwrap();
        let mut worker_input = BufReader::new(worker_input);
        let manager = std::thread::spawn(move || {
            serve_requests(BufReader::new(requests), replies, |payload| {
                match payload["action"].as_str() {
                    Some("status") => Ok(json!({ "status": "ok", "lan": { "port": 1234 } })),
                    _ => anyhow::bail!("action rejected"),
                }
            })
            .unwrap();
        });
        assert_eq!(
            request(
                &mut worker_input,
                &mut worker_output,
                &json!({ "action": "status" })
            )
            .unwrap(),
            Ok(json!({ "status": "ok", "lan": { "port": 1234 } })),
        );
        assert_eq!(
            request(
                &mut worker_input,
                &mut worker_output,
                &json!({ "action": "bad" })
            )
            .unwrap(),
            Err("action rejected".into()),
        );
        drop(worker_output);
        manager.join().unwrap();
    }

    #[test]
    fn worker_reports_closed_parent_reply_pipe() {
        let (input, replies) = io::pipe().unwrap();
        drop(replies);
        let error = request(
            &mut BufReader::new(input),
            &mut Vec::new(),
            &json!({ "action": "status" }),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "管理器已关闭连接");
    }
}
