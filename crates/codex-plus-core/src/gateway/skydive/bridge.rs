//! 官方 Skydive.app 按进程分流桥接代理（Split-TLS + 本机 SOCKS5 / HTTP CONNECT）。
//!
//! 参考 SkyBridge 架构，完全内置在 Codex++ 内：
//! - 使用 macOS `libproc` 在读取首个字节前识别回环 TCP 连接的发起进程；
//! - 非目标进程（Chrome / Safari / ChatGPT.app / Codex 等）直接 L4 原始 TCP 透传到真实
//!   `chatgpt.com:443`，完全不解密 TLS；
//! - 目标进程（`Skydive.app`）在开启桥接时经本地 `chatgpt.com` 证书终结 TLS：
//!   - `POST /realtime/sd` / `POST /v1/connect` 交由 Codex++ 中转引擎（复用已选供应商与协议），
//!     不向第三方中转泄漏官方 ChatGPT 账号凭据；
//!   - `GET/HEAD /robots.txt`、`POST /ces/v1/rgstr` 本地快速应答；
//!   - 其余所有路径（含账号与权限检查）透明转发到真实 `chatgpt.com`，不伪造官方权限或额度。

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use super::{Binding, Error, dns};

pub const DEFAULT_SPLIT_PORT: u16 = 8443;
pub const DEFAULT_PROXY_PORT: u16 = 18443;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 10 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub exe_path: String,
    pub process_name: String,
}

#[cfg(target_os = "macos")]
mod darwin_libproc {
    use super::ProcessIdentity;
    use std::ffi::c_void;
    use std::path::Path;
    use std::sync::Mutex;

    const PROC_ALL_PIDS: u32 = 1;
    const PROC_PIDLISTFDS: i32 = 1;
    const PROX_FDTYPE_SOCKET: u32 = 2;
    const PROC_PIDFDSOCKETINFO: i32 = 3;
    const PROC_PIDPATHINFO_MAXSIZE: u32 = 4096;

    // 与 macOS SDK `<sys/proc_info.h>` 布局一致（arm64 / x86_64 均相同）。
    const SOCKET_FDINFO_SIZE: usize = 792;
    const OFFSET_SOI_PROTOCOL: usize = 180;
    const OFFSET_SOI_KIND: usize = 256;
    const OFFSET_INSI_FPORT: usize = 264;
    const OFFSET_INSI_LPORT: usize = 268;
    const IPPROTO_TCP: i32 = 6;
    const SOCKINFO_TCP: i32 = 2;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ProcFdInfo {
        proc_fd: i32,
        proc_fdtype: u32,
    }

