use anyhow::{Context, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::Duration;

const CDP_HTTP_TIMEOUT: Duration = Duration::from_secs(3);
const CDP_PROBE_TIMEOUT: Duration = Duration::from_millis(300);
const CDP_PROBE_MAX_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct CdpTarget {
    pub id: String,
    #[serde(rename = "type")]
    pub target_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default, rename = "webSocketDebuggerUrl")]
    pub web_socket_debugger_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct CdpBrowserIdentity {
    #[serde(rename = "Browser")]
    pub browser: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub web_socket_debugger_url: String,
}

impl CdpBrowserIdentity {
    pub fn browser_id(&self) -> anyhow::Result<String> {
        let url = reqwest::Url::parse(&self.web_socket_debugger_url)
            .context("invalid browser WebSocket URL")?;
        let mut segments = url
            .path_segments()
            .ok_or_else(|| anyhow::anyhow!("browser WebSocket URL has no path"))?;
        match (segments.next(), segments.next(), segments.next()) {
            (Some("devtools"), Some("browser"), Some(id)) if !id.is_empty() => Ok(id.to_string()),
            _ => bail!("browser WebSocket URL has no Browser ID"),
        }
    }
}

/// Returns whether the requested loopback port exposes a CDP target list.
pub fn endpoint_available(debug_port: u16) -> bool {
    endpoint_available_with_timeout(debug_port, CDP_PROBE_TIMEOUT)
}

pub fn endpoint_available_with_timeout(debug_port: u16, timeout: Duration) -> bool {
    [
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), debug_port),
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), debug_port),
    ]
    .into_iter()
    .any(|address| probe_endpoint(address, debug_port, timeout))
}

/// 启动阶段的短探活：取消 future 即停止请求，不留下阻塞线程继续等待。
pub(crate) async fn endpoint_available_async(debug_port: u16, timeout: Duration) -> bool {
    if debug_port == 0 || timeout.is_zero() {
        return false;
    }
    let probe = async {
        let Ok(client) = reqwest::Client::builder()
            .no_proxy()
            // 给两种回环地址各留一半预算，IPv4 无响应时仍能检查 IPv6。
            // 请求下限不改变外层总预算，避免极短预算除二后变成零。
            .timeout((timeout / 2).max(Duration::from_millis(1)))
            .build()
        else {
            return false;
        };
        for url in [
            format!("http://127.0.0.1:{debug_port}/json"),
            format!("http://[::1]:{debug_port}/json"),
        ] {
            if let Ok(targets) = query_targets_response(&client, &url).await
                && targets_contain_codex_page(&targets, debug_port)
            {
                return true;
            }
        }
        false
    };
    tokio::time::timeout(timeout, probe).await.unwrap_or(false)
}

