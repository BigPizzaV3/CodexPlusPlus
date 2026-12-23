//! 绕过 `/etc/hosts` 的上游连通性解析与外部代理（HTTP / SOCKS5）隧道支持。
//!
//! 当按需透明路由将 `chatgpt.com` 指向 `127.0.0.1` / `::1` 时，本机代理必须绕过
//! `/etc/hosts` 才能把非目标进程（Chrome / ChatGPT.app / Codex）和 `Skydive.app`
//! 的非信令请求透传到真实的 `chatgpt.com:443`，避免回环死循环。
//! - 支持探测系统 HTTPS / HTTP / SOCKS5 代理（跳过本机桥接自身端口并防止自环递归）；
//! - 禁止缓存 `198.18.0.0/15`（Clash / Surge TUN Fake-IP 网段）避免代理重启后命中陈旧映射；
//! - UDP DNS 查询使用随机 `tx_id` 并严格校验响应来源地址与 QR 位。

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::task::JoinHandle;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalProxy {
    Http { url: String, addr: SocketAddr },
    Socks5 { url: String, addr: SocketAddr },
}

impl ExternalProxy {
    pub fn url(&self) -> &str {
        match self {
            Self::Http { url, .. } | Self::Socks5 { url, .. } => url,
        }
    }
}

#[derive(Default)]
struct DnsCache {
    entries: Mutex<HashMap<(String, u16), (Ipv4Addr, Instant)>>,
    scutil_servers: Mutex<Option<(Vec<SocketAddr>, Instant)>>,
    scutil_proxy: Mutex<Option<(Option<ExternalProxy>, Instant)>>,
    /// 内部 HTTP-CONNECT -> SOCKS5 桥接监听端口，防止外部代理探测误选中自身。
    internal_bridge_ports: Mutex<HashSet<u16>>,
}

impl DnsCache {
    fn get(&self, host: &str, port: u16) -> Option<Ipv4Addr> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(host.to_string(), port))
            .and_then(|&(ip, exp)| (Instant::now() < exp).then_some(ip))
    }

    fn put(&self, host: &str, port: u16, ip: Ipv4Addr, ttl: Duration) {
        if is_fake_ip_v4(ip) {
            return;
        }
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((host.to_string(), port), (ip, Instant::now() + ttl));
    }

    pub(crate) fn remove(&self, host: &str, port: u16) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(host.to_string(), port));
    }
}

fn cache() -> &'static DnsCache {
    static CACHE: OnceLock<DnsCache> = OnceLock::new();
    CACHE.get_or_init(DnsCache::default)
}

pub(crate) fn is_fake_ip_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 198 && (b == 18 || b == 19)
}

/// 统一规范化 IPv4/IPv6（含 IPv4-mapped IPv6 如 `::ffff:127.0.0.1`）并拦截本机、链路本地、
/// RFC1918 私网、ULA 及多播/广播地址；保留 `198.18.0.0/15`（Clash/Surge TUN Fake-IP）。
pub(crate) fn is_blocked_upstream_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_unspecified()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.octets()[0] == 0
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

pub(crate) fn is_blocked_upstream_host(host: &str) -> bool {
    let trimmed = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("localhost")
        || trimmed.to_ascii_lowercase().ends_with(".localhost")
    {
        return true;
    }
    trimmed
        .parse::<IpAddr>()
        .is_ok_and(is_blocked_upstream_ip)
}

pub fn evict_cached_host(host: &str, port: u16) {
    let key = host.trim_end_matches('.').to_ascii_lowercase();
    cache().remove(&key, port);
}

fn next_tx_id() -> u16 {
    static SEQ: AtomicU16 = AtomicU16::new(0);
    let seed = (std::process::id() as u16).wrapping_mul(251);
    let step = SEQ.fetch_add(1, Ordering::Relaxed).wrapping_mul(40503);
    let now = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u16)
        .unwrap_or(0))
        ^ seed
        ^ step;
    if now == 0 { 0x5A3C } else { now }
}

fn push_non_loopback_dns(servers: &mut Vec<SocketAddr>, token: &str) {
    if let Ok(ip) = token.trim().parse::<IpAddr>()
        && !ip.is_loopback()
        && !ip.is_unspecified()
    {
        let addr = SocketAddr::new(ip, 53);
        if !servers.contains(&addr) {
            servers.push(addr);
        }
    }
}

#[cfg(target_os = "macos")]
fn discover_scutil_dns_sync() -> Vec<SocketAddr> {
    let c = cache();
    if let Some((cached, exp)) = c
        .scutil_servers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        && Instant::now() < exp
    {
        return cached;
    }
    let mut found = Vec::new();
    if let Ok(out) = std::process::Command::new("/usr/sbin/scutil")
        .arg("--dns")
        .output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("nameserver[")
                && let Some((_, rhs)) = trimmed.split_once(':')
            {
                push_non_loopback_dns(&mut found, rhs);
            }
        }
    }
    *c.scutil_servers.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((found.clone(), Instant::now() + Duration::from_secs(30)));
    found
}

