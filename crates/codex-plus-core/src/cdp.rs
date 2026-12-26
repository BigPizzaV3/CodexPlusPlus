use anyhow::{Context, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const CDP_HTTP_TIMEOUT: Duration = Duration::from_secs(3);
const CDP_HTTP_MAX_BYTES: usize = 4 * 1024 * 1024;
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
    // 两种回环地址和所有分段读取共用本轮预算，不能每读到一小段就重新计时。
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return false;
    };
    probe_loopback(debug_port, deadline) == Some(true)
}

/// 恢复后台服务时，已有 CDP 可能暂时只列出 worker。只在收到目标列表后重试，
/// 未监听的端口仍然立即返回。两种地址、重试及分段读取共用原有的等待预算。
pub fn wait_for_existing_app_target(debug_port: u16, timeout: Duration) -> bool {
    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return false;
    };
    while Instant::now() < deadline {
        match probe_loopback(debug_port, deadline) {
            Some(true) => return true,
            None => return false,
            Some(false) => std::thread::sleep(
                Duration::from_millis(250).min(deadline.saturating_duration_since(Instant::now())),
            ),
        }
    }
    false
}

fn probe_loopback(debug_port: u16, deadline: Instant) -> Option<bool> {
    let mut result = None;
    for ip in [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)] {
        if let Some(ready) = probe_endpoint(SocketAddr::new(ip, debug_port), debug_port, deadline) {
            if ready {
                return Some(true);
            }
            result = Some(false);
        }
    }
    result
}