fn probe_endpoint(address: SocketAddr, debug_port: u16, timeout: Duration) -> bool {
    let Ok(mut stream) = TcpStream::connect_timeout(&address, timeout) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let request =
        format!("GET /json HTTP/1.1\r\nHost: 127.0.0.1:{debug_port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }

    let mut response = Vec::new();
    let mut chunk = [0_u8; 8192];
    while response.len() < CDP_PROBE_MAX_BYTES {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                response.extend_from_slice(&chunk[..read]);
                if response_contains_codex_target(&response, debug_port) {
                    return true;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(_) => return false,
        }
    }

    response_contains_codex_target(&response, debug_port)
}

fn response_contains_codex_target(response: &[u8], debug_port: u16) -> bool {
    if response.len() > CDP_PROBE_MAX_BYTES {
        return false;
    }
    let Some(header_end) = response.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let headers = String::from_utf8_lossy(&response[..header_end]);
    let status_ok = headers
        .lines()
        .next()
        .is_some_and(|line| line.starts_with("HTTP/") && line.contains(" 200 "));
    if !status_ok {
        return false;
    }
    let Some(body) = decode_probe_response_body(&headers, &response[header_end + 4..]) else {
        return false;
    };
    let Ok(targets) = serde_json::from_slice::<Vec<CdpTarget>>(&body) else {
        return false;
    };
    targets_contain_codex_page(&targets, debug_port)
}

fn targets_contain_codex_page(targets: &[CdpTarget], debug_port: u16) -> bool {
    targets.iter().any(|target| {
        is_injectable_page_target(target)
            // 主窗口标题会随产品名称或页面状态变化（ChatGPT 26.1201+ 标题为 ChatGPT 且 URL 可能带 query）；
            // 与注入目标选择保持一致，但仍排除 avatar-overlay / quick-chat 副窗（#3559）。
            && (is_primary_codex_page_target(target) || is_primary_codex_app_main_target(target))
            && target
                .url
                .trim()
                .to_ascii_lowercase()
                .starts_with("app://-/")
            && target
                .web_socket_debugger_url
                .as_deref()
                .is_some_and(|url| validate_cdp_websocket_url(url, debug_port).is_ok())
    })
}

// CDP 的 HTTP/1.1 响应可能使用 chunked，不能把分块长度直接交给 JSON 解析器。
fn decode_probe_response_body(headers: &str, body: &[u8]) -> Option<Vec<u8>> {
    let mut chunked = false;
    let mut content_length = None;
    for line in headers.lines().skip(1) {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("transfer-encoding") {
            if chunked || !value.trim().eq_ignore_ascii_case("chunked") {
                return None;
            }
            chunked = true;
        } else if name.trim().eq_ignore_ascii_case("content-length") {
            let length = value.trim().parse::<usize>().ok()?;
            if content_length.is_some_and(|previous| previous != length) {
                return None;
            }
            content_length = Some(length);
        }
    }
    if chunked {
        if content_length.is_some() {
            return None;
        }
        decode_probe_chunked_body(body)
    } else if let Some(length) = content_length {
        body.get(..length).map(<[u8]>::to_vec)
    } else {
        Some(body.to_vec())
    }
}

fn decode_probe_chunked_body(body: &[u8]) -> Option<Vec<u8>> {
    let mut decoded = Vec::new();
    let mut offset = 0;
    loop {
        let remaining = body.get(offset..)?;
        let line_end = remaining.windows(2).position(|window| window == b"\r\n")?;
        let size_line = std::str::from_utf8(&remaining[..line_end]).ok()?;
        let size = usize::from_str_radix(size_line.split(';').next()?.trim(), 16).ok()?;
        offset += line_end + 2;
        if size == 0 {
            // 终止块后允许 trailer，但必须读到完整的空行才算响应完整。
            loop {
                let remaining = body.get(offset..)?;
                let line_end = remaining.windows(2).position(|window| window == b"\r\n")?;
                if line_end == 0 {
                    return Some(decoded);
                }
                if !remaining[..line_end].contains(&b':') {
                    return None;
                }
                offset += line_end + 2;
            }
        }
        let chunk_end = offset.checked_add(size)?;
        let terminator_end = chunk_end.checked_add(2)?;
        if body.get(chunk_end..terminator_end)? != b"\r\n" {
            return None;
        }
        if decoded.len().checked_add(size)? > CDP_PROBE_MAX_BYTES {
            return None;
        }
        decoded.extend_from_slice(body.get(offset..chunk_end)?);
        offset = terminator_end;
    }
}

pub async fn list_targets(debug_port: u16) -> anyhow::Result<Vec<CdpTarget>> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(CDP_HTTP_TIMEOUT)
        .build()
        .context("failed to build CDP HTTP client")?;

    let urls = [
        format!("http://127.0.0.1:{debug_port}/json"),
        format!("http://[::1]:{debug_port}/json"),
    ];
    let mut errors = Vec::new();
    for url in urls {
        match query_targets_url(&client, &url, debug_port).await {
            Ok(targets) => return Ok(targets),
            Err(error) => errors.push(format!("{url}: {error:#}")),
        }
    }

    bail!(
        "failed to query CDP targets on loopback addresses: {}",
        errors.join("; ")
    )
}