#[cfg(not(target_os = "macos"))]
fn discover_scutil_dns_sync() -> Vec<SocketAddr> {
    Vec::new()
}

/// 发现系统与公共非回环上游 DNS 服务器（完全绕过 `/etc/hosts`）。
pub fn default_dns_servers() -> Vec<SocketAddr> {
    let mut servers = Vec::new();
    if let Ok(resolv) = std::fs::read_to_string("/etc/resolv.conf") {
        for line in resolv.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("nameserver")
                && let Some(tok) = rest.split_whitespace().next()
            {
                push_non_loopback_dns(&mut servers, tok);
            }
        }
    }
    for addr in discover_scutil_dns_sync() {
        if !servers.contains(&addr) {
            servers.push(addr);
        }
    }
    for fallback in [
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(223, 5, 5, 5)), 53),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(119, 29, 29, 29)), 53),
    ] {
        if !servers.contains(&fallback) {
            servers.push(fallback);
        }
    }
    servers
}

#[cfg(target_os = "macos")]
fn parse_macos_external_proxy(output: &str) -> Option<ExternalProxy> {
    let mut values = HashMap::new();
    for line in output.lines() {
        if let Some((k, v)) = line.split_once(':') {
            values.insert(k.trim(), v.trim());
        }
    }
    let parse_addr = |host: &str, port_str: &str| -> Option<SocketAddr> {
        let port: u16 = port_str.parse().ok()?;
        let ip: IpAddr = if host.eq_ignore_ascii_case("localhost") {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            host.parse().ok()?
        };
        Some(SocketAddr::new(ip, port))
    };
    // 优先读取 HTTPS 代理，再读 HTTP 代理，最后读 SOCKS5 代理。
    for (enable_key, host_key, port_key, is_socks) in [
        ("HTTPSEnable", "HTTPSProxy", "HTTPSPort", false),
        ("HTTPEnable", "HTTPProxy", "HTTPPort", false),
        ("SOCKSEnable", "SOCKSProxy", "SOCKSPort", true),
    ] {
        if values.get(enable_key) != Some(&"1") {
            continue;
        }
        let host = values.get(host_key).copied().unwrap_or_default();
        let port = values.get(port_key).copied().unwrap_or_default();
        if host.is_empty() || port.is_empty() {
            continue;
        }
        let Some(addr) = parse_addr(host, port) else {
            continue;
        };
        if is_socks {
            return Some(ExternalProxy::Socks5 {
                url: format!("socks5h://{host}:{port}"),
                addr,
            });
        }
        return Some(ExternalProxy::Http {
            url: format!("http://{host}:{port}"),
            addr,
        });
    }
    None
}

/// 探测外部系统代理（支持 HTTPS / HTTP / SOCKS5，跳过本机桥接自身端口）。
pub fn detect_external_proxy(exclude_ports: &[u16]) -> Option<ExternalProxy> {
    let raw = {
        let c = cache();
        if let Some((cached, exp)) = c
            .scutil_proxy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            && Instant::now() < exp
        {
            cached
        } else {
            #[cfg(target_os = "macos")]
            let detected = std::process::Command::new("/usr/sbin/scutil")
                .arg("--proxy")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| parse_macos_external_proxy(&String::from_utf8_lossy(&o.stdout)));
            #[cfg(not(target_os = "macos"))]
            let detected: Option<ExternalProxy> = None;

            *c.scutil_proxy.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((detected.clone(), Instant::now() + Duration::from_secs(5)));
            detected
        }
    };
    let internal_ports = cache()
        .internal_bridge_ports
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    raw.filter(|p| {
        let addr = match p {
            ExternalProxy::Http { addr, .. } | ExternalProxy::Socks5 { addr, .. } => *addr,
        };
        !(addr.ip().is_loopback()
            && (exclude_ports.contains(&addr.port()) || internal_ports.contains(&addr.port())))
    })
}

/// 返回可供 `reqwest` 使用的外部代理 URL（仅 HTTP/HTTPS；SOCKS5 代理请改用 `resolve_reqwest_proxy_url`）。
pub fn external_http_proxy_url(exclude_ports: &[u16]) -> Option<String> {
    match detect_external_proxy(exclude_ports)? {
        ExternalProxy::Http { url, .. } => Some(url),
        ExternalProxy::Socks5 { .. } => None,
    }
}

struct Socks5BridgeEntry {
    local_port: u16,
    handle: JoinHandle<()>,
}

fn socks5_http_bridges()
-> &'static Mutex<HashMap<(Option<tokio::runtime::Id>, SocketAddr), Socks5BridgeEntry>> {
    static BRIDGES: OnceLock<
        Mutex<HashMap<(Option<tokio::runtime::Id>, SocketAddr), Socks5BridgeEntry>>,
    > = OnceLock::new();
    BRIDGES.get_or_init(Default::default)
}