    unsafe extern "C" {
        fn proc_listpids(kind: u32, typeinfo: u32, buffer: *mut c_void, buffersize: i32) -> i32;
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut c_void,
            buffersize: i32,
        ) -> i32;
        fn proc_pidfdinfo(
            pid: i32,
            fd: i32,
            flavor: i32,
            buffer: *mut c_void,
            buffersize: i32,
        ) -> i32;
        fn proc_pidpath(pid: i32, buffer: *mut c_void, buffersize: u32) -> i32;
    }

    static RECENT_MATCH_PID: Mutex<Option<u32>> = Mutex::new(None);

    fn pid_owns_tcp_client_port(pid: i32, client_port: u16, listener_port: u16) -> bool {
        if pid <= 0 {
            return false;
        }
        let mut fds = vec![ProcFdInfo::default(); 256];
        let mut bytes = unsafe {
            proc_pidinfo(
                pid,
                PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast::<c_void>(),
                (fds.len() * std::mem::size_of::<ProcFdInfo>()) as i32,
            )
        };
        if bytes <= 0 {
            return false;
        }
        if bytes as usize == fds.len() * std::mem::size_of::<ProcFdInfo>() {
            fds.resize(2048, ProcFdInfo::default());
            bytes = unsafe {
                proc_pidinfo(
                    pid,
                    PROC_PIDLISTFDS,
                    0,
                    fds.as_mut_ptr().cast::<c_void>(),
                    (fds.len() * std::mem::size_of::<ProcFdInfo>()) as i32,
                )
            };
            if bytes <= 0 {
                return false;
            }
        }
        let count = (bytes as usize) / std::mem::size_of::<ProcFdInfo>();
        let mut sfi = [0u8; SOCKET_FDINFO_SIZE];

        for entry in &fds[..count] {
            if entry.proc_fdtype != PROX_FDTYPE_SOCKET {
                continue;
            }
            let r = unsafe {
                proc_pidfdinfo(
                    pid,
                    entry.proc_fd,
                    PROC_PIDFDSOCKETINFO,
                    sfi.as_mut_ptr().cast::<c_void>(),
                    SOCKET_FDINFO_SIZE as i32,
                )
            };
            if (r as usize) < OFFSET_INSI_LPORT + 4 {
                continue;
            }
            let soi_proto = i32::from_ne_bytes(
                sfi[OFFSET_SOI_PROTOCOL..OFFSET_SOI_PROTOCOL + 4]
                    .try_into()
                    .unwrap(),
            );
            let soi_kind = i32::from_ne_bytes(
                sfi[OFFSET_SOI_KIND..OFFSET_SOI_KIND + 4]
                    .try_into()
                    .unwrap(),
            );
            if soi_kind != SOCKINFO_TCP && soi_proto != IPPROTO_TCP {
                continue;
            }
            let raw_fport = i32::from_ne_bytes(
                sfi[OFFSET_INSI_FPORT..OFFSET_INSI_FPORT + 4]
                    .try_into()
                    .unwrap(),
            );
            let raw_lport = i32::from_ne_bytes(
                sfi[OFFSET_INSI_LPORT..OFFSET_INSI_LPORT + 4]
                    .try_into()
                    .unwrap(),
            );
            let lport = u16::from_be((raw_lport & 0xFFFF) as u16);
            let fport = u16::from_be((raw_fport & 0xFFFF) as u16);

            // 经 pf rdr :443 -> :8443 时客户端看到 fport == 443；直连时 fport == listener_port。
            if lport == client_port
                && lport != listener_port
                && (fport == listener_port || fport == 443)
            {
                return true;
            }
        }
        false
    }

    fn pid_identity(pid: u32) -> ProcessIdentity {
        let mut path_buf = vec![0u8; PROC_PIDPATHINFO_MAXSIZE as usize];
        let len = unsafe {
            proc_pidpath(
                pid as i32,
                path_buf.as_mut_ptr().cast::<c_void>(),
                PROC_PIDPATHINFO_MAXSIZE,
            )
        };
        let exe_path = if len > 0 {
            String::from_utf8_lossy(&path_buf[..len as usize]).into_owned()
        } else {
            String::new()
        };
        let process_name = Path::new(&exe_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        ProcessIdentity {
            pid,
            exe_path,
            process_name,
        }
    }

    pub fn lookup_local_tcp_owner(client_port: u16, listener_port: u16) -> Option<ProcessIdentity> {
        let self_pid = std::process::id();
        if pid_owns_tcp_client_port(self_pid as i32, client_port, listener_port) {
            return Some(pid_identity(self_pid));
        }
        if let Some(cached) = *RECENT_MATCH_PID.lock().unwrap_or_else(|e| e.into_inner())
            && cached != self_pid
            && pid_owns_tcp_client_port(cached as i32, client_port, listener_port)
        {
            return Some(pid_identity(cached));
        }
        let mut pids = vec![0i32; 4096];
        let bytes = unsafe {
            proc_listpids(
                PROC_ALL_PIDS,
                0,
                pids.as_mut_ptr().cast::<c_void>(),
                (pids.len() * std::mem::size_of::<i32>()) as i32,
            )
        };
        if bytes <= 0 {
            return None;
        }
        let count = ((bytes as usize) / std::mem::size_of::<i32>()).min(pids.len());
        for &pid in &pids[..count] {
            if pid <= 0 || pid as u32 == self_pid {
                continue;
            }
            if pid_owns_tcp_client_port(pid, client_port, listener_port) {
                let upid = pid as u32;
                *RECENT_MATCH_PID.lock().unwrap_or_else(|e| e.into_inner()) = Some(upid);
                return Some(pid_identity(upid));
            }
        }
        None
    }
}

pub fn lookup_local_tcp_owner(client_port: u16, listener_port: u16) -> Option<ProcessIdentity> {
    #[cfg(target_os = "macos")]
    {
        darwin_libproc::lookup_local_tcp_owner(client_port, listener_port)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (client_port, listener_port);
        None
    }
}

#[derive(Debug, Default)]
pub struct BridgeStats {
    pub intercepted_connections: AtomicU64,
    pub passthrough_connections: AtomicU64,
    pub answered_offers: AtomicU64,
    pub failed_offers: AtomicU64,
    pub last_error: Mutex<Option<&'static str>>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeActivity {
    pub intercepted_connections: u64,
    pub passthrough_connections: u64,
    pub answered_offers: u64,
    pub failed_offers: u64,
    pub last_error: Option<&'static str>,
}