pub async fn browser_identity(debug_port: u16) -> anyhow::Result<CdpBrowserIdentity> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(CDP_HTTP_TIMEOUT)
        .build()
        .context("failed to build CDP HTTP client")?;
    let urls = [
        format!("http://127.0.0.1:{debug_port}/json/version"),
        format!("http://[::1]:{debug_port}/json/version"),
    ];
    let mut errors = Vec::new();
    for url in urls {
        let result = async {
            let identity = client
                .get(&url)
                .send()
                .await
                .context("failed to query CDP browser identity")?
                .error_for_status()
                .context("CDP browser identity query failed")?
                .json::<CdpBrowserIdentity>()
                .await
                .context("failed to deserialize CDP browser identity")?;
            validate_cdp_websocket_url(&identity.web_socket_debugger_url, debug_port)?;
            identity.browser_id()?;
            anyhow::Ok(identity)
        }
        .await;
        match result {
            Ok(identity) => return Ok(identity),
            Err(error) => errors.push(format!("{url}: {error:#}")),
        }
    }
    bail!(
        "failed to query CDP browser identity on loopback addresses: {}",
        errors.join("; ")
    )
}

async fn query_targets_url(
    client: &reqwest::Client,
    url: &str,
    debug_port: u16,
) -> anyhow::Result<Vec<CdpTarget>> {
    let targets = query_targets_response(client, url).await?;
    for target in &targets {
        if let Some(websocket_url) = target.web_socket_debugger_url.as_deref() {
            validate_cdp_websocket_url(websocket_url, debug_port).with_context(|| {
                format!("unsafe CDP target WebSocket URL for target {}", target.id)
            })?;
        }
    }
    Ok(targets)
}

async fn query_targets_response(
    client: &reqwest::Client,
    url: &str,
) -> anyhow::Result<Vec<CdpTarget>> {
    let response = client
        .get(url)
        .send()
        .await
        .context("failed to query CDP targets")?
        .error_for_status()
        .context("CDP target query failed")?;

    response
        .json::<Vec<CdpTarget>>()
        .await
        .context("failed to deserialize CDP targets")
}

pub fn validate_cdp_websocket_url(url: &str, expected_port: u16) -> anyhow::Result<()> {
    let parsed = reqwest::Url::parse(url).context("invalid CDP WebSocket URL")?;
    if !matches!(parsed.scheme(), "ws" | "wss") {
        bail!("CDP WebSocket URL must use ws or wss");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("CDP WebSocket URL has no host"))?;
    let address = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .with_context(|| "CDP WebSocket host must be a loopback IP address")?;
    if !address.is_loopback() {
        bail!("CDP WebSocket host must be loopback");
    }
    let port = parsed
        .port()
        .ok_or_else(|| anyhow::anyhow!("CDP WebSocket URL must include an explicit port"))?;
    if port != expected_port {
        bail!("CDP WebSocket port {port} does not match debug port {expected_port}");
    }
    Ok(())
}

pub fn pick_page_target(targets: &[CdpTarget]) -> anyhow::Result<CdpTarget> {
    let mut first_page = None;
    for target in targets
        .iter()
        .filter(|target| is_injectable_page_target(target))
    {
        first_page.get_or_insert(target);
        if is_primary_codex_page_target(target) {
            return Ok(target.clone());
        }
    }

    if let Some(target) = first_page {
        return Ok(target.clone());
    }

    bail!("No injectable page target found")
}

pub fn pick_injectable_codex_page_target(targets: &[CdpTarget]) -> anyhow::Result<CdpTarget> {
    let priorities: [fn(&CdpTarget) -> bool; 5] = [
        is_exact_codex_app_main_target,
        is_primary_codex_app_target,
        is_primary_codex_app_main_target,
        is_chatgpt_desktop_page_target,
        is_supported_codex_page_target,
    ];
    for matches_priority in priorities {
        if let Some(target) = targets
            .iter()
            .find(|target| is_injectable_page_target(target) && matches_priority(target))
        {
            return Ok(target.clone());
        }
    }
    bail!("No injectable Codex page target found")
}

fn is_codex_app_page_target(target: &CdpTarget) -> bool {
    let Ok(url) = reqwest::Url::parse(target.url.trim()) else {
        return false;
    };
    url.scheme().eq_ignore_ascii_case("app")
        && url.host_str() == Some("-")
        && url.path().eq_ignore_ascii_case("/index.html")
}