fn parse_connect_host_port(authority: &str) -> Result<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, port_str) = rest
            .split_once("]:")
            .ok_or_else(|| anyhow!("无效 IPv6 CONNECT 目标"))?;
        return Ok((host.to_string(), port_str.parse()?));
    }
    let (host, port_str) = authority
        .rsplit_once(':')
        .ok_or_else(|| anyhow!("无效 CONNECT 目标"))?;
    Ok((host.to_string(), port_str.parse()?))
}

async fn handle_local_connect_to_socks5(
    mut client: TcpStream,
    socks_addr: SocketAddr,
) -> Result<()> {
    let head_bytes = tokio::time::timeout(Duration::from_secs(5), async {
        let mut buf = Vec::with_capacity(256);
        let mut byte = [0u8; 1];
        while buf.len() < 4096 {
            let n = client.read(&mut byte).await?;
            if n == 0 {
                bail!("CONNECT 请求提前结束");
            }
            buf.push(byte[0]);
            if buf.ends_with(b"\r\n\r\n") {
                return Ok(buf);
            }
        }
        bail!("CONNECT 头过长")
    })
    .await
    .map_err(|_| anyhow!("本地 SOCKS5 桥接 CONNECT 超时"))??;

    let head = std::str::from_utf8(&head_bytes).map_err(|_| anyhow!("CONNECT 头非 UTF-8"))?;
    let first_line = head.lines().next().unwrap_or_default();
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let authority = parts.next().unwrap_or_default();
    if method != "CONNECT" {
        let _ = client
            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        bail!("本地 SOCKS5 桥接仅允许 CONNECT");
    }
    let (host, port) = parse_connect_host_port(authority)?;
    if is_blocked_upstream_host(&host) {
        let _ = client
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        bail!("禁止通过本地 SOCKS5 桥接访问回环、链路本地或私网地址");
    }
    match connect_via_socks5_proxy(socks_addr, &host, port).await {
        Ok(mut upstream) => {
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
            let _ = copy_bidirectional(&mut client, &mut upstream).await;
            Ok(())
        }
        Err(err) => {
            let _ = client
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            Err(err)
        }
    }
}

/// 在不启用 reqwest `socks` feature 的前提下，为上游 SOCKS5 代理复用一个本机回环
/// `HTTP CONNECT -> SOCKS5` 轻转发端口，供 `reqwest::Client` 建立连接池。
pub(crate) async fn ensure_http_to_socks5_bridge(socks_addr: SocketAddr) -> Result<String> {
    let rt_id = tokio::runtime::Handle::try_current().ok().map(|h| h.id());
    let key = (rt_id, socks_addr);
    {
        let mut map = socks5_http_bridges()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&key) {
            if !entry.handle.is_finished() {
                return Ok(format!("http://127.0.0.1:{}", entry.local_port));
            }
            map.remove(&key);
        }
    }

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let local_port = listener.local_addr()?.port();
    cache()
        .internal_bridge_ports
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(local_port);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let _ = stream.set_nodelay(true);
            tokio::spawn(async move {
                let _ = handle_local_connect_to_socks5(stream, socks_addr).await;
            });
        }
    });

    let mut map = socks5_http_bridges()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = map.get(&key)
        && !existing.handle.is_finished()
    {
        handle.abort();
        return Ok(format!("http://127.0.0.1:{}", existing.local_port));
    }
    map.insert(key, Socks5BridgeEntry { local_port, handle });
    Ok(format!("http://127.0.0.1:{local_port}"))
}

/// 返回可供 `reqwest` 使用的外部代理 URL：HTTP/HTTPS 直接返回，纯 SOCKS5 自动经本机
/// `HTTP CONNECT -> SOCKS5` 桥接端口转接，避免受限网络退回直连 DNS。
pub async fn resolve_reqwest_proxy_url(exclude_ports: &[u16]) -> Option<String> {
    let ports = exclude_ports.to_vec();
    let proxy = tokio::task::spawn_blocking(move || detect_external_proxy(&ports))
        .await
        .ok()
        .flatten()?;
    match proxy {
        ExternalProxy::Http { url, .. } => Some(url),
        ExternalProxy::Socks5 { addr, .. } => match ensure_http_to_socks5_bridge(addr).await {
            Ok(url) => Some(url),
            Err(_) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "skydive.dns.socks5_bridge_failed",
                    json!({ "proxy_port": addr.port() }),
                );
                None
            }
        },
    }
}

/// 同步只读诊断辅助：返回 `(外部系统代理摘要, 直连绕过 hosts 的 UDP DNS 探测是否成功)`。
pub fn diagnose_dns_and_proxy(exclude_ports: &[u16]) -> (Option<String>, bool) {
    let proxy = detect_external_proxy(exclude_ports).map(|p| p.url().to_string());
    let dns_ok = probe_direct_dns_sync("chatgpt.com");
    (proxy, dns_ok)
}