impl BridgeStats {
    pub fn snapshot(&self) -> BridgeActivity {
        BridgeActivity {
            intercepted_connections: self.intercepted_connections.load(Ordering::Relaxed),
            passthrough_connections: self.passthrough_connections.load(Ordering::Relaxed),
            answered_offers: self.answered_offers.load(Ordering::Relaxed),
            failed_offers: self.failed_offers.load(Ordering::Relaxed),
            last_error: *self.last_error.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BridgeProxyConfig {
    pub split_bind_addr: SocketAddr,
    pub proxy_bind_addr: Option<SocketAddr>,
    pub bind_ipv6_loopback: bool,
    pub intercept_processes: Vec<String>,
    pub intercept_pids: HashSet<u32>,
    pub passthrough_upstream_host: String,
    pub passthrough_upstream_port: u16,
    /// 测试注入：L4 原始透传目标覆盖（不触网）。
    pub passthrough_upstream_override: Option<SocketAddr>,
    /// 测试注入：TLS 终结后的非信令 HTTP 回退基址覆盖（不触网）。
    pub fallback_http_origin_override: Option<String>,
    pub dns_servers: Vec<SocketAddr>,
}

impl Default for BridgeProxyConfig {
    fn default() -> Self {
        Self {
            split_bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_SPLIT_PORT),
            proxy_bind_addr: Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                DEFAULT_PROXY_PORT,
            )),
            bind_ipv6_loopback: true,
            intercept_processes: vec!["Skydive".to_string()],
            intercept_pids: HashSet::new(),
            passthrough_upstream_host: "chatgpt.com".to_string(),
            passthrough_upstream_port: 443,
            passthrough_upstream_override: None,
            fallback_http_origin_override: None,
            dns_servers: dns::default_dns_servers(),
        }
    }
}

impl BridgeProxyConfig {
    pub fn should_intercept(&self, owner: Option<&ProcessIdentity>) -> bool {
        let Some(proc_id) = owner else {
            return false;
        };
        if self.intercept_pids.contains(&proc_id.pid) {
            return true;
        }
        for pat in &self.intercept_processes {
            let pat = pat.trim();
            if pat.is_empty() {
                continue;
            }
            if pat.contains('/') {
                if proc_id
                    .exe_path
                    .to_ascii_lowercase()
                    .contains(&pat.to_ascii_lowercase())
                {
                    return true;
                }
            } else if proc_id.process_name.eq_ignore_ascii_case(pat) {
                return true;
            }
        }
        false
    }
}

/// 正在运行的桥接实例（Split-TLS + SOCKS5/HTTP CONNECT 代理）。
pub struct RunningBridgeProxy {
    pub split_addr: SocketAddr,
    pub split_ipv6_addr: Option<SocketAddr>,
    pub proxy_addr: Option<SocketAddr>,
    pub stats: Arc<BridgeStats>,
    intercept_enabled: Arc<AtomicBool>,
    handles: Vec<JoinHandle<()>>,
}

impl RunningBridgeProxy {
    pub fn set_intercept_enabled(&self, enabled: bool) {
        self.intercept_enabled.store(enabled, Ordering::Release);
    }

    pub fn is_intercept_enabled(&self) -> bool {
        self.intercept_enabled.load(Ordering::Acquire)
    }

    pub fn abort(&self) {
        for handle in &self.handles {
            handle.abort();
        }
    }
}

impl Drop for RunningBridgeProxy {
    fn drop(&mut self) {
        self.abort();
    }
}

