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
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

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
    raw.filter(|p| {
        let addr = match p {
            ExternalProxy::Http { addr, .. } | ExternalProxy::Socks5 { addr, .. } => *addr,
        };
        !(addr.ip().is_loopback() && exclude_ports.contains(&addr.port()))
    })
}

/// 返回可供 `reqwest` 使用的外部代理 URL（跳过 SOCKS5 当 reqwest 未开 socks feature 时返回 None 走直连 DNS）。
pub fn external_http_proxy_url(exclude_ports: &[u16]) -> Option<String> {
    match detect_external_proxy(exclude_ports)? {
        ExternalProxy::Http { url, .. } => Some(url),
        ExternalProxy::Socks5 { .. } => None,
    }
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
    if let Ok(ip) = host.parse::<IpAddr>() {
        if ip.is_loopback() || ip.is_unspecified() {
            bail!("拒绝回环或未指定上游地址 {ip}");
        }
        let stream = tokio::time::timeout(
            Duration::from_millis(2500),
            TcpStream::connect(SocketAddr::new(ip, port)),
        )
        .await
        .map_err(|_| anyhow!("直连上游 {ip}:{port} 超时"))??;
        let _ = stream.set_nodelay(true);
        return Ok(stream);
    }

    let key = host.trim_end_matches('.').to_ascii_lowercase();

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
                    if ip.is_loopback() || ip.is_unspecified() || !tried.insert(ip) {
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
            if ip.is_loopback() || ip.is_unspecified() || !tried.insert(ip) {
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

    Err(last_err)
}

/// 解析经连通性验证的真实非回环 IPv4 地址（绕过 `/etc/hosts`，绝不缓存坏 IP 或 Fake-IP）。
pub async fn resolve_ipv4_bypassing_hosts(
    host: &str,
    dns_servers: &[SocketAddr],
) -> Result<Ipv4Addr> {
    let key = host.trim_end_matches('.').to_ascii_lowercase();
    if let Ok(ip) = key.parse::<Ipv4Addr>() {
        if ip.is_loopback() || ip.is_unspecified() {
            bail!("拒绝回环或未指定 IPv4 地址 {ip}");
        }
        return Ok(ip);
    }
    if let Some(ip) = cache().get(&key, 443) {
        return Ok(ip);
    }
    let stream = connect_upstream_bypassing_hosts(&key, 443, dns_servers, &[], true).await?;
    match stream.peer_addr()?.ip() {
        IpAddr::V4(v4) => Ok(v4),
        IpAddr::V6(_) => bail!("预期 IPv4 上游地址"),
    }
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
                && !ip.is_loopback()
                && !ip.is_unspecified()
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
}