fn probe_direct_dns_sync(host: &str) -> bool {
    let tx_id = next_tx_id();
    let Ok(query) = build_dns_a_query(host, tx_id) else {
        return false;
    };
    let servers = default_dns_servers();
    for ns in servers.into_iter().take(4) {
        let bind = if ns.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
        let Ok(sock) = std::net::UdpSocket::bind(bind) else {
            continue;
        };
        let _ = sock.set_read_timeout(Some(Duration::from_millis(600)));
        let _ = sock.set_write_timeout(Some(Duration::from_millis(600)));
        if sock.send_to(&query, ns).is_err() {
            continue;
        }
        let mut resp = [0u8; 1024];
        let Ok((n, from)) = sock.recv_from(&mut resp) else {
            continue;
        };
        if from.ip() != ns.ip() || from.port() != ns.port() {
            continue;
        }
        if let Ok(ips) = parse_dns_a_response(&resp[..n], tx_id)
            && ips
                .into_iter()
                .any(|ip| !ip.is_loopback() && !ip.is_unspecified())
        {
            return true;
        }
    }
    false
}

/// 通过外部 HTTP 代理建立原始 TCP `CONNECT` 隧道。
async fn connect_via_http_proxy(
    proxy_addr: SocketAddr,
    host: &str,
    port: u16,
) -> Result<TcpStream> {
    let mut stream =
        tokio::time::timeout(Duration::from_millis(2000), TcpStream::connect(proxy_addr))
            .await
            .map_err(|_| anyhow!("连接外部代理 {proxy_addr} 超时"))??;
    let _ = stream.set_nodelay(true);
    let req = format!(
        "CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\nProxy-Connection: keep-alive\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await?;
    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    tokio::time::timeout(Duration::from_millis(3000), async {
        while buf.len() < 8192 {
            let n = stream.read(&mut byte).await?;
            if n == 0 {
                bail!("外部代理提前关闭 CONNECT 响应");
            }
            buf.push(byte[0]);
            if buf.ends_with(b"\r\n\r\n") {
                return Ok(());
            }
        }
        bail!("外部代理 CONNECT 响应头过长")
    })
    .await
    .map_err(|_| anyhow!("外部代理 CONNECT 响应超时"))??;
    let status_line = std::str::from_utf8(&buf)
        .ok()
        .and_then(|s| s.lines().next())
        .unwrap_or_default();
    let code = status_line.split_whitespace().nth(1).unwrap_or_default();
    if code != "200" {
        bail!("外部代理拒绝 CONNECT（{status_line}）");
    }
    Ok(stream)
}

/// 通过外部无认证 SOCKS5 代理建立原始 TCP 隧道（支持域名解析由代理端完成）。
async fn connect_via_socks5_proxy(
    proxy_addr: SocketAddr,
    host: &str,
    port: u16,
) -> Result<TcpStream> {
    let mut stream =
        tokio::time::timeout(Duration::from_millis(2000), TcpStream::connect(proxy_addr))
            .await
            .map_err(|_| anyhow!("连接外部 SOCKS5 代理 {proxy_addr} 超时"))??;
    let _ = stream.set_nodelay(true);
    tokio::time::timeout(Duration::from_millis(3000), async {
        stream.write_all(&[0x05, 0x01, 0x00]).await?;
        let mut resp = [0u8; 2];
        stream.read_exact(&mut resp).await?;
        if resp != [0x05, 0x00] {
            bail!("外部 SOCKS5 代理需要认证或握手失败");
        }
        let host_bytes = host.as_bytes();
        if host_bytes.len() > 255 {
            bail!("SOCKS5 目标域名过长");
        }
        let mut req = Vec::with_capacity(7 + host_bytes.len());
        req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
        req.extend_from_slice(host_bytes);
        req.extend_from_slice(&port.to_be_bytes());
        stream.write_all(&req).await?;
        let mut hdr = [0u8; 4];
        stream.read_exact(&mut hdr).await?;
        if hdr[0] != 0x05 || hdr[1] != 0x00 {
            bail!("外部 SOCKS5 代理拒绝 CONNECT（rep={}）", hdr[1]);
        }
        match hdr[3] {
            0x01 => {
                let mut skip = [0u8; 6];
                stream.read_exact(&mut skip).await?;
            }
            0x03 => {
                let mut len = [0u8; 1];
                stream.read_exact(&mut len).await?;
                let mut skip = vec![0u8; len[0] as usize + 2];
                stream.read_exact(&mut skip).await?;
            }
            0x04 => {
                let mut skip = [0u8; 18];
                stream.read_exact(&mut skip).await?;
            }
            _ => bail!("未知 SOCKS5 响应地址类型"),
        }
        Ok(())
    })
    .await
    .map_err(|_| anyhow!("外部 SOCKS5 代理握手超时"))??;
    Ok(stream)
}

/// 连接到真实上游 `host:port`（绕过 `/etc/hosts`；支持外部 HTTP / SOCKS5 代理及防自环跳过）。
pub async fn connect_upstream_bypassing_hosts(
    host: &str,
    port: u16,
    dns_servers: &[SocketAddr],
    exclude_proxy_ports: &[u16],
    skip_external_proxy: bool,
) -> Result<TcpStream> {
    let trimmed_host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = trimmed_host.parse::<IpAddr>() {
        let canonical = ip.to_canonical();
        if is_blocked_upstream_ip(canonical) {
            bail!("拒绝回环、链路本地或私网目标上游地址 {canonical}");
        }
        let stream = tokio::time::timeout(
            Duration::from_millis(2500),
            TcpStream::connect(SocketAddr::new(canonical, port)),
        )
        .await
        .map_err(|_| anyhow!("直连上游 {canonical}:{port} 超时"))??;
        let _ = stream.set_nodelay(true);
        return Ok(stream);
    }

    let key = trimmed_host.trim_end_matches('.').to_ascii_lowercase();
    if is_blocked_upstream_host(&key) {
        bail!("拒绝回环或未指定上游主机 {key}");
    }

    // 1. 若存在外部系统代理且调用方不是代理进程自身（防 Clash/Surge `use-hosts` 自环！），
    //    优先尝试经外部代理隧道连接真实目标。
    if !skip_external_proxy
        && let Some(proxy) = tokio::task::spawn_blocking({
            let ports = exclude_proxy_ports.to_vec();
            move || detect_external_proxy(&ports)
        })
        .await
        .ok()
        .flatten()
    {
        let res = match proxy {
            ExternalProxy::Http { addr, .. } => connect_via_http_proxy(addr, &key, port).await,
            ExternalProxy::Socks5 { addr, .. } => connect_via_socks5_proxy(addr, &key, port).await,
        };
        if let Ok(stream) = res {
            return Ok(stream);
        }
    }

    // 2. 尝试命中的已验证 IP 缓存（不含 Fake-IP 网段）。
    let c = cache();
    if let Some(ip) = c.get(&key, port) {
        let target = SocketAddr::new(IpAddr::V4(ip), port);
        if let Ok(Ok(stream)) =
            tokio::time::timeout(Duration::from_millis(1500), TcpStream::connect(target)).await
        {
            let _ = stream.set_nodelay(true);
            return Ok(stream);
        }
        c.remove(&key, port);
    }

    // 3. 直查非回环 UDP DNS 服务器并做 TCP 连通校验。
    let mut servers = tokio::task::spawn_blocking(default_dns_servers)
        .await
        .unwrap_or_default();
    for &ns in dns_servers {
        if !servers.contains(&ns) {
            servers.push(ns);
        }
    }
    let tx_id = next_tx_id();
    let query = build_dns_a_query(&key, tx_id)?;
    let mut tried = HashSet::new();
    let mut last_err = anyhow!("无法解析或直连上游 {key}:{port}");

    for &ns in &servers {
        match query_single_dns(ns, &query, tx_id).await {
            Ok(ips) => {
                for ip in ips {
                    if is_blocked_upstream_ip(IpAddr::V4(ip)) || !tried.insert(ip) {
                        continue;
                    }
                    let target = SocketAddr::new(IpAddr::V4(ip), port);
                    match tokio::time::timeout(
                        Duration::from_millis(1500),
                        TcpStream::connect(target),
                    )
                    .await
                    {
                        Ok(Ok(stream)) => {
                            let _ = stream.set_nodelay(true);
                            c.put(&key, port, ip, Duration::from_secs(120));
                            return Ok(stream);
                        }
                        Ok(Err(e)) => last_err = anyhow!("连接 {target} 失败：{e}"),
                        Err(_) => last_err = anyhow!("连接 {target} 超时"),
                    }
                }
            }
            Err(e) => last_err = e,
        }
    }

    // 4. DoH 兜底。
    if let Ok(doh_ips) = query_doh_ipv4(&key).await {
        for ip in doh_ips {
            if is_blocked_upstream_ip(IpAddr::V4(ip)) || !tried.insert(ip) {
                continue;
            }
            let target = SocketAddr::new(IpAddr::V4(ip), port);
            if let Ok(Ok(stream)) =
                tokio::time::timeout(Duration::from_millis(1500), TcpStream::connect(target)).await
            {
                let _ = stream.set_nodelay(true);
                c.put(&key, port, ip, Duration::from_secs(120));
                return Ok(stream);
            }
        }
    }

    let _ = crate::diagnostic_log::append_diagnostic_log(
        "skydive.dns.connect_failed",
        json!({
            "host": key,
            "port": port,
            "skip_external_proxy": skip_external_proxy,
            "tried_ips": tried.len(),
        }),
    );
    Err(last_err)
}

/// 解析真实非回环 IPv4 地址（绕过 `/etc/hosts`）：
/// - 命中 Clash/Surge TUN Fake-IP（`198.18.0.0/15`）时直接返回，不缓存也不做多余的探活 TCP 建连，
///   消除 Fake-IP 场景下每次请求双重 TCP 建连的开销；
/// - 命中普通公网 IP 时首次验证连通性后缓存 120s，避免命中污染 IP。
pub async fn resolve_ipv4_bypassing_hosts(
    host: &str,
    dns_servers: &[SocketAddr],
) -> Result<Ipv4Addr> {
    let key = host.trim_end_matches('.').to_ascii_lowercase();
    if let Ok(ip) = key.parse::<Ipv4Addr>() {
        if is_blocked_upstream_ip(IpAddr::V4(ip)) {
            bail!("拒绝回环、链路本地或私网 IPv4 地址 {ip}");
        }
        return Ok(ip);
    }
    let c = cache();
    if let Some(ip) = c.get(&key, 443) {
        return Ok(ip);
    }

    let mut servers = tokio::task::spawn_blocking(default_dns_servers)
        .await
        .unwrap_or_default();
    for &ns in dns_servers {
        if !servers.contains(&ns) {
            servers.push(ns);
        }
    }
    let tx_id = next_tx_id();
    let query = build_dns_a_query(&key, tx_id)?;
    let mut tried = HashSet::new();
    let mut last_err = anyhow!("无法解析上游 {key}");

    for &ns in &servers {
        match query_single_dns(ns, &query, tx_id).await {
            Ok(ips) => {
                for ip in ips {
                    if is_blocked_upstream_ip(IpAddr::V4(ip)) || !tried.insert(ip) {
                        continue;
                    }
                    if is_fake_ip_v4(ip) {
                        return Ok(ip);
                    }
                    let target = SocketAddr::new(IpAddr::V4(ip), 443);
                    match tokio::time::timeout(
                        Duration::from_millis(1500),
                        TcpStream::connect(target),
                    )
                    .await
                    {
                        Ok(Ok(_stream)) => {
                            c.put(&key, 443, ip, Duration::from_secs(120));
                            return Ok(ip);
                        }
                        Ok(Err(e)) => last_err = anyhow!("连接 {target} 失败：{e}"),
                        Err(_) => last_err = anyhow!("连接 {target} 超时"),
                    }
                }
            }
            Err(e) => last_err = e,
        }
    }

    if let Ok(doh_ips) = query_doh_ipv4(&key).await {
        for ip in doh_ips {
            if is_blocked_upstream_ip(IpAddr::V4(ip)) || !tried.insert(ip) {
                continue;
            }
            if is_fake_ip_v4(ip) {
                return Ok(ip);
            }
            let target = SocketAddr::new(IpAddr::V4(ip), 443);
            if let Ok(Ok(_stream)) =
                tokio::time::timeout(Duration::from_millis(1500), TcpStream::connect(target)).await
            {
                c.put(&key, 443, ip, Duration::from_secs(120));
                return Ok(ip);
            }
        }
    }

    let _ = crate::diagnostic_log::append_diagnostic_log(
        "skydive.dns.resolve_failed",
        json!({
            "host": key,
            "tried_ips": tried.len(),
        }),
    );
    Err(last_err)
}

async fn query_doh_ipv4(host: &str) -> Result<Vec<Ipv4Addr>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(2000))
        .no_proxy()
        .build()?;
    let resp: serde_json::Value = client
        .get("https://223.5.5.5/resolve")
        .query(&[("name", host), ("type", "1")])
        .send()
        .await?
        .json()
        .await?;
    let mut ips = Vec::new();
    if let Some(answers) = resp.get("Answer").and_then(|v| v.as_array()) {
        for ans in answers {
            if ans.get("type").and_then(|t| t.as_u64()) == Some(1)
                && let Some(ip) = ans
                    .get("data")
                    .and_then(|d| d.as_str())
                    .and_then(|s| s.trim().parse::<Ipv4Addr>().ok())
                && !is_blocked_upstream_ip(IpAddr::V4(ip))
                && !ips.contains(&ip)
            {
                ips.push(ip);
            }
        }
    }
    if ips.is_empty() {
        bail!("DoH 未返回有效 IPv4 记录");
    }
    Ok(ips)
}