/// 启动内置按进程分流 Split-TLS 代理及（可选）本机 SOCKS5 / HTTP CONNECT 双协议代理。
pub async fn spawn_bridge_proxy(
    config: BridgeProxyConfig,
    tls_acceptor: TlsAcceptor,
    binding: Arc<Binding>,
) -> Result<RunningBridgeProxy> {
    let split_listener = match TcpListener::bind(config.split_bind_addr).await {
        Ok(l) => l,
        Err(_) if config.split_bind_addr.port() != 0 => TcpListener::bind(SocketAddr::new(
            config.split_bind_addr.ip(),
            0,
        ))
        .await
        .context("绑定 Split-TLS 回环端口失败")?,
        Err(err) => return Err(err).context("绑定 Split-TLS 回环端口失败"),
    };
    let split_addr = split_listener.local_addr()?;

    let proxy_listener = match config.proxy_bind_addr {
        Some(addr) => match TcpListener::bind(addr).await {
            Ok(l) => Some(l),
            Err(_) if addr.port() != 0 => {
                TcpListener::bind(SocketAddr::new(addr.ip(), 0)).await.ok()
            }
            Err(_) => None,
        },
        None => None,
    };
    let proxy_addr = proxy_listener.as_ref().and_then(|l| l.local_addr().ok());

    let mut exclude_ports = vec![split_addr.port()];
    if let Some(pa) = proxy_addr {
        exclude_ports.push(pa.port());
    }
    let exclude_ports = Arc::new(exclude_ports);
    let stats = Arc::new(BridgeStats::default());
    let intercept_enabled = Arc::new(AtomicBool::new(true));
    let shared_cfg = Arc::new(config);
    let mut handles = Vec::new();

    let split_ipv6_addr = if shared_cfg.bind_ipv6_loopback
        && split_addr.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST)
        && split_addr.port() != 0
    {
        let v6_target = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), split_addr.port());
        match TcpListener::bind(v6_target).await {
            Ok(v6_listener) => {
                let addr = v6_listener.local_addr().ok();
                handles.push(spawn_split_loop(
                    v6_listener,
                    Arc::clone(&shared_cfg),
                    tls_acceptor.clone(),
                    Arc::clone(&binding),
                    Arc::clone(&stats),
                    Arc::clone(&intercept_enabled),
                    Arc::clone(&exclude_ports),
                ));
                addr
            }
            Err(_) => None,
        }
    } else {
        None
    };

    handles.push(spawn_split_loop(
        split_listener,
        Arc::clone(&shared_cfg),
        tls_acceptor.clone(),
        Arc::clone(&binding),
        Arc::clone(&stats),
        Arc::clone(&intercept_enabled),
        Arc::clone(&exclude_ports),
    ));

    if let Some(proxy_listener) = proxy_listener {
        handles.push(spawn_local_proxy_loop(
            proxy_listener,
            Arc::clone(&shared_cfg),
            tls_acceptor,
            binding,
            Arc::clone(&stats),
            Arc::clone(&intercept_enabled),
            exclude_ports,
        ));
    }

    Ok(RunningBridgeProxy {
        split_addr,
        split_ipv6_addr,
        proxy_addr,
        stats,
        intercept_enabled,
        handles,
    })
}

fn spawn_split_loop(
    listener: TcpListener,
    cfg: Arc<BridgeProxyConfig>,
    tls_acceptor: TlsAcceptor,
    binding: Arc<Binding>,
    stats: Arc<BridgeStats>,
    intercept_enabled: Arc<AtomicBool>,
    exclude_ports: Arc<Vec<u16>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let listener_port = listener.local_addr().map(|a| a.port()).unwrap_or(DEFAULT_SPLIT_PORT);
        loop {
            let Ok((stream, peer_addr)) = listener.accept().await else {
                break;
            };
            let _ = stream.set_nodelay(true);
            let owner = lookup_local_tcp_owner(peer_addr.port(), listener_port);
            let intercept =
                intercept_enabled.load(Ordering::Acquire) && cfg.should_intercept(owner.as_ref());

            let cfg_c = Arc::clone(&cfg);
            let tls_c = tls_acceptor.clone();
            let binding_c = Arc::clone(&binding);
            let stats_c = Arc::clone(&stats);
            let exclude_c = Arc::clone(&exclude_ports);

            tokio::spawn(async move {
                if intercept {
                    stats_c.intercepted_connections.fetch_add(1, Ordering::Relaxed);
                    let _ = serve_tls_skydive_connection(
                        stream,
                        tls_c,
                        binding_c,
                        cfg_c,
                        stats_c,
                        exclude_c,
                    )
                    .await;
                } else {
                    stats_c.passthrough_connections.fetch_add(1, Ordering::Relaxed);
                    let _ = splice_raw_tcp_upstream(
                        stream,
                        &cfg_c.passthrough_upstream_host,
                        cfg_c.passthrough_upstream_port,
                        &cfg_c,
                        &exclude_c,
                    )
                    .await;
                }
            });
        }
    })
}

