//! 用户手动检查界面时，只向本管理器正在托管的单一 Codex 主页面查询布局。
use codex_plus_core::{bridge, cdp};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
enum Shell { Rail, Classic, Unknown }

#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
enum Indicator { NoPortal, NotDetected, Hidden, Obstructed, Visible }

#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    shell: Shell,
    change_indicator: Indicator,
    settings_open: bool,
}

fn main_target(targets: &[cdp::CdpTarget]) -> Option<&cdp::CdpTarget> {
    let mut pages = targets.iter().filter(|target| {
        cdp::is_injectable_page_target(target)
            && target.url.split(['?', '#']).next() == Some("app://-/index.html")
            && !cdp::is_avatar_overlay_page_target(target)
            && !cdp::is_quick_chat_page_target(target)
    });
    let page = pages.next()?;
    pages.next().is_none().then_some(page)
}

fn snapshot(result: &Value) -> Option<Value> {
    // 页面结果只接收固定枚举和布尔值，报错、额外字段等都不进入可复制的报告。
    let value = result.pointer("/result/result/value")?;
    let data = Snapshot::deserialize(value).ok()?;
    Some(json!(data))
}

async fn inspect() -> Option<Value> {
    let session = codex_plus_launcher::session_snapshot();
    if !session.owned || !session.ready {
        return None;
    }
    let port = session.debug_port?;
    let targets = cdp::list_targets(port).await.ok()?;
    let url = main_target(&targets)?.web_socket_debugger_url.as_deref()?;
    cdp::validate_cdp_websocket_url(url, port).ok()?;
    let result = bridge::evaluate_script_return_by_value(url, include_str!("layout_snapshot.js"))
        .await
        .ok()?;
    snapshot(&result)
}

pub(crate) async fn collect() -> Value {
    tokio::time::timeout(Duration::from_secs(2), inspect())
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({"status": "unavailable"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_returns_layout_flags() {
        let mut data = json!({"result":{"result":{"value":{
            "shell":"classic", "changeIndicator":"hidden", "settingsOpen":false,
            "title":"private", "url":"private"
        }}}});
        let report = snapshot(&data).unwrap();
        assert_eq!(report["changeIndicator"], "hidden");
        assert!(!report.to_string().contains("private"));
        data["result"]["result"]["value"]["shell"] = json!("unexpected");
        assert_eq!(snapshot(&data), None);
    }

    #[test]
    fn rejects_unrelated_and_ambiguous_pages() {
        let page = |url: &str| cdp::CdpTarget {
            id: "fixture".into(), target_type: "page".into(), title: String::new(),
            url: url.into(), web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/fixture".into()),
        };
        let main = page("app://-/index.html?hostId=local");
        let web = page("https://example.test/index.html");
        assert!(main_target(std::slice::from_ref(&web)).is_none());
        assert!(main_target(&[main.clone(), web]).is_some());
        assert!(main_target(&[main.clone(), main]).is_none());
    }
}