pub fn is_injectable_page_target(target: &CdpTarget) -> bool {
    target.target_type == "page"
        && target
            .web_socket_debugger_url
            .as_deref()
            .is_some_and(|url| !url.is_empty())
}

pub fn is_codex_page_target(target: &CdpTarget) -> bool {
    if target.target_type != "page" {
        return false;
    }
    let haystack = format!("{} {}", target.title, target.url).to_lowercase();
    haystack.contains("codex") || is_chatgpt_desktop_page(&target.title, &target.url)
}

pub fn is_primary_codex_page_target(target: &CdpTarget) -> bool {
    is_codex_page_target(target)
        && !is_avatar_overlay_page_target(target)
        && !is_quick_chat_page_target(target)
}

fn is_exact_codex_app_main_target(target: &CdpTarget) -> bool {
    target.url.trim().eq_ignore_ascii_case("app://-/index.html")
}

/// 属于 Codex / ChatGPT 桌面端主页面（`app://-/index.html`，允许带 query/hash），
/// 且不是悬浮头像或快聊预热副窗；不依赖窗口标题包含 "Codex"（26.1201+ 标题为 "ChatGPT"，#3559）。
fn is_primary_codex_app_main_target(target: &CdpTarget) -> bool {
    is_codex_app_page_target(target)
        && !is_avatar_overlay_page_target(target)
        && !is_quick_chat_page_target(target)
}

fn is_primary_codex_app_target(target: &CdpTarget) -> bool {
    is_codex_app_page_target(target) && is_primary_codex_page_target(target)
}

fn is_chatgpt_desktop_page_target(target: &CdpTarget) -> bool {
    is_primary_codex_page_target(target) && is_chatgpt_desktop_page(&target.title, &target.url)
}

fn is_supported_codex_page_target(target: &CdpTarget) -> bool {
    is_primary_codex_page_target(target)
        && (is_codex_app_page_target(target) || is_chatgpt_desktop_page(&target.title, &target.url))
}

pub fn is_avatar_overlay_page_target(target: &CdpTarget) -> bool {
    initial_route(target).is_some_and(|route| route.eq_ignore_ascii_case("/avatar-overlay"))
}

pub fn is_quick_chat_page_target(target: &CdpTarget) -> bool {
    initial_route(target).is_some_and(|route| {
        let route = route.to_ascii_lowercase();
        route == "/chatgpt/quick-chat"
            || route == "/chatgpt/quick-chat-prewarm"
            || route.starts_with("/chatgpt/quick-chat/")
    })
}

fn initial_route(target: &CdpTarget) -> Option<String> {
    if !is_injectable_page_target(target) {
        return None;
    }
    let url = reqwest::Url::parse(target.url.trim()).ok()?;
    if !is_codex_app_page_target(target) {
        return None;
    }
    url.query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case("initialRoute"))
        .map(|(_, value)| value.into_owned())
}

fn is_chatgpt_desktop_page(title: &str, url: &str) -> bool {
    let title = title.trim().to_ascii_lowercase();
    let url = url.trim().to_ascii_lowercase();
    title == "chatgpt"
        && (url == "https://chatgpt.com"
            || url.starts_with("https://chatgpt.com/")
            || url == "https://chat.openai.com"
            || url.starts_with("https://chat.openai.com/")
            || url.starts_with("data:text/html"))
}

/// 拓展可注入的 Codex 页面种类。管理页、ChatGPT 网页不在此列。
pub const EXTENSION_CDP_KINDS: [&str; 3] = ["main", "avatar-overlay", "quick-chat"];

pub fn extension_cdp_kind(target: &CdpTarget) -> Option<&'static str> {
    if !is_injectable_page_target(target) || !is_codex_app_page_target(target) {
        return None;
    }
    if is_avatar_overlay_page_target(target) {
        Some("avatar-overlay")
    } else if is_quick_chat_page_target(target) {
        Some("quick-chat")
    } else {
        Some("main")
    }
}

pub fn extension_cdp_target_public(target: &CdpTarget) -> Option<Value> {
    Some(json!({
        "id": target.id,
        "title": target.title,
        "url": target.url,
        "kind": extension_cdp_kind(target)?,
    }))
}