fn spawn_local_proxy_loop(
    listener: TcpListener,
    cfg: Arc<BridgeProxyConfig>,
    tls_acceptor: TlsAcceptor,
    binding: Arc<Binding>,
    stats: Arc<BridgeStats>,
    intercept_enabled: Arc<AtomicBool>,
    exclude_ports: Arc<Vec<u16>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let listen_port = listener
            .local_addr()
            .map(|a| a.port())
            .unwrap_or(DEFAULT_PROXY_PORT);
        loop {
            let Ok((stream, peer_addr)) = listener.accept().await else {
                break;
            };
            let _ = stream.set_nodelay(true);
            let owner = lookup_local_tcp_owner(peer_addr.port(), listen_port);
            let owner_matched =
                intercept_enabled.load(Ordering::Acquire) && cfg.should_intercept(owner.as_ref());
            let cfg_c = Arc::clone(&cfg);
            let tls_c = tls_acceptor.clone();
            let binding_c = Arc::clone(&binding);
            let stats_c = Arc::clone(&stats);
            let exclude_c = Arc::clone(&exclude_ports);

            tokio::spawn(async move {
                let _ = handle_unified_proxy_client(
                    stream,
                    owner_matched,
                    cfg_c,
                    tls_c,
                    binding_c,
                    stats_c,
                    exclude_c,
                )
                .await;
            });
        }
    })
}

/// 同一端口同时兼容 SOCKS5（首字节 `0x05`）与 HTTP `CONNECT`（首字节 `'C'`）。
async fn handle_unified_proxy_client(
    stream: TcpStream,
    owner_matched: bool,
    cfg: Arc<BridgeProxyConfig>,
    tls_acceptor: TlsAcceptor,
    binding: Arc<Binding>,
    stats: Arc<BridgeStats>,
    exclude_ports: Arc<Vec<u16>>,
) -> Result<()> {
    let mut peek = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.peek(&mut peek))
        .await
        .map_err(|_| anyhow!("代理首字节超时"))??;
    if n == 0 {
        return Ok(());
    }
    if peek[0] == 0x05 {
        handle_socks5_client(
            stream,
            owner_matched,
            cfg,
            tls_acceptor,
            binding,
            stats,
            exclude_ports,
        )
        .await
    } else if peek[0] == b'C' {
        handle_http_connect_client(
            stream,
            owner_matched,
            cfg,
            tls_acceptor,
            binding,
            stats,
            exclude_ports,
        )
        .await
    } else {
        bail!("不支持的本机代理协议首字节 0x{:02x}", peek[0])
    }
}

fn is_chatgpt_host(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    lower == "chatgpt.com" || lower.ends_with(".chatgpt.com")
}

async fn handle_socks5_client(
    mut stream: TcpStream,
    owner_matched: bool,
    cfg: Arc<BridgeProxyConfig>,
    tls_acceptor: TlsAcceptor,
    binding: Arc<Binding>,
    stats: Arc<BridgeStats>,
    exclude_ports: Arc<Vec<u16>>,
) -> Result<()> {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).await?;
    if hdr[0] != 0x05 {
        bail!("非 SOCKS5 请求");
    }
    let mut methods = vec![0u8; hdr[1] as usize];
    stream.read_exact(&mut methods).await?;
    stream.write_all(&[0x05, 0x00]).await?;

    let mut req = [0u8; 4];
    stream.read_exact(&mut req).await?;
    if req[0] != 0x05 || req[1] != 0x01 {
        let _ = stream
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        bail!("仅支持 SOCKS5 CONNECT");
    }
    let target_host = match req[3] {
        0x01 => {
            let mut v4 = [0u8; 4];
            stream.read_exact(&mut v4).await?;
            Ipv4Addr::from(v4).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            let mut domain = vec![0u8; len[0] as usize];
            stream.read_exact(&mut domain).await?;
            String::from_utf8_lossy(&domain).into_owned()
        }
        0x04 => {
            let mut v6 = [0u8; 16];
            stream.read_exact(&mut v6).await?;
            Ipv6Addr::from(v6).to_string()
        }
        _ => {
            let _ = stream
                .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            bail!("不支持的 SOCKS5 地址类型");
        }
    };
    let mut port_buf = [0u8; 2];
    stream.read_exact(&mut port_buf).await?;
    let target_port = u16::from_be_bytes(port_buf);

    let intercept = owner_matched && is_chatgpt_host(&target_host) && target_port == 443;
    if intercept {
        stats.intercepted_connections.fetch_add(1, Ordering::Relaxed);
        stream
            .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
            .await?;
        serve_tls_skydive_connection(stream, tls_acceptor, binding, cfg, stats, exclude_ports).await
    } else {
        stats.passthrough_connections.fetch_add(1, Ordering::Relaxed);
        match connect_passthrough_target(&target_host, target_port, &cfg, &exclude_ports).await {
            Ok(mut upstream) => {
                stream
                    .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                    .await?;
                let _ = copy_bidirectional(&mut stream, &mut upstream).await;
                Ok(())
            }
            Err(err) => {
                let _ = stream
                    .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await;
                Err(err)
            }
        }
    }
}