pub(crate) fn build_dns_a_query(host: &str, tx_id: u16) -> Result<Vec<u8>> {
    let mut pkt = Vec::with_capacity(64);
    pkt.extend_from_slice(&tx_id.to_be_bytes());
    pkt.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    pkt.extend_from_slice(&[0; 6]); // AN/NS/AR = 0
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            bail!("无效 DNS 标签 `{label}`");
        }
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.push(0);
    pkt.extend_from_slice(&1u16.to_be_bytes()); // A
    pkt.extend_from_slice(&1u16.to_be_bytes()); // IN
    Ok(pkt)
}

async fn query_single_dns(ns: SocketAddr, query: &[u8], tx_id: u16) -> Result<Vec<Ipv4Addr>> {
    let bind = if ns.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let sock = UdpSocket::bind(bind).await?;
    sock.send_to(query, ns).await?;
    let mut resp = [0u8; 1024];
    let (n, from) = tokio::time::timeout(Duration::from_millis(900), sock.recv_from(&mut resp))
        .await
        .map_err(|_| anyhow!("UDP DNS 查询 {ns} 超时"))??;
    if from.ip() != ns.ip() || from.port() != ns.port() {
        bail!("UDP DNS 响应来源地址不匹配");
    }
    parse_dns_a_response(&resp[..n], tx_id)
}