pub fn select_extension_cdp_targets<'a>(
    targets: &'a [CdpTarget],
    target_id: Option<&str>,
    kind: Option<&str>,
) -> anyhow::Result<Vec<&'a CdpTarget>> {
    if target_id.is_none() && kind.is_none() {
        bail!("target_id 或 kind 必须提供其一");
    }
    if let Some(kind) = kind {
        if !EXTENSION_CDP_KINDS.contains(&kind) {
            bail!("不支持的 CDP kind：{kind}");
        }
    }
    let selected = targets
        .iter()
        .filter(|target| {
            let Some(target_kind) = extension_cdp_kind(target) else {
                return false;
            };
            target_id.is_none_or(|id| target.id == id)
                && kind.is_none_or(|expected| target_kind == expected)
        })
        .collect::<Vec<_>>();
    if selected.is_empty() {
        bail!("没有匹配的 CDP 页面");
    }
    Ok(selected)
}

pub async fn list_extension_cdp_targets(debug_port: u16) -> anyhow::Result<Value> {
    let targets = list_targets(debug_port).await?;
    Ok(json!({
        "status": "ok",
        "targets": targets
            .iter()
            .filter_map(extension_cdp_target_public)
            .collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod endpoint_tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn target_body(title: &str, url: &str) -> String {
        serde_json::json!([{
            "id": "codex",
            "type": "page",
            "title": title,
            "url": url,
            "webSocketDebuggerUrl": "ws://127.0.0.1:9229/devtools/page/1"
        }])
        .to_string()
    }

    #[test]
    fn response_parser_accepts_chunked_targets_with_extensions_and_trailers() {
        let body = target_body("Codex", "app://-/index.html");
        let (first, second) = body.split_at(body.len() / 2);
        let response = format!(
            "HTTP/1.1 200 OK\r\ntransfer-encoding: Chunked\r\nConnection: close\r\n\r\n{:x};fixture=yes\r\n{first}\r\n{:x}\r\n{second}\r\n0\r\nX-Fixture: done\r\n\r\n",
            first.len(),
            second.len()
        );

        assert!(response_contains_codex_target(response.as_bytes(), 9229));
    }

    #[test]
    fn response_parser_accepts_app_main_independently_of_window_title() {
        for (title, url) in [
            ("ChatGPT", "app://-/index.html"),
            ("", "app://-/index.html"),
            ("ChatGPT", "app://-/index.html?hostId=local"),
            ("ChatGPT", "app://-/index.html?initialRoute=%2F"),
            ("", "app://-/index.html#/thread/abc"),
        ] {
            let body = target_body(title, url);
            let targets = serde_json::from_str::<Vec<CdpTarget>>(&body).unwrap();
            assert!(pick_injectable_codex_page_target(&targets).is_ok(), "should pick {title:?} {url}");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                body.len()
            );

            assert!(
                response_contains_codex_target(response.as_bytes(), 9229),
                "should accept {title:?} {url}"
            );
        }
    }

    #[test]
    fn response_parser_rejects_incomplete_or_conflicting_body_framing() {
        let body = target_body("Codex", "app://-/index.html");
        let encoded = format!("{:x}\r\n{body}\r\n0\r\n\r\n", body.len());
        let headers = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        for prefix in 0..encoded.len() {
            let response = format!("{headers}{}", &encoded[..prefix]);
            assert!(!response_contains_codex_target(response.as_bytes(), 9229));
        }
        for response in [
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len() + 1
            ),
            format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: {}\r\n\r\n{encoded}",
                body.len()
            ),
            format!("{headers}ffffffffffffffff\r\n{body}\r\n0\r\n\r\n"),
            format!("{headers}1\r\n{body}\r\n0\r\n\r\n"),
        ] {
            assert!(!response_contains_codex_target(response.as_bytes(), 9229));
        }
    }

    #[test]
    fn response_parser_keeps_target_and_websocket_restrictions() {
        for (url, websocket) in [
            (
                "app://-/index.html?initialRoute=%2Favatar-overlay",
                "ws://127.0.0.1:9229/devtools/page/1",
            ),
            (
                "app://-/index.html?initialRoute=%2Fchatgpt%2Fquick-chat-prewarm",
                "ws://127.0.0.1:9229/devtools/page/1",
            ),
            ("app://-/index.html", "ws://127.0.0.1:9230/devtools/page/1"),
            (
                "app://-/index.html",
                "ws://203.0.113.1:9229/devtools/page/1",
            ),
        ] {
            let body = target_body("ChatGPT", url)
                .replace("ws://127.0.0.1:9229/devtools/page/1", websocket);
            let response = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}");
            assert!(!response_contains_codex_target(response.as_bytes(), 9229));
        }
    }

    #[test]
    fn response_parser_accepts_close_delimited_targets() {
        let body = target_body("Codex", "app://-/index.html");
        let response = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{body}");

        assert!(response_contains_codex_target(response.as_bytes(), 9229));
    }

    fn serve_once(build_body: impl FnOnce(u16) -> String) -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        serve_listener_once(listener, build_body)
    }

    fn serve_listener_once(
        listener: TcpListener,
        build_body: impl FnOnce(u16) -> String,
    ) -> (u16, thread::JoinHandle<()>) {
        let port = listener.local_addr().unwrap().port();
        let body = build_body(port);
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        (port, handle)
    }

    #[tokio::test]
    async fn endpoint_available_async_bounds_tiny_timeouts() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        for timeout in [Duration::ZERO, Duration::from_nanos(1)] {
            assert!(
                !tokio::time::timeout(
                    Duration::from_secs(1),
                    endpoint_available_async(port, timeout),
                )
                .await
                .expect("a silent endpoint must not outlive the total probe budget")
            );
        }
    }

    #[tokio::test]
    async fn endpoint_available_async_accepts_codex_app_main() {
        for title in ["Codex", "ChatGPT"] {
            let (port, server) = serve_once(|port| {
                target_body(title, "app://-/index.html")
                    .replace(":9229/", &format!(":{port}/"))
            });

            assert!(endpoint_available_async(port, Duration::from_secs(2)).await);
            server.join().unwrap();
        }
    }

    #[tokio::test]
    async fn endpoint_available_async_rejects_empty_and_quick_chat_targets() {
        for body in [
            "[]".to_string(),
            target_body(
                "Codex",
                "app://-/index.html?initialRoute=%2Fchatgpt%2Fquick-chat-prewarm",
            ),
        ] {
            let (port, server) =
                serve_once(|port| body.replace(":9229/", &format!(":{port}/")));

            assert!(!endpoint_available_async(port, Duration::from_secs(2)).await);
            server.join().unwrap();
        }
    }

    #[tokio::test]
    async fn endpoint_available_async_checks_ipv6_after_empty_ipv4_targets() {
        let Ok(ipv6) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)) else {
            return;
        };
        let port = ipv6.local_addr().unwrap().port();
        let ipv4 = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
        let (_, ipv4_server) = serve_listener_once(ipv4, |_| "[]".into());
        let (_, ipv6_server) = serve_listener_once(ipv6, |port| {
            target_body("ChatGPT", "app://-/index.html").replace(
                "ws://127.0.0.1:9229/",
                &format!("ws://[::1]:{port}/"),
            )
        });

        assert!(endpoint_available_async(port, Duration::from_secs(2)).await);
        ipv4_server.join().unwrap();
        ipv6_server.join().unwrap();
    }

    #[test]
    fn endpoint_available_accepts_devtools_target_response() {
        let (port, server) = serve_once(|port| {
            format!(
                r#"[{{"id":"codex","type":"page","title":"Codex","url":"app://-/index.html","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/1"}}]"#
            )
        });

        assert!(endpoint_available(port));
        server.join().unwrap();
    }

    #[test]
    fn endpoint_available_rejects_ordinary_http_response() {
        let (port, server) = serve_once(|_| r#"{"status":"ok"}"#.to_string());

        assert!(!endpoint_available(port));
        server.join().unwrap();
    }

    #[test]
    fn endpoint_available_rejects_non_codex_devtools_target() {
        let (port, server) = serve_once(|port| {
            format!(
                r#"[{{"id":"chrome","type":"page","title":"New Tab","url":"chrome://newtab","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/1"}}]"#
            )
        });

        assert!(!endpoint_available(port));
        server.join().unwrap();
    }

    #[test]
    fn endpoint_available_rejects_chatgpt_web_target() {
        let (port, server) = serve_once(|port| {
            format!(
                r#"[{{"id":"chatgpt","type":"page","title":"ChatGPT","url":"https://chatgpt.com/","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/1"}}]"#
            )
        });

        assert!(!endpoint_available(port));
        server.join().unwrap();
    }

    #[test]
    fn endpoint_available_rejects_quick_chat_only_target() {
        let (port, server) = serve_once(|port| {
            format!(
                r#"[{{"id":"quick-chat","type":"page","title":"Codex","url":"app://-/index.html?initialRoute=%2Fchatgpt%2Fquick-chat-prewarm","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/1"}}]"#
            )
        });

        assert!(!endpoint_available(port));
        server.join().unwrap();
    }
}