async fn handle_http_connect_client(
    mut stream: TcpStream,
    owner_matched: bool,
    cfg: Arc<BridgeProxyConfig>,
    tls_acceptor: TlsAcceptor,
    binding: Arc<Binding>,
    stats: Arc<BridgeStats>,
    exclude_ports: Arc<Vec<u16>>,
) -> Result<()> {
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while buf.len() < 8192 {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Ok(());
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let header_text = std::str::from_utf8(&buf).map_err(|_| anyhow!("CONNECT 头非 UTF-8"))?;
    let first_line = header_text.lines().next().unwrap_or_default();
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let authority = parts.next().unwrap_or_default();
    if method != "CONNECT" {
        let _ = stream
            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        bail!("非 CONNECT 方法");
    }
    let (target_host, target_port) = parse_connect_authority(authority)?;
    let intercept = owner_matched && is_chatgpt_host(&target_host) && target_port == 443;
    if intercept {
        stats.intercepted_connections.fetch_add(1, Ordering::Relaxed);
        stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        serve_tls_skydive_connection(stream, tls_acceptor, binding, cfg, stats, exclude_ports).await
    } else {
        stats.passthrough_connections.fetch_add(1, Ordering::Relaxed);
        match connect_passthrough_target(&target_host, target_port, &cfg, &exclude_ports).await {
            Ok(mut upstream) => {
                stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await?;
                let _ = copy_bidirectional(&mut stream, &mut upstream).await;
                Ok(())
            }
            Err(err) => {
                let _ = stream
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                Err(err)
            }
        }
    }
}

fn parse_connect_authority(authority: &str) -> Result<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, port_part) = rest
            .split_once("]:")
            .ok_or_else(|| anyhow!("无效 IPv6 CONNECT 目标"))?;
        return Ok((host.to_string(), port_part.parse()?));
    }
    let (host, port_part) = authority
        .rsplit_once(':')
        .ok_or_else(|| anyhow!("无效 CONNECT 目标"))?;
    Ok((host.to_string(), port_part.parse()?))
}

async fn connect_passthrough_target(
    host: &str,
    port: u16,
    cfg: &BridgeProxyConfig,
    exclude_ports: &[u16],
) -> Result<TcpStream> {
    if let Some(override_addr) = cfg.passthrough_upstream_override
        && (host.eq_ignore_ascii_case(&cfg.passthrough_upstream_host) || is_chatgpt_host(host))
    {
        let s = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(override_addr))
            .await
            .map_err(|_| anyhow!("连接测试透传目标超时"))??;
        let _ = s.set_nodelay(true);
        return Ok(s);
    }
    dns::connect_upstream_bypassing_hosts(host, port, &cfg.dns_servers, exclude_ports).await
}

async fn splice_raw_tcp_upstream(
    mut client: TcpStream,
    host: &str,
    port: u16,
    cfg: &BridgeProxyConfig,
    exclude_ports: &[u16],
) -> Result<()> {
    let mut upstream = connect_passthrough_target(host, port, cfg, exclude_ports).await?;
    let _ = copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

/// 终结目标 `Skydive.app` 的 TLS 连接，并在同一连接上循环处理 HTTP/1.1 请求。
async fn serve_tls_skydive_connection<S>(
    stream: S,
    tls_acceptor: TlsAcceptor,
    binding: Arc<Binding>,
    cfg: Arc<BridgeProxyConfig>,
    stats: Arc<BridgeStats>,
    exclude_ports: Arc<Vec<u16>>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut tls = tls_acceptor.accept(stream).await?;
    let mut buffer = Vec::with_capacity(8192);
    loop {
        let Some(req) = read_http_request(&mut tls, &mut buffer).await? else {
            return Ok(());
        };
        let client_wants_close = req
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("connection") && v.to_ascii_lowercase().contains("close"));
        let (status, content_type, body) =
            dispatch_skydive_http(&req, &binding, &cfg, &stats, &exclude_ports).await;
        let reason = http::StatusCode::from_u16(status)
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or("OK");
        let conn = if client_wants_close { "close" } else { "keep-alive" };
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
            body.len()
        );
        tls.write_all(head.as_bytes()).await?;
        if req.method != "HEAD" {
            tls.write_all(&body).await?;
        }
        tls.flush().await?;
        if client_wants_close {
            let _ = tls.shutdown().await;
            return Ok(());
        }
    }
}