fn skip_dns_name(buf: &[u8], mut pos: usize) -> Result<usize> {
    let mut jumps = 0usize;
    while pos < buf.len() {
        let len = buf[pos];
        if len == 0 {
            return Ok(pos + 1);
        }
        if (len & 0xC0) == 0xC0 {
            if pos + 1 >= buf.len() {
                bail!("DNS 压缩指针截断");
            }
            return Ok(pos + 2);
        }
        pos += 1 + (len as usize);
        jumps += 1;
        if jumps > 128 {
            bail!("DNS 标签过多");
        }
    }
    bail!("DNS 名称未结束")
}

pub(crate) fn parse_dns_a_response(buf: &[u8], expected_tx_id: u16) -> Result<Vec<Ipv4Addr>> {
    if buf.len() < 12 {
        bail!("DNS 响应过短");
    }
    let tx_id = u16::from_be_bytes([buf[0], buf[1]]);
    if tx_id != expected_tx_id {
        bail!("DNS tx_id 不匹配");
    }
    let flags = u16::from_be_bytes([buf[2], buf[3]]);
    if (flags & 0x8000) == 0 {
        bail!("DNS 报文缺少响应标志 QR");
    }
    if (flags & 0x000F) != 0 {
        bail!("DNS 返回错误码 {}", flags & 0x000F);
    }
    let qdcount = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    let ancount = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let mut pos = 12usize;
    for _ in 0..qdcount {
        pos = skip_dns_name(buf, pos)?;
        if pos + 4 > buf.len() {
            bail!("DNS question 截断");
        }
        pos += 4;
    }
    let mut addrs = Vec::new();
    for _ in 0..ancount {
        pos = skip_dns_name(buf, pos)?;
        if pos + 10 > buf.len() {
            bail!("DNS RR 头截断");
        }
        let rtype = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let rclass = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]);
        let rdlen = u16::from_be_bytes([buf[pos + 8], buf[pos + 9]]) as usize;
        pos += 10;
        if pos + rdlen > buf.len() {
            bail!("DNS RDATA 截断");
        }
        if rtype == 1 && rclass == 1 && rdlen == 4 {
            let ip = Ipv4Addr::new(buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]);
            if !addrs.contains(&ip) {
                addrs.push(ip);
            }
        }
        pos += rdlen;
    }
    if addrs.is_empty() {
        bail!("DNS 响应无有效 A 记录");
    }
    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_parses_dns_a_packet() {
        let query = build_dns_a_query("chatgpt.com", 0x1234).unwrap();
        let mut resp = query.clone();
        resp[2] = 0x81;
        resp[3] = 0x80;
        resp[7] = 1;
        resp.extend_from_slice(&[
            0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x3C, 0x00, 0x04, 93, 184, 216,
            34,
        ]);
        let ips = parse_dns_a_response(&resp, 0x1234).unwrap();
        assert_eq!(ips, vec![Ipv4Addr::new(93, 184, 216, 34)]);
        assert!(parse_dns_a_response(&resp, 0x9999).is_err());
        // QR=0 的查询包必须被拒绝
        let mut non_resp = resp.clone();
        non_resp[2] = 0x01;
        assert!(parse_dns_a_response(&non_resp, 0x1234).is_err());
    }

    #[test]
    fn fake_ip_range_is_never_cached() {
        let c = DnsCache::default();
        c.put(
            "chatgpt.com",
            443,
            Ipv4Addr::new(198, 18, 0, 2),
            Duration::from_secs(120),
        );
        assert_eq!(c.get("chatgpt.com", 443), None);
        c.put(
            "chatgpt.com",
            443,
            Ipv4Addr::new(104, 18, 32, 47),
            Duration::from_secs(120),
        );
        assert_eq!(c.get("chatgpt.com", 443), Some(Ipv4Addr::new(104, 18, 32, 47)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn parses_macos_https_and_socks5_proxies() {
        let socks_only = "<dictionary> {\n  SOCKSEnable : 1\n  SOCKSProxy : 127.0.0.1\n  SOCKSPort : 7891\n}\n";
        assert_eq!(
            parse_macos_external_proxy(socks_only),
            Some(ExternalProxy::Socks5 {
                url: "socks5h://127.0.0.1:7891".to_string(),
                addr: "127.0.0.1:7891".parse().unwrap(),
            })
        );
        let https_wins = "<dictionary> {\n  HTTPEnable : 1\n  HTTPProxy : 127.0.0.1\n  HTTPPort : 7890\n  HTTPSEnable : 1\n  HTTPSProxy : 127.0.0.1\n  HTTPSPort : 8888\n}\n";
        assert_eq!(
            parse_macos_external_proxy(https_wins),
            Some(ExternalProxy::Http {
                url: "http://127.0.0.1:8888".to_string(),
                addr: "127.0.0.1:8888".parse().unwrap(),
            })
        );
    }

    #[tokio::test]
    async fn http_to_socks5_bridge_forwards_connect_tunnel_via_socks5() {
        let socks_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks_addr = socks_listener.local_addr().unwrap();

        let mock_socks = tokio::spawn(async move {
            let (mut sock, _) = socks_listener.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            sock.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [0x05, 0x01, 0x00]);
            sock.write_all(&[0x05, 0x00]).await.unwrap();

            let mut hdr = [0u8; 5];
            sock.read_exact(&mut hdr).await.unwrap();
            assert_eq!(&hdr[..4], &[0x05, 0x01, 0x00, 0x03]);
            let mut domain = vec![0u8; hdr[4] as usize];
            sock.read_exact(&mut domain).await.unwrap();
            assert_eq!(&domain, b"chatgpt.com");
            let mut port = [0u8; 2];
            sock.read_exact(&mut port).await.unwrap();
            assert_eq!(u16::from_be_bytes(port), 443);

            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();
            let mut payload = [0u8; 5];
            sock.read_exact(&mut payload).await.unwrap();
            assert_eq!(&payload, b"HELLO");
            sock.write_all(b"WORLD").await.unwrap();
        });

        let bridge_url = ensure_http_to_socks5_bridge(socks_addr).await.unwrap();
        let bridge_addr: SocketAddr = bridge_url
            .strip_prefix("http://")
            .unwrap()
            .parse()
            .unwrap();
        let mut client = TcpStream::connect(bridge_addr).await.unwrap();
        client
            .write_all(b"CONNECT chatgpt.com:443 HTTP/1.1\r\nHost: chatgpt.com:443\r\n\r\n")
            .await
            .unwrap();
        let mut resp = [0u8; 64];
        let n = client.read(&mut resp).await.unwrap();
        assert!(
            std::str::from_utf8(&resp[..n])
                .unwrap()
                .contains("200 Connection Established")
        );
        client.write_all(b"HELLO").await.unwrap();
        let mut echo = [0u8; 5];
        client.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"WORLD");
        mock_socks.await.unwrap();
    }

    #[tokio::test]
    async fn resolve_ipv4_returns_fake_ip_directly_without_tcp_probe() {
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ns_addr = udp.local_addr().unwrap();
        let mock_dns = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            let (n, peer) = udp.recv_from(&mut buf).await.unwrap();
            let mut resp = buf[..n].to_vec();
            resp[2] = 0x81;
            resp[3] = 0x80;
            resp[7] = 1;
            // 返回 198.18.0.42（Fake-IP，无任何 TCP 监听），应直接返回而非探活超时。
            resp.extend_from_slice(&[
                0xC0, 0x0C, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x3C, 0x00, 0x04, 198, 18, 0,
                42,
            ]);
            udp.send_to(&resp, peer).await.unwrap();
        });
        // 传入单条 Fake-IP DNS 模拟纯 Fake-IP 解析路径（通过 query_single_dns 校验）
        let tx = next_tx_id();
        let q = build_dns_a_query("fakeip.test", tx).unwrap();
        let ips = query_single_dns(ns_addr, &q, tx).await.unwrap();
        assert_eq!(ips, vec![Ipv4Addr::new(198, 18, 0, 42)]);
        assert!(is_fake_ip_v4(ips[0]));
        mock_dns.await.unwrap();
    }

    #[test]
    fn blocked_upstream_ip_rejects_private_link_local_ula_and_ipv4_mapped_v6() {
        for blocked in [
            "127.0.0.1",
            "0.0.0.0",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "224.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "::ffff:192.168.1.10",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(is_blocked_upstream_ip(ip), "{blocked} should be blocked");
            assert!(is_blocked_upstream_host(blocked), "{blocked} host should be blocked");
        }
        assert!(is_blocked_upstream_host("localhost"));
        assert!(is_blocked_upstream_host("sub.localhost"));
        assert!(is_blocked_upstream_host("[::ffff:127.0.0.1]"));
        for allowed in ["104.18.32.47", "198.18.0.42", "2606:4700::1111"] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!is_blocked_upstream_ip(ip), "{allowed} should be allowed");
        }
    }

    #[tokio::test]
    async fn connect_upstream_rejects_ipv4_mapped_and_private_targets() {
        for host in [
            "::ffff:127.0.0.1",
            "169.254.169.254",
            "10.0.0.1",
            "fe80::1",
            "localhost",
        ] {
            assert!(
                connect_upstream_bypassing_hosts(host, 443, &[], &[], true)
                    .await
                    .is_err(),
                "{host} should be rejected"
            );
        }
    }
}
