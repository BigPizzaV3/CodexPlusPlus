//! 管理器面板使用独立文档响应，避免 WebView2 将主窗口的脚本策略继承到 srcdoc（#3978）。
//! 地址只引用已通过清单校验的内存文档，首次 GET 即取走，不能用 URL 访问包内文件。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::http::{Method, Request, Response, StatusCode};

const PANEL_CSP: &str = "default-src 'none'; form-action 'none'; base-uri 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; media-src data: blob:";
const MAX_PENDING: usize = 32;
const DOCUMENT_TTL: Duration = Duration::from_secs(60);

#[derive(serde::Deserialize)]
pub(crate) struct PanelInit {
    id: String,
    bootstrap: String,
    dark: bool,
}

#[derive(Default)]
pub(crate) struct PanelDocuments(Mutex<HashMap<String, (Instant, String)>>);

impl PanelDocuments {
    pub(crate) fn prepare(&self, init: PanelInit, html: &str) -> Result<(), String> {
        if init.id.len() != 32 || !init.id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("无效的面板文档标识".into());
        }
        let theme = if init.dark { "dark" } else { "light" };
        // 可信前缀在所有拓展字节之前，兼容完整 HTML、片段及带伪 head 的注释。
        let document = format!(
            r#"<!doctype html><html data-theme="{theme}"><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="{PANEL_CSP}"><script>{}</script>{html}</head></html>"#,
            init.bootstrap
        );
        let mut pending = self.0.lock().unwrap_or_else(|error| error.into_inner());
        pending.retain(|_, (created, _)| created.elapsed() < DOCUMENT_TTL);
        if pending.len() >= MAX_PENDING || pending.contains_key(&init.id) {
            return Err("面板文档暂不可用，请重新打开".into());
        }
        pending.insert(init.id, (Instant::now(), document));
        Ok(())
    }

    pub(crate) fn serve(&self, label: &str, request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
        let uri = request.uri();
        let response = Response::builder()
            .header("Cache-Control", "no-store")
            .header("Referrer-Policy", "no-referrer")
            .header("X-Content-Type-Options", "nosniff")
            .header(
                "Content-Security-Policy",
                format!("{PANEL_CSP}; sandbox allow-scripts allow-forms"),
            );
        if label == crate::MAIN_WINDOW_LABEL
            && request.method() == Method::GET
            && uri.scheme_str() == Some("cpp-panel")
            && uri
                .authority()
                .is_some_and(|authority| authority.as_str() == "localhost")
            && uri.query().is_none()
            && let Some(id) = uri.path().strip_prefix('/')
            && let Some((created, document)) =
                self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(id)
            && created.elapsed() < DOCUMENT_TTL
        {
            return response
                .header("Content-Type", "text/html; charset=utf-8")
                .body(document.into_bytes())
                .expect("static panel headers");
        }
        response
            .status(StatusCode::NOT_FOUND)
            .body(Vec::new())
            .expect("static panel headers")
    }
}

/// 切换页面或卸载时，回收尚未来得及发起 GET 的文档。
#[tauri::command]
pub(crate) fn discard_extension_panel(documents: tauri::State<'_, PanelDocuments>, id: String) {
    documents
        .0
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&id);
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef";

    fn init() -> PanelInit {
        PanelInit {
            id: ID.into(),
            bootstrap: "window.codexPlusManager = {};".into(),
            dark: true,
        }
    }

    #[test]
    fn panel_csp_and_bridge_precede_all_extension_markup() {
        let documents = PanelDocuments::default();
        let request = Request::get(format!("cpp-panel://localhost/{ID}"))
            .body(vec![])
            .unwrap();
        for html in [
            "<!doctype html><html><head><title>x</title></head><body>面板</body></html>",
            "<!-- <head> --><html><body>内容</body></html>",
            "<script>const bait = '<head>';</script><p>片段</p>",
        ] {
            documents.prepare(init(), html).unwrap();
            let response = documents.serve("main", &request);
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["cache-control"], "no-store");
            assert_eq!(
                response.headers()["content-type"],
                "text/html; charset=utf-8"
            );
            let csp = response.headers()["content-security-policy"]
                .to_str()
                .unwrap();
            for directive in [
                "default-src 'none'",
                "script-src 'unsafe-inline'",
                "form-action 'none'",
                "base-uri 'none'",
                "sandbox allow-scripts allow-forms",
            ] {
                assert!(csp.split("; ").any(|item| item == directive));
            }
            assert!(!csp.contains("connect-src"));
            let page = std::str::from_utf8(response.body()).unwrap();
            assert!(page.starts_with(
                r#"<!doctype html><html data-theme="dark"><head><meta charset="utf-8">"#
            ));
            assert!(page.find(PANEL_CSP).unwrap() < page.find("window.codexPlusManager").unwrap());
            assert!(page.find("window.codexPlusManager").unwrap() < page.find(html).unwrap());
        }
    }

    #[test]
    fn only_the_main_window_can_consume_one_exact_unexpired_panel_url() {
        let documents = PanelDocuments::default();
        documents.prepare(init(), "panel").unwrap();
        assert!(documents.prepare(init(), "replacement").is_err());
        let url = format!("cpp-panel://localhost/{ID}");
        let consume = |label, request| documents.serve(label, &request).status();
        for invalid in [
            format!("{url}?again"),
            format!("{url}/other"),
            format!("cpp-panel://elsewhere/{ID}"),
        ] {
            assert_eq!(
                consume("main", Request::get(invalid).body(vec![]).unwrap()),
                404
            );
        }
        assert_eq!(
            consume("main", Request::post(&url).body(vec![]).unwrap()),
            404
        );
        let get = || Request::get(&url).body(vec![]).unwrap();
        assert_eq!(consume("tray", get()), 404);
        assert_eq!(consume("main", get()), 200);
        assert_eq!(consume("main", get()), 404);
        documents.prepare(init(), "expired").unwrap();
        documents.0.lock().unwrap().get_mut(ID).unwrap().0 -= DOCUMENT_TTL;
        assert_eq!(consume("main", get()), 404);
    }
}