struct HttpRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn read_http_request<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    buf: &mut Vec<u8>,
) -> Result<Option<HttpRequest>> {
    let header_end = loop {
        if let Some(pos) = find_subsequence(buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            bail!("HTTP 请求头超出上限");
        }
        let mut chunk = [0u8; 4096];
        let n = match tokio::time::timeout(Duration::from_secs(60), stream.read(&mut chunk)).await {
            Ok(Ok(n)) => n,
            Ok(Err(_)) | Err(_) => return Ok(None),
        };
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head_bytes = buf.drain(..header_end + 4).collect::<Vec<u8>>();
    let head_text = std::str::from_utf8(&head_bytes[..header_end])
        .map_err(|_| anyhow!("HTTP 请求头非 UTF-8"))?;
    let mut lines = head_text.split("\r\n");
    let req_line = lines.next().ok_or_else(|| anyhow!("缺少 HTTP 请求行"))?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next().ok_or_else(|| anyhow!("缺少方法"))?.to_string();
    let target = parts.next().ok_or_else(|| anyhow!("缺少路径"))?.to_string();

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut expect_continue = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().ok();
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            } else if key.eq_ignore_ascii_case("expect")
                && val.eq_ignore_ascii_case("100-continue")
            {
                expect_continue = true;
            }
            headers.push((key, val));
        }
    }

    if expect_continue {
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
        stream.flush().await?;
    }

    let body = if chunked {
        read_chunked_body(stream, buf).await?
    } else if let Some(len) = content_length {
        if len > MAX_HTTP_BODY_BYTES {
            bail!("HTTP 请求体超过上限");
        }
        while buf.len() < len {
            let mut chunk = [0u8; 8192];
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                bail!("HTTP 请求体提前结束");
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        buf.drain(..len).collect()
    } else {
        Vec::new()
    };

    Ok(Some(HttpRequest {
        method,
        target,
        headers,
        body,
    }))
}

async fn read_chunked_body<S: AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut Vec<u8>,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let crlf = loop {
            if let Some(pos) = find_subsequence(buf, b"\r\n") {
                break pos;
            }
            let mut tmp = [0u8; 4096];
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                bail!("chunked 长度行提前结束");
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let size_line = buf.drain(..crlf + 2).collect::<Vec<u8>>();
        let size_str = std::str::from_utf8(&size_line[..crlf])
            .map_err(|_| anyhow!("chunked 长度非 UTF-8"))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16).map_err(|_| anyhow!("无效 chunked 长度"))?;
        if size == 0 {
            // 消耗结尾 CRLF（或可选 trailer）。
            loop {
                if buf.starts_with(b"\r\n") {
                    buf.drain(..2);
                    return Ok(out);
                }
                if let Some(pos) = find_subsequence(buf, b"\r\n\r\n") {
                    buf.drain(..pos + 4);
                    return Ok(out);
                }
                let mut tmp = [0u8; 1024];
                let n = stream.read(&mut tmp).await?;
                if n == 0 {
                    return Ok(out);
                }
                buf.extend_from_slice(&tmp[..n]);
            }
        }
        if out.len() + size > MAX_HTTP_BODY_BYTES {
            bail!("chunked 请求体超过上限");
        }
        while buf.len() < size + 2 {
            let mut tmp = [0u8; 8192];
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                bail!("chunked 数据提前结束");
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        out.extend_from_slice(&buf[..size]);
        buf.drain(..size + 2);
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn dispatch_skydive_http(
    req: &HttpRequest,
    binding: &Arc<Binding>,
    cfg: &BridgeProxyConfig,
    stats: &BridgeStats,
    exclude_ports: &[u16],
) -> (u16, String, Vec<u8>) {
    let path_only = req.target.split('?').next().unwrap_or(&req.target);

    // 1. 连通性预检
    if path_only == "/robots.txt" && matches!(req.method.as_str(), "GET" | "HEAD") {
        return (200, "text/plain".to_string(), Vec::new());
    }

    // 2. 遥测本地吸收（避免把中转会话数据报回 OpenAI）
    if path_only == "/ces/v1/rgstr" && req.method == "POST" {
        return (200, "application/json".to_string(), b"{}".to_vec());
    }

    // 3. WebRTC 核心信令：改道至用户选定的 Codex++ 中转供应商！
    //    绝不把官方 Skydive.app 发来的 ChatGPT OAuth Authorization/Cookie 传给中转。
    if matches!(path_only, "/realtime/sd" | "/v1/connect") && req.method == "POST" {
        match binding.client_exchange(&req.body).await {
            Ok(answer) => {
                stats.answered_offers.fetch_add(1, Ordering::Relaxed);
                *stats.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                let body = serde_json::to_vec(&answer).unwrap_or_else(|_| b"{}".to_vec());
                return (201, "application/json".to_string(), body);
            }
            Err(Error(code, err_code)) => {
                stats.failed_offers.fetch_add(1, Ordering::Relaxed);
                *stats.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err_code);
                let body = serde_json::to_vec(&json!({"error": {"code": err_code}}))
                    .unwrap_or_else(|_| b"{}".to_vec());
                return (code, "application/json".to_string(), body);
            }
        }
    }

    // 4. 其余所有 chatgpt.com 路径（含登录态、/backend-api/wham/usage、/backend-api/tbo/primary 等）：
    //    透明转发给真实的 chatgpt.com，保留官方账号鉴权，绝不伪造权限或额度。
    forward_to_real_chatgpt(req, cfg, exclude_ports).await
}

