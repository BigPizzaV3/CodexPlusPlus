//! 管理器主窗口主动请求时，只从当前桌面实例的原生侧栏读取已渲染的 ChatGPT 条目。
//! 只返回索引字段，不接收前端指定的端口、脚本或目标地址，不对 ChatGPT 网页执行脚本。
use super::{IndexRow, valid_id};
use crate::cdp::{self, CdpTarget};
use crate::status::StatusStore;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

const SIDEBAR: &str = include_str!("../../assets/chatgpt-sidebar.js");

fn main_page(targets: &[CdpTarget], port: u16) -> Result<&CdpTarget> {
    let mut matching = targets.iter().filter(|t| cdp::is_ready_codex_app_target(t, port));
    let page = matching.next().context("missing desktop")?;
    ensure!(matching.next().is_none() && !page.id.is_empty(), "ambiguous desktop");
    let url = reqwest::Url::parse(page.web_socket_debugger_url.as_deref().context("missing page")?)?;
    ensure!(
        url.path() == format!("/devtools/page/{}", page.id)
            && url.username().is_empty() && url.password().is_none()
            && url.query().is_none() && url.fragment().is_none(),
        "unexpected desktop endpoint"
    );
    Ok(page)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    title: String,
}

fn index(data: Value) -> Result<Vec<IndexRow>> {
    ensure!(data.as_array().is_some_and(|items| items.len() <= 500), "invalid sidebar");
    let entries: Vec<Entry> = serde_json::from_value(data)?;
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for Entry { id, title } in entries {
        ensure!(valid_id(&id) && title.chars().count() <= 256, "invalid sidebar entry");
        if seen.insert(id.clone()) {
            rows.push(IndexRow {
                conversation_id: id,
                title: Some(title.trim().to_owned()),
                update_time: None,
                is_archived: None,
            });
        }
    }
    Ok(rows)
}

fn running(status: &StatusStore) -> Result<(u16, u64)> {
    let launch = status.load_latest()?.context("no launch")?;
    ensure!(launch.status == "running", "desktop not running");
    Ok((launch.debug_port.context("no port")?, launch.started_at_ms))
}

async fn collect(status: &StatusStore) -> Result<Vec<IndexRow>> {
    let start = running(status)?;
    let port = start.0;
    let browser_id = cdp::browser_identity(port).await?.browser_id()?;
    let targets = cdp::list_targets(port).await?;
    let page = main_page(&targets, port)?;
    let socket = page.web_socket_debugger_url.as_deref().context("missing page")?;
    let mut response = crate::bridge::evaluate_script_return_by_value(socket, SIDEBAR).await?;

    // 启动记录、调试实例或页面在读取期间变化时，不能把上一个窗口的数据合进来。
    let live = cdp::list_targets(port).await?;
    ensure!(
        main_page(&live, port)?.id == page.id
            && cdp::browser_identity(port).await?.browser_id()? == browser_id
            && running(status)? == start,
        "desktop changed"
    );
    let data = response.pointer_mut("/result/result/value").context("missing sidebar")?.take();
    index(data)
}

pub async fn read_desktop_sidebar() -> Result<Vec<IndexRow>> {
    tokio::time::timeout(Duration::from_secs(6), collect(&StatusStore::default()))
        .await.context("desktop unavailable")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requires_one_matching_desktop_target_and_rejects_web_tabs_and_side_windows() {
        let target = |id: &str, url: &str, port| CdpTarget {
            id: id.into(), title: "ChatGPT".into(), url: url.into(), target_type: "page".into(),
            web_socket_debugger_url: Some(format!("ws://127.0.0.1:{port}/devtools/page/{id}")),
        };
        let mut pages = vec![
            target("web", "https://chatgpt.com/c/00000000", 9229),
            target("other", "app://-/index.html", 9230),
            target("quick", "app://-/index.html?initialRoute=%2Fchatgpt%2Fquick-chat", 9229),
            target("dictation", "app://-/index.html?initialRoute=%2Fglobal-dictation", 9229),
        ];
        assert!(main_page(&pages, 9229).is_err());
        pages.push(target("main", "app://-/index.html", 9229));
        assert_eq!(main_page(&pages, 9229).unwrap().id, "main");
        pages.push(target("second", "app://-/index.html", 9229));
        assert!(main_page(&pages, 9229).is_err());
        pages.pop();
        pages.last_mut().unwrap().id = "different".into();
        assert!(main_page(&pages, 9229).is_err());
    }

    #[tokio::test]
    async fn a_window_change_during_import_discards_the_entire_read() {
        use futures_util::{SinkExt, StreamExt};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_tungstenite::tungstenite::Message;

        let temp = tempfile::tempdir().unwrap();
        let store = StatusStore::new(temp.path().join("status.json"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        store.save_latest(&crate::status::LaunchStatus {
            status: "running".into(), debug_port: Some(port), started_at_ms: 1, ..Default::default()
        }).unwrap();
        let server = async {
            for changed in [false, true] {
                for stage in 0..5 {
                    let (mut peer, _) = listener.accept().await.unwrap();
                    if stage == 2 {
                        let mut socket = tokio_tungstenite::accept_async(peer).await.unwrap();
                        let msg = socket.next().await.unwrap().unwrap().into_text().unwrap();
                        let request: Value = serde_json::from_str(&msg).unwrap();
                        assert_eq!(request["method"], "Runtime.evaluate");
                        assert_eq!(request["params"]["expression"], SIDEBAR);
                        assert_eq!(request["params"]["returnByValue"], true);
                        let result = json!({"id":request["id"], "result":{"result":{"value":[
                            {"id":"demo-1234", "title":"local"}
                        ]}}});
                        socket.send(Message::text(result.to_string())).await.unwrap();
                        continue;
                    }
                    let data = if stage == 0 || stage == 4 {
                        let browser = if stage == 4 && changed { "restarted" } else { "original" };
                        json!({"Browser":"desktop", "webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/browser/{browser}")})
                    } else {
                        // Recreating the auxiliary page during a read must not invalidate the main page.
                        let dictation = format!("dictation-{stage}");
                        json!([
                            {"type":"page", "id":dictation, "url":"app://-/index.html?initialRoute=%2Fglobal-dictation",
                             "webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/{dictation}")},
                            {"type":"page", "id":"main", "url":"app://-/index.html",
                             "webSocketDebuggerUrl":format!("ws://127.0.0.1:{port}/devtools/page/main")}
                        ])
                    }.to_string();
                    let mut request = [0; 4096];
                    assert!(peer.read(&mut request).await.unwrap() > 0);
                    let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len());
                    peer.write_all(reply.as_bytes()).await.unwrap();
                }
            }
        };
        let check = async {
            let first = collect(&store).await.unwrap();
            assert_eq!(first[0].conversation_id, "demo-1234");
            assert!(collect(&store).await.is_err());
        };
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(server, check) }).await.unwrap();
    }

    #[test]
    fn metadata_only_with_bounded_batch_and_no_invented_activity() {
        let row = json!({"id":"abcd-1234","title":"  讨论  "});
        let data = index(json!([row, row])).unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0].title.as_deref(), Some("讨论"));
        assert_eq!(data[0].update_time, None);
        assert_eq!(data[0].is_archived, None);
        assert!(index(json!([{"id":"abcd-1234","title":"a","body":"none"}])).is_err());
        assert!(index(json!([{"id":"abcd/1234","title":"a"}])).is_err());
        assert!(index(json!([{"id":"abcd-1234","title":"a".repeat(257)}])).is_err());
        assert!(index(Value::Array(vec![row; 501])).is_err());
        assert!(index(Value::Null).is_err());
    }
}