#[cfg(test)]
mod extension_target_tests {
    use super::*;

    fn target(id: &str, title: &str, url: &str, websocket: Option<&str>) -> CdpTarget {
        CdpTarget {
            id: id.to_string(),
            target_type: "page".to_string(),
            title: title.to_string(),
            url: url.to_string(),
            web_socket_debugger_url: websocket.map(str::to_string),
        }
    }

    #[test]
    fn classifies_codex_app_pages_and_hides_manager() {
        assert_eq!(
            extension_cdp_kind(&target(
                "main",
                "Codex",
                "app://-/index.html",
                Some("ws://127.0.0.1:9229/devtools/page/1"),
            )),
            Some("main")
        );
        assert_eq!(
            extension_cdp_kind(&target(
                "pet",
                "overlay",
                "app://-/index.html?initialRoute=%2Favatar-overlay",
                Some("ws://127.0.0.1:9229/devtools/page/2"),
            )),
            Some("avatar-overlay")
        );
        assert_eq!(
            extension_cdp_kind(&target(
                "qc",
                "quick",
                "app://-/index.html?initialRoute=%2Fchatgpt%2Fquick-chat",
                Some("ws://127.0.0.1:9229/devtools/page/3"),
            )),
            Some("quick-chat")
        );
        assert_eq!(
            extension_cdp_kind(&target(
                "manager",
                "Codex++ 管理工具",
                "http://127.0.0.1:1420/",
                Some("ws://127.0.0.1:9229/devtools/page/4"),
            )),
            None
        );
    }