async fn forward_to_real_chatgpt(
    req: &HttpRequest,
    cfg: &BridgeProxyConfig,
    exclude_ports: &[u16],
) -> (u16, String, Vec<u8>) {
    let Ok(method) = reqwest::Method::from_bytes(req.method.as_bytes()) else {
        return (
            405,
            "application/json".to_string(),
            br#"{"error":{"code":"invalid_method"}}"#.to_vec(),
        );
    };

    let (client, target_url) = if let Some(origin) = cfg.fallback_http_origin_override.as_deref() {
        let Ok(client) = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
        else {
            return (
                500,
                "application/json".to_string(),
                br#"{"error":{"code":"bridge_client_error"}}"#.to_vec(),
            );
        };
        (client, format!("{}{}", origin.trim_end_matches('/'), req.target))
    } else if let Some(proxy_url) = dns::external_proxy_url(exclude_ports) {
        let Ok(proxy) = reqwest::Proxy::all(&proxy_url) else {
            return (
                502,
                "application/json".to_string(),
                br#"{"error":{"code":"upstream_proxy_invalid"}}"#.to_vec(),
            );
        };
        let Ok(client) = reqwest::Client::builder()
            .proxy(proxy)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
        else {
            return (
                500,
                "application/json".to_string(),
                br#"{"error":{"code":"bridge_client_error"}}"#.to_vec(),
            );
        };
        (client, format!("https://chatgpt.com{}", req.target))
    } else {
        let Ok(ip) = dns::resolve_ipv4_bypassing_hosts("chatgpt.com", &cfg.dns_servers).await else {
            return (
                502,
                "application/json".to_string(),
                br#"{"error":{"code":"upstream_dns_failed"}}"#.to_vec(),
            );
        };
        let Ok(client) = reqwest::Client::builder()
            .resolve("chatgpt.com", SocketAddr::new(IpAddr::V4(ip), 443))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
        else {
            return (
                500,
                "application/json".to_string(),
                br#"{"error":{"code":"bridge_client_error"}}"#.to_vec(),
            );
        };
        (client, format!("https://chatgpt.com{}", req.target))
    };

    let mut builder = client.request(method, &target_url);
    for (k, v) in &req.headers {
        if matches!(
            k.to_ascii_lowercase().as_str(),
            "authorization"
                | "content-type"
                | "accept"
                | "user-agent"
                | "cookie"
                | "chatgpt-account-id"
                | "oai-device-id"
                | "oai-language"
                | "oai-client-version"
        ) {
            builder = builder.header(k.as_str(), v.as_str());
        }
    }
    if !req.body.is_empty() {
        builder = builder.body(req.body.clone());
    }

    match builder.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let content_type = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/json")
                .to_string();
            let bytes = resp.bytes().await.unwrap_or_default().to_vec();
            (status, content_type, bytes)
        }
        Err(_) => (
            502,
            "application/json".to_string(),
            br#"{"error":{"code":"upstream_forward_failed"}}"#.to_vec(),
        ),
    }
}