fn probe_endpoint(address: SocketAddr, debug_port: u16, deadline: Instant) -> Option<bool> {
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let mut stream = TcpStream::connect_timeout(&address, remaining()).ok()?;
    stream.set_write_timeout(Some(remaining())).ok()?;
    let request =
        format!("GET /json HTTP/1.1\r\nHost: 127.0.0.1:{debug_port}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;

    let mut response = Vec::new();
    let mut chunk = [0_u8; 8192];
    while response.len() < CDP_PROBE_MAX_BYTES {
        stream.set_read_timeout(Some(remaining())).ok()?;
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 || remaining().is_zero() {
            break;
        }
        response.extend_from_slice(&chunk[..read]);
        // 完整的空列表也结束本轮，不等待 keep-alive 连接关闭。
        if let Some(ready) = probe_response(&response, debug_port) {
            return Some(ready);
        }
    }
    None
}

#[cfg(test)]
fn response_contains_codex_target(response: &[u8], debug_port: u16) -> bool {
    probe_response(response, debug_port) == Some(true)
}

fn probe_response(response: &[u8], debug_port: u16) -> Option<bool> {
    if response.len() > CDP_PROBE_MAX_BYTES {
        return None;
    }
    let header_end = response.windows(4).position(|window| window == b"\r\n\r\n")?;
    let headers = String::from_utf8_lossy(&response[..header_end]);
    let status_ok = headers
        .lines()
        .next()
        .is_some_and(|line| line.starts_with("HTTP/") && line.contains(" 200 "));
    if !status_ok {
        return None;
    }
    let body = decode_probe_response_body(&headers, &response[header_end + 4..])?;
    let targets = serde_json::from_slice::<Vec<CdpTarget>>(&body).ok()?;
    Some(targets.iter().any(|target| is_ready_codex_app_target(target, debug_port)))
}

// 正常探测和包上下文超时后的最后一次探测共用判据。旧版 ChatGPT 网页兜底不能证明本机桌面实例已启动。
pub(crate) fn is_ready_codex_app_target(target: &CdpTarget, debug_port: u16) -> bool {
    is_injectable_page_target(target)
        && is_primary_codex_app_main_target(target)
        && target.url.trim().to_ascii_lowercase().starts_with("app://-/")
        && target
            .web_socket_debugger_url
            .as_deref()
            .is_some_and(|url| validate_cdp_devtools_websocket_url(url, debug_port).is_ok())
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

// 看门狗、远控和拓展都频繁探测 CDP。只复用 HTTP 客户端，不缓存目标、浏览器身份或连接。
// 两个调用点都使用本机明文 HTTP，禁用重定向，避免探测时反复读取系统证书或访问其他主机。
async fn loopback_http_client() -> anyhow::Result<&'static reqwest::Client> {
    static CLIENT: tokio::sync::OnceCell<reqwest::Client> = tokio::sync::OnceCell::const_new();
    CLIENT
        .get_or_try_init(|| async {
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .tls_built_in_native_certs(false)
                .pool_max_idle_per_host(0)
                .timeout(CDP_HTTP_TIMEOUT)
                .build()
                .context("failed to build CDP HTTP client")
        })
        .await
}

pub async fn list_targets(debug_port: u16) -> anyhow::Result<Vec<CdpTarget>> {
    let client = loopback_http_client().await?;

    let urls = [
        format!("http://127.0.0.1:{debug_port}/json"),
        format!("http://[::1]:{debug_port}/json"),
    ];
    let mut errors = Vec::new();
    for url in urls {
        match query_targets_url(client, &url, debug_port).await {
            Ok(targets) => return Ok(targets),
            Err(error) => errors.push(format!("{url}: {error:#}")),
        }
    }

    bail!(
        "failed to query CDP targets on loopback addresses: {}",
        errors.join("; ")
    )
}

async fn read_bounded_cdp_json<T: serde::de::DeserializeOwned>(
    mut response: reqwest::Response,
    label: &str,
) -> anyhow::Result<T> {
    if let Some(len) = response.content_length()
        && len > CDP_HTTP_MAX_BYTES as u64
    {
        bail!("{label} response exceeded {CDP_HTTP_MAX_BYTES} bytes limit");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("failed to read {label} response body"))?
    {
        if body.len().saturating_add(chunk.len()) > CDP_HTTP_MAX_BYTES {
            bail!("{label} response exceeded {CDP_HTTP_MAX_BYTES} bytes limit");
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).with_context(|| format!("failed to deserialize {label}"))
}

pub async fn browser_identity(debug_port: u16) -> anyhow::Result<CdpBrowserIdentity> {
    let client = loopback_http_client().await?;
    let urls = [
        format!("http://127.0.0.1:{debug_port}/json/version"),
        format!("http://[::1]:{debug_port}/json/version"),
    ];
    let mut errors = Vec::new();
    for url in urls {
        let result = async {
            let response = client
                .get(&url)
                .send()
                .await
                .context("failed to query CDP browser identity")?
                .error_for_status()
                .context("CDP browser identity query failed")?;
            let identity =
                read_bounded_cdp_json::<CdpBrowserIdentity>(response, "CDP browser identity")
                    .await?;
            validate_cdp_devtools_websocket_url(&identity.web_socket_debugger_url, debug_port)?;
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
    let response = client
        .get(url)
        .send()
        .await
        .context("failed to query CDP targets")?
        .error_for_status()
        .context("CDP target query failed")?;

    let targets = read_bounded_cdp_json::<Vec<CdpTarget>>(response, "CDP targets").await?;
    for target in &targets {
        if let Some(websocket_url) = target.web_socket_debugger_url.as_deref() {
            validate_cdp_devtools_websocket_url(websocket_url, debug_port).with_context(|| {
                format!("unsafe CDP target WebSocket URL for target {}", target.id)
            })?;
        }
    }
    Ok(targets)
}

fn validate_cdp_devtools_websocket_url(url: &str, expected_port: u16) -> anyhow::Result<()> {
    validate_cdp_websocket_url(url, expected_port)?;
    let parsed = reqwest::Url::parse(url).context("invalid CDP WebSocket URL")?;
    if !parsed.path().starts_with("/devtools/") {
        bail!("CDP WebSocket URL path must start with /devtools/");
    }
    Ok(())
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
    // CDP 目标路径均以 /devtools/ 开头；保留裸根路径（无 query/fragment）兼容现有直连 mock 集成测试。
    let path = parsed.path();
    let is_devtools_path = path.starts_with("/devtools/");
    let is_bare_root = path == "/" && parsed.query().is_none() && parsed.fragment().is_none();
    if !is_devtools_path && !is_bare_root {
        bail!("CDP WebSocket URL path must start with /devtools/");
    }
    Ok(())
}

pub fn pick_page_target(targets: &[CdpTarget]) -> anyhow::Result<CdpTarget> {
    // 开发者工具和本地存储操作也要优先跟随注入选中的主窗，不能被同名网页抢走。
    if let Ok(target) = pick_injectable_codex_page_target(targets) {
        return Ok(target);
    }
    let mut first_page = None;
    for target in targets
        .iter()
        .filter(|target| is_injectable_page_target(target) && auxiliary_page(target).is_none())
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
    let priorities: [fn(&CdpTarget) -> bool; 4] = [
        is_exact_codex_app_main_target,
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
    (is_codex_page_target(target) || (is_injectable_page_target(target) && is_codex_app_page_target(target)))
        && auxiliary_page(target).is_none()
}

fn is_exact_codex_app_main_target(target: &CdpTarget) -> bool {
    target.url.trim().eq_ignore_ascii_case("app://-/index.html")
}

/// 属于 Codex / ChatGPT 桌面端主页面（`app://-/index.html`，允许带 query/hash），
/// 排除副窗，不依赖窗口标题包含 "Codex"（26.1201+ 标题为 "ChatGPT"，#3559）。
pub(crate) fn is_primary_codex_app_main_target(target: &CdpTarget) -> bool {
    is_codex_app_page_target(target) && auxiliary_page(target).is_none()
}

fn is_chatgpt_desktop_page_target(target: &CdpTarget) -> bool {
    is_primary_codex_page_target(target) && is_chatgpt_desktop_page(&target.title, &target.url)
}

fn is_supported_codex_page_target(target: &CdpTarget) -> bool {
    is_primary_codex_page_target(target)
        && (is_codex_app_page_target(target) || is_chatgpt_desktop_page(&target.title, &target.url))
}

pub fn is_avatar_overlay_page_target(target: &CdpTarget) -> bool {
    matches!(auxiliary_page(target), Some(AuxiliaryPage::AvatarOverlay))
}

pub fn is_quick_chat_page_target(target: &CdpTarget) -> bool {
    matches!(auxiliary_page(target), Some(AuxiliaryPage::QuickChat))
}

enum AuxiliaryPage {
    AvatarOverlay,
    QuickChat,
    Spotlight,
    GlobalDictation,
}

fn auxiliary_page(target: &CdpTarget) -> Option<AuxiliaryPage> {
    if !is_injectable_page_target(target) || !is_codex_app_page_target(target) {
        return None;
    }
    let url = reqwest::Url::parse(target.url.trim()).ok()?;
    let (_, route) = url
        .query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case("initialRoute"))?;
    // initialRoute 自身也可能携带经过编码的查询串或片段，只比较解码后的路径。
    let path = route
        .split(['?', '#'])
        .next()?
        .trim_end_matches('/')
        .to_ascii_lowercase();
    match path.as_str() {
        "/avatar-overlay" => Some(AuxiliaryPage::AvatarOverlay),
        "/chatgpt/quick-chat" | "/chatgpt/quick-chat-prewarm" => Some(AuxiliaryPage::QuickChat),
        _ if path.starts_with("/chatgpt/quick-chat/") => Some(AuxiliaryPage::QuickChat),
        "/spotlight" => Some(AuxiliaryPage::Spotlight),
        "/global-dictation" => Some(AuxiliaryPage::GlobalDictation),
        _ => None,
    }
}

fn is_chatgpt_desktop_page(title: &str, url: &str) -> bool {
    let title = title.trim().to_ascii_lowercase();
    let url = url.trim().to_ascii_lowercase();
    title == "chatgpt"
        && (url == "https://chatgpt.com"
            || url.starts_with("https://chatgpt.com/")
            || url == "https://chat.openai.com"
            || url.starts_with("https://chat.openai.com/")
            // 仅兼容桌面端固定最小错误页，不再放行任意 data:text/html 负载。
            || url == "data:text/html;charset=utf-8,%3ctitle%3echatgpt%3c/title%3e")
}

/// 拓展可注入的 Codex 页面种类。管理页、ChatGPT 网页不在此列。
pub const EXTENSION_CDP_KINDS: [&str; 3] = ["main", "avatar-overlay", "quick-chat"];

pub fn extension_cdp_kind(target: &CdpTarget) -> Option<&'static str> {
    if !is_injectable_page_target(target) || !is_codex_app_page_target(target) {
        return None;
    }
    match auxiliary_page(target) {
        Some(AuxiliaryPage::AvatarOverlay) => Some("avatar-overlay"),
        Some(AuxiliaryPage::QuickChat) => Some("quick-chat"),
        Some(AuxiliaryPage::Spotlight | AuxiliaryPage::GlobalDictation) => None,
        None => Some("main"),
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

    #[tokio::test]
    async fn cdp_reuses_the_client_but_rechecks_targets_and_browser_identity() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};

        let server = MockServer::start().await;
        let port = server.address().port();
        let targets = AtomicUsize::new(0);
        Mock::given(method("GET"))
            .and(path("/json"))
            .respond_with(move |_: &Request| {
                let id = targets.fetch_add(1, Ordering::Relaxed);
                ResponseTemplate::new(200).set_body_json(json!([{
                    "id": format!("page-{id}"), "type": "page", "url": "app://-/index.html",
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/{id}"),
                }]))
            })
            .expect(2)
            .mount(&server)
            .await;
        let browsers = AtomicUsize::new(0);
        Mock::given(method("GET"))
            .and(path("/json/version"))
            .respond_with(move |_: &Request| {
                let id = browsers.fetch_add(1, Ordering::Relaxed);
                ResponseTemplate::new(200).set_body_json(json!({
                    "Browser": "Codex",
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/{id}"),
                }))
            })
            .expect(2)
            .mount(&server)
            .await;

        let client = loopback_http_client().await.unwrap();
        for n in 0..2 {
            let (pages, identity) = tokio::join!(list_targets(port), browser_identity(port));
            assert_eq!(pages.unwrap()[0].id, format!("page-{n}"));
            assert_eq!(identity.unwrap().browser_id().unwrap(), n.to_string());
            assert!(std::ptr::eq(client, loopback_http_client().await.unwrap()));
        }
    }

    #[tokio::test]
    async fn cdp_probes_do_not_follow_redirects_away_from_the_listener() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let source = MockServer::start().await;
        let other = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", other.uri()))
            .expect(2)
            .mount(&source)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(0)
            .mount(&other)
            .await;
        assert!(list_targets(source.address().port()).await.is_err());
        assert!(browser_identity(source.address().port()).await.is_err());
    }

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
    fn readiness_and_injection_agree_on_workers_and_titles() {
        let mut targets = serde_json::json!([
            {"id":"worker", "type":"worker", "url":"app://-/index.html",
             "webSocketDebuggerUrl":"ws://127.0.0.1:9229/devtools/page/worker"},
            {"id":"other", "type":"page", "title":"Codex", "url":"app://-/browser.html",
             "webSocketDebuggerUrl":"ws://127.0.0.1:9229/devtools/page/other"}
        ]);
        let ready = |items: &Value| {
            let response = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{items}");
            response_contains_codex_target(response.as_bytes(), 9229)
        };
        let pick = |items: &Value| {
            let targets: Vec<CdpTarget> = serde_json::from_value(items.clone()).unwrap();
            pick_injectable_codex_page_target(&targets)
                .ok()
                .map(|target| target.id)
        };
        assert_eq!(pick(&targets), None);
        assert!(!ready(&targets));

        targets.as_array_mut().unwrap().push(serde_json::json!({
            "id":"main", "type":"page", "title":"当前会话", "url":"app://-/index.html?hostId=local",
            "webSocketDebuggerUrl":"ws://127.0.0.1:9229/devtools/page/main"
        }));
        assert!(ready(&targets));
        assert_eq!(pick(&targets).as_deref(), Some("main"));
        let pages: Vec<CdpTarget> = serde_json::from_value(targets).unwrap();
        let main = pick_injectable_codex_page_target(&pages).unwrap();
        assert!(is_primary_codex_page_target(&main));
        assert!(is_ready_codex_app_target(&main, 9229));
    }

    #[test]
    fn auxiliary_windows_neither_signal_readiness_nor_displace_the_conversation() {
        for (route, kind) in [
            ("%2Fspotlight", None),
            ("/spotlight", None),
            ("%2Fglobal-dictation", None),
            ("/global-dictation", None),
            ("%2Favatar-overlay%3Fx%3D1", Some("avatar-overlay")),
            ("%2Fchatgpt%2Fquick-chat-prewarm%23x", Some("quick-chat")),
        ] {
            let url = format!("app://-/index.html?hostId=local&initialRoute={route}");
            let body = target_body("Codex", &url);
            let response = format!("HTTP/1.1 200 OK\r\n\r\n{body}");
            assert!(!response_contains_codex_target(response.as_bytes(), 9229));
            let mut targets: Vec<CdpTarget> = serde_json::from_str(&body).unwrap();
            assert_eq!(extension_cdp_kind(&targets[0]), kind);
            assert!(pick_injectable_codex_page_target(&targets).is_err());
            assert!(pick_page_target(&targets).is_err());

            let mut main = targets[0].clone();
            main.id = "main".into();
            main.title = "当前会话".into();
            main.url = "app://-/index.html?hostId=local".into();
            main.web_socket_debugger_url = Some("ws://127.0.0.1:9229/devtools/page/main".into());
            targets.push(main);
            assert_eq!(pick_injectable_codex_page_target(&targets).unwrap().id, "main");
            assert_eq!(pick_page_target(&targets).unwrap().id, "main");
            let pages = select_extension_cdp_targets(&targets, None, Some("main")).unwrap();
            assert_eq!(pages.len(), 1);
            assert_eq!(pages[0].id, "main");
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
    fn fragmented_target_list_cannot_renew_the_startup_budget() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let port = address.port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            let body = target_body("Codex", "app://-/index.html")
                .replace(":9229/", &format!(":{port}/"));
            // 每次间隔都短于单次读取超时，但完整列表在启动预算之后才到。
            for part in ["HTTP/1.1 200 OK\r\n", "Connection: close\r\n", "\r\n", &body] {
                thread::sleep(Duration::from_millis(40));
                if stream.write_all(part.as_bytes()).is_err() {
                    break;
                }
            }
        });
        let ready = probe_endpoint(address, port, Instant::now() + Duration::from_millis(100));
        server.join().unwrap();
        assert_eq!(ready, None);
    }

    #[test]
    fn resume_retries_worker_only_list_without_waiting_for_keep_alive_close() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            first.read(&mut request).unwrap();
            let worker = r#"[{"type":"worker","id":"w","url":""}]"#;
            write!(first, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{worker}", worker.len()).unwrap();
            // 故意保留第一条连接，只有客户端主动结束这一轮才能收到第二份列表。
            let (mut second, _) = listener.accept().unwrap();
            second.read(&mut request).unwrap();
            let body = target_body("当前会话", "app://-/index.html?hostId=local")
                .replace(":9229/", &format!(":{port}/"));
            write!(second, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        });
        assert!(wait_for_existing_app_target(port, Duration::from_secs(3)));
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