    #[test]
    fn public_target_omits_websocket_url() {
        let public = extension_cdp_target_public(&target(
            "pet",
            "overlay",
            "app://-/index.html?initialRoute=%2Favatar-overlay",
            Some("ws://127.0.0.1:9229/devtools/page/2"),
        ))
        .unwrap();
        assert_eq!(public["kind"], "avatar-overlay");
        assert!(public.get("webSocketDebuggerUrl").is_none());
        assert!(public.get("web_socket_debugger_url").is_none());
        assert!(!public.to_string().contains("ws://"));
    }

    #[test]
    fn select_requires_kind_or_target_id_and_filters() {
        let targets = vec![
            target(
                "main",
                "Codex",
                "app://-/index.html",
                Some("ws://127.0.0.1:9229/devtools/page/1"),
            ),
            target(
                "pet",
                "overlay",
                "app://-/index.html?initialRoute=%2Favatar-overlay",
                Some("ws://127.0.0.1:9229/devtools/page/2"),
            ),
        ];
        assert!(select_extension_cdp_targets(&targets, None, None).is_err());
        let overlay = select_extension_cdp_targets(&targets, None, Some("avatar-overlay")).unwrap();
        assert_eq!(overlay.len(), 1);
        assert_eq!(overlay[0].id, "pet");
        let by_id = select_extension_cdp_targets(&targets, Some("main"), None).unwrap();
        assert_eq!(by_id[0].id, "main");
        assert!(select_extension_cdp_targets(&targets, None, Some("browser")).is_err());
    }
}
