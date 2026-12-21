//! 官方 Skydive.app 按进程分流桥接代理（Split-TLS + 本机 SOCKS5 / HTTP CONNECT）。
//!
//! - **Split-TLS（配合透明路由）**：使用 macOS `libproc`（验证 `SOCKINFO_TCP` + 回环地址族与回环 IP，
//!   在 `spawn_blocking` 中执行不阻塞 accept 循环）识别连接发起进程，并对 `"Skydive"` 校验 OpenAI 官方签名；
//!   所有非目标进程（Chrome / Safari / ChatGPT.app / Codex 等）直接 L4 原始 TCP 透传，完全不解密 TLS；
//! - **本机代理端口（SOCKS5 / HTTP `CONNECT`）**：专供 Clash / Surge / Proxifier 等代理工具对 `Skydive`
//!   进程分流，仅对精确域名 `chatgpt.com:443` 终结 TLS，自动放行 `ab.chatgpt.com` 等其余域名；
//! - **信令改道与透明回退**：
//!   - `POST /realtime/sd` / `POST /v1/connect` 交由 `Binding::bridge_exchange`（独立统计，不与外部客户端混计），
//!     写回 201 失败时立即释放 RawRoute 租约，错误响应对齐官方 `ErrorResponse` 格式；
//!   - `GET/HEAD /robots.txt` 与 `POST /ces/v1/rgstr` 本地快速应答；
//!   - 其余所有 `chatgpt.com` 路径基于 hop-by-hop 黑名单完整透传请求头与响应头（保留 `Set-Cookie`、
//!     `Location`、`Content-Encoding`、`X-OpenAI-Product-Sku` 等），读取失败返回 502，绝不伪造权限或额度。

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

use super::{Binding, Error, dns, official};

pub const DEFAULT_SPLIT_PORT: u16 = 8443;
pub const DEFAULT_PROXY_PORT: u16 = 18443;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 10 * 1024 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 4096;
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(30);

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
    use std::net::SocketAddr;
    use std::path::Path;
    use std::sync::Mutex;

    const PROC_ALL_PIDS: u32 = 1;
    const PROC_PIDLISTFDS: i32 = 1;
    const PROX_FDTYPE_SOCKET: u32 = 2;
    const PROC_PIDFDSOCKETINFO: i32 = 3;
    const PROC_PIDPATHINFO_MAXSIZE: u32 = 4096;

    // 经本机 macOS SDK `<sys/proc_info.h>` (arm64 / x86_64) 实测核验的字节偏移。
    const SOCKET_FDINFO_SIZE: usize = 792;
    const OFFSET_SOI_PROTOCOL: usize = 180;
    const OFFSET_SOI_KIND: usize = 256;
    const OFFSET_INSI_FPORT: usize = 264;
    const OFFSET_INSI_LPORT: usize = 268;
    const OFFSET_INSI_VFLAG: usize = 288;
    const OFFSET_INSI_FADDR_V6: usize = 296;
    const OFFSET_INSI_FADDR_V4: usize = 308;
    const OFFSET_INSI_LADDR_V6: usize = 312;
    const OFFSET_INSI_LADDR_V4: usize = 324;
    const IPPROTO_TCP: i32 = 6;
    const SOCKINFO_TCP: i32 = 2;
    const INI_IPV4: u8 = 1;
    const INI_IPV6: u8 = 2;
    const V4_LOOPBACK: [u8; 4] = [127, 0, 0, 1];
    const V6_LOOPBACK: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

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

    fn list_process_fds(pid: i32) -> Vec<ProcFdInfo> {
        let needed = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if needed <= 0 {
            return Vec::new();
        }
        let item_size = std::mem::size_of::<ProcFdInfo>();
        let cap = ((needed as usize) / item_size).saturating_add(64).min(65_536);
        let mut fds = vec![ProcFdInfo::default(); cap];
        let bytes = unsafe {
            proc_pidinfo(
                pid,
                PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast::<c_void>(),
                (fds.len() * item_size) as i32,
            )
        };
        if bytes <= 0 {
            return Vec::new();
        }
        let count = ((bytes as usize) / item_size).min(fds.len());
        fds.truncate(count);
        fds
    }

    fn pid_owns_loopback_tcp_client(
        pid: i32,
        peer_addr: SocketAddr,
        listener_port: u16,
    ) -> bool {
        if pid <= 0 {
            return false;
        }
        let client_port = peer_addr.port();
        let expect_v6 = peer_addr.is_ipv6();
        let fds = list_process_fds(pid);
        let mut sfi = [0u8; SOCKET_FDINFO_SIZE];

        for entry in &fds {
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
            if (r as usize) < OFFSET_INSI_LADDR_V4 + 4 {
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
            // 严格要求 SOCKINFO_TCP 且 IPPROTO_TCP，避免对非 TCP socket 读取脏偏移。
            if soi_kind != SOCKINFO_TCP || soi_proto != IPPROTO_TCP {
                continue;
            }
            let vflag = sfi[OFFSET_INSI_VFLAG];
            let addr_ok = if expect_v6 {
                (vflag & INI_IPV6) != 0
                    && sfi[OFFSET_INSI_LADDR_V6..OFFSET_INSI_LADDR_V6 + 16] == V6_LOOPBACK
                    && sfi[OFFSET_INSI_FADDR_V6..OFFSET_INSI_FADDR_V6 + 16] == V6_LOOPBACK
            } else {
                (vflag & INI_IPV4) != 0
                    && sfi[OFFSET_INSI_LADDR_V4..OFFSET_INSI_LADDR_V4 + 4] == V4_LOOPBACK
                    && sfi[OFFSET_INSI_FADDR_V4..OFFSET_INSI_FADDR_V4 + 4] == V4_LOOPBACK
            };
            if !addr_ok {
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

    pub fn lookup_local_tcp_owner(
        peer_addr: SocketAddr,
        listener_port: u16,
    ) -> Option<ProcessIdentity> {
        let self_pid = std::process::id();
        if pid_owns_loopback_tcp_client(self_pid as i32, peer_addr, listener_port) {
            return Some(pid_identity(self_pid));
        }
        if let Some(cached) = *RECENT_MATCH_PID.lock().unwrap_or_else(|e| e.into_inner())
            && cached != self_pid
            && pid_owns_loopback_tcp_client(cached as i32, peer_addr, listener_port)
        {
            return Some(pid_identity(cached));
        }
        let needed = unsafe { proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
        if needed <= 0 {
            return None;
        }
        let cap = ((needed as usize) / std::mem::size_of::<i32>())
            .saturating_add(128)
            .min(32_768);
        let mut pids = vec![0i32; cap];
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
            if pid_owns_loopback_tcp_client(pid, peer_addr, listener_port) {
                let upid = pid as u32;
                *RECENT_MATCH_PID.lock().unwrap_or_else(|e| e.into_inner()) = Some(upid);
                return Some(pid_identity(upid));
            }
        }
        None
    }
}

pub fn lookup_local_tcp_owner(
    peer_addr: SocketAddr,
    listener_port: u16,
) -> Option<ProcessIdentity> {
    #[cfg(target_os = "macos")]
    {
        darwin_libproc::lookup_local_tcp_owner(peer_addr, listener_port)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (peer_addr, listener_port);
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
    /// 生产环境为 `true`：命中 `"Skydive"` 时额外校验 OpenAI 官方代码签名，防本机改名绕过鉴权。
    pub require_official_signature: bool,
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
            require_official_signature: true,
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
        let name_matched = self.intercept_processes.iter().any(|pat| {
            let pat = pat.trim();
            if pat.is_empty() {
                return false;
            }
            if pat.contains('/') {
                proc_id
                    .exe_path
                    .to_ascii_lowercase()
                    .contains(&pat.to_ascii_lowercase())
            } else {
                proc_id.process_name.eq_ignore_ascii_case(pat)
            }
        });
        if !name_matched {
            return false;
        }
        if self.require_official_signature {
            return official::verify_executable(&proc_id.exe_path);
        }
        true
    }
}

/// 识别常见本机代理软件进程：当它们受 `/etc/hosts` 影响连回 `127.0.0.1:443` 时，
/// 透传必须跳过外部系统代理、直接走绕过 `/etc/hosts` 的 UDP DNS，避免无限自环！
fn is_local_proxy_daemon(owner: Option<&ProcessIdentity>) -> bool {
    let Some(proc_id) = owner else {
        return false;
    };
    let lower = proc_id.process_name.to_ascii_lowercase();
    [
        "clash",
        "mihomo",
        "surge",
        "sing-box",
        "shadowrocket",
        "stash",
        "loon",
        "v2ray",
        "xray",
        "privoxy",
        "tinyproxy",
        "proxifier",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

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

/// 尽量确保 IPv4 `127.0.0.1:P` 与 IPv6 `[::1]:P` 绑定在同一端口，杜绝 macOS IPv6 优先时的端口黑洞。
async fn bind_dual_stack_split(
    requested: SocketAddr,
    want_ipv6: bool,
) -> Result<(TcpListener, Option<TcpListener>)> {
    if !want_ipv6 || requested.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
        let v4 = TcpListener::bind(requested)
            .await
            .context("绑定 Split-TLS 回环端口失败")?;
        return Ok((v4, None));
    }

    let candidates: Vec<u16> = if requested.port() != 0 {
        vec![requested.port(), 0, 0, 0]
    } else {
        vec![0, 0, 0]
    };

    for port in candidates {
        let Ok(v4) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await else {
            continue;
        };
        let actual_port = v4.local_addr()?.port();
        if let Ok(v6) = TcpListener::bind((Ipv6Addr::LOCALHOST, actual_port)).await {
            return Ok((v4, Some(v6)));
        }
        // 若系统本身禁用 IPv6 回环（无法绑定 [::1]:0），退回纯 IPv4。
        if TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await.is_err() {
            return Ok((v4, None));
        }
    }

    let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .context("绑定 Split-TLS 回环端口失败")?;
    let port = v4.local_addr()?.port();
    let v6 = TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await.ok();
    Ok((v4, v6))
}

/// 启动内置按进程分流 Split-TLS 代理及（可选）本机 SOCKS5 / HTTP CONNECT 双协议代理。
pub async fn spawn_bridge_proxy(
    config: BridgeProxyConfig,
    tls_acceptor: TlsAcceptor,
    binding: Arc<Binding>,
) -> Result<RunningBridgeProxy> {
    let (split_listener, split_v6_listener) =
        bind_dual_stack_split(config.split_bind_addr, config.bind_ipv6_loopback).await?;
    let split_addr = split_listener.local_addr()?;
    let split_ipv6_addr = split_v6_listener
        .as_ref()
        .and_then(|l| l.local_addr().ok());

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

    if let Some(v6_listener) = split_v6_listener {
        handles.push(spawn_split_loop(
            v6_listener,
            Arc::clone(&shared_cfg),
            tls_acceptor.clone(),
            Arc::clone(&binding),
            Arc::clone(&stats),
            Arc::clone(&intercept_enabled),
            Arc::clone(&exclude_ports),
        ));
    }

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
        let listener_port = listener
            .local_addr()
            .map(|a| a.port())
            .unwrap_or(DEFAULT_SPLIT_PORT);
        loop {
            let Ok((stream, peer_addr)) = listener.accept().await else {
                break;
            };
            let _ = stream.set_nodelay(true);

            let cfg_c = Arc::clone(&cfg);
            let tls_c = tls_acceptor.clone();
            let binding_c = Arc::clone(&binding);
            let stats_c = Arc::clone(&stats);
            let intercept_c = Arc::clone(&intercept_enabled);
            let exclude_c = Arc::clone(&exclude_ports);

            // 将 libproc 全进程枚举与代码签名校验放入 spawn_blocking，不阻塞 accept 循环。
            tokio::spawn(async move {
                let enabled = intercept_c.load(Ordering::Acquire);
                let owner = tokio::task::spawn_blocking(move || {
                    lookup_local_tcp_owner(peer_addr, listener_port)
                })
                .await
                .ok()
                .flatten();
                let should_intercept = if enabled {
                    let cfg_check = Arc::clone(&cfg_c);
                    let owner_check = owner.clone();
                    tokio::task::spawn_blocking(move || {
                        cfg_check.should_intercept(owner_check.as_ref())
                    })
                    .await
                    .unwrap_or(false)
                } else {
                    false
                };

                if should_intercept {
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
                    // 若连接来自外部代理进程（如 Clash/Surge 受 /etc/hosts 影响打回 127.0.0.1:443），
                    // 跳过外部代理防自环递归。
                    let skip_ext_proxy = is_local_proxy_daemon(owner.as_ref());
                    let _ = splice_raw_tcp_upstream(
                        stream,
                        &cfg_c.passthrough_upstream_host,
                        cfg_c.passthrough_upstream_port,
                        &cfg_c,
                        &exclude_c,
                        skip_ext_proxy,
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
        loop {
            let Ok((stream, _peer_addr)) = listener.accept().await else {
                break;
            };
            let _ = stream.set_nodelay(true);
            let cfg_c = Arc::clone(&cfg);
            let tls_c = tls_acceptor.clone();
            let binding_c = Arc::clone(&binding);
            let stats_c = Arc::clone(&stats);
            let intercept_c = Arc::clone(&intercept_enabled);
            let exclude_c = Arc::clone(&exclude_ports);

            tokio::spawn(async move {
                let enabled = intercept_c.load(Ordering::Acquire);
                let _ = handle_unified_proxy_client(
                    stream,
                    enabled,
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
/// 该端口专供用户在 Clash / Surge / Proxifier 等代理工具中按 `PROCESS-NAME,Skydive` 规则分流，
/// 因此仅在 `enabled` 为真且目标精确匹配 `chatgpt.com:443` 时进入本地 TLS 桥接，
/// 其余一切域名（包括 `ab.chatgpt.com`）均 L4 透明透传。
async fn handle_unified_proxy_client(
    stream: TcpStream,
    intercept_enabled: bool,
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
            intercept_enabled,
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
            intercept_enabled,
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

/// 严格仅匹配 `chatgpt.com`！绝不拦截 `ab.chatgpt.com`（Statsig 准入校验）或其他子域。
pub(crate) fn is_chatgpt_host(host: &str) -> bool {
    host.trim_end_matches('.').eq_ignore_ascii_case("chatgpt.com")
}

async fn handle_socks5_client(
    mut stream: TcpStream,
    intercept_enabled: bool,
    cfg: Arc<BridgeProxyConfig>,
    tls_acceptor: TlsAcceptor,
    binding: Arc<Binding>,
    stats: Arc<BridgeStats>,
    exclude_ports: Arc<Vec<u16>>,
) -> Result<()> {
    let (target_host, target_port) = tokio::time::timeout(Duration::from_secs(10), async {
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
        let host = match req[3] {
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
        Ok::<_, anyhow::Error>((host, u16::from_be_bytes(port_buf)))
    })
    .await
    .map_err(|_| anyhow!("SOCKS5 握手超时"))??;

    let intercept = intercept_enabled && is_chatgpt_host(&target_host) && target_port == 443;
    if intercept {
        stats.intercepted_connections.fetch_add(1, Ordering::Relaxed);
        stream
            .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
            .await?;
        serve_tls_skydive_connection(stream, tls_acceptor, binding, cfg, stats, exclude_ports).await
    } else {
        stats.passthrough_connections.fetch_add(1, Ordering::Relaxed);
        // 经本机代理入口透传时跳过外部系统代理（防止上游代理工具再次打回本端口形成环路）。
        match connect_passthrough_target(&target_host, target_port, &cfg, &exclude_ports, true).await
        {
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
    intercept_enabled: bool,
    cfg: Arc<BridgeProxyConfig>,
    tls_acceptor: TlsAcceptor,
    binding: Arc<Binding>,
    stats: Arc<BridgeStats>,
    exclude_ports: Arc<Vec<u16>>,
) -> Result<()> {
    let header_bytes = tokio::time::timeout(Duration::from_secs(10), async {
        let mut buf = Vec::with_capacity(512);
        let mut byte = [0u8; 1];
        while buf.len() < 8192 {
            let n = stream.read(&mut byte).await?;
            if n == 0 {
                bail!("CONNECT 头提前结束");
            }
            buf.push(byte[0]);
            if buf.ends_with(b"\r\n\r\n") {
                return Ok(buf);
            }
        }
        let _ = stream
            .write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        bail!("CONNECT 头超过 8192 字节")
    })
    .await
    .map_err(|_| anyhow!("HTTP CONNECT 握手超时"))??;

    let header_text = std::str::from_utf8(&header_bytes).map_err(|_| anyhow!("CONNECT 头非 UTF-8"))?;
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
    let intercept = intercept_enabled && is_chatgpt_host(&target_host) && target_port == 443;
    if intercept {
        stats.intercepted_connections.fetch_add(1, Ordering::Relaxed);
        stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        serve_tls_skydive_connection(stream, tls_acceptor, binding, cfg, stats, exclude_ports).await
    } else {
        stats.passthrough_connections.fetch_add(1, Ordering::Relaxed);
        match connect_passthrough_target(&target_host, target_port, &cfg, &exclude_ports, true).await
        {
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
    skip_external_proxy: bool,
) -> Result<TcpStream> {
    if let Some(override_addr) = cfg.passthrough_upstream_override {
        let s = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(override_addr))
            .await
            .map_err(|_| anyhow!("连接测试透传目标超时"))??;
        let _ = s.set_nodelay(true);
        return Ok(s);
    }
    dns::connect_upstream_bypassing_hosts(
        host,
        port,
        &cfg.dns_servers,
        exclude_ports,
        skip_external_proxy,
    )
    .await
}

async fn splice_raw_tcp_upstream(
    mut client: TcpStream,
    host: &str,
    port: u16,
    cfg: &BridgeProxyConfig,
    exclude_ports: &[u16],
    skip_external_proxy: bool,
) -> Result<()> {
    let mut upstream =
        connect_passthrough_target(host, port, cfg, exclude_ports, skip_external_proxy).await?;
    let _ = copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

struct BridgeResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// 若本响应创建了 RawRoute 会话，记录 session id，写回失败时立即挂断释放租约。
    hangup_session_id: Option<String>,
}

impl BridgeResponse {
    fn json(status: u16, body: Vec<u8>, hangup_session_id: Option<String>) -> Self {
        Self {
            status,
            headers: vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Cache-Control".to_string(), "no-store".to_string()),
            ],
            body,
            hangup_session_id,
        }
    }

    fn error(status: u16, code: &'static str, message: &str) -> Self {
        let body = serde_json::to_vec(&json!({
            "error": {
                "code": code,
                "type": "relay_error",
                "message": message,
            }
        }))
        .unwrap_or_else(|_| b"{}".to_vec());
        Self::json(status, body, None)
    }
}

enum ReadRequestError {
    Closed,
    Status(u16, &'static str),
    Io(anyhow::Error),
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
        let req = match read_http_request(&mut tls, &mut buffer).await {
            Ok(req) => req,
            Err(ReadRequestError::Closed) => return Ok(()),
            Err(ReadRequestError::Status(code, err_code)) => {
                let resp = BridgeResponse::error(code, err_code, "Malformed or oversized HTTP request.");
                let _ = write_http_response(&mut tls, "GET", &resp, true).await;
                let _ = tls.shutdown().await;
                return Ok(());
            }
            Err(ReadRequestError::Io(err)) => return Err(err),
        };
        let client_wants_close = req.http_1_0
            || req.headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("connection") && v.to_ascii_lowercase().contains("close")
            });
        let resp = dispatch_skydive_http(&req, &binding, &cfg, &stats, &exclude_ports).await;
        let write_res = write_http_response(&mut tls, &req.method, &resp, client_wants_close).await;
        if write_res.is_err() {
            if let Some(id) = resp.hangup_session_id.as_deref() {
                binding.hangup(id);
            }
            return write_res;
        }
        if client_wants_close {
            let _ = tls.shutdown().await;
            return Ok(());
        }
    }
}

async fn write_http_response<S: AsyncWrite + Unpin>(
    stream: &mut S,
    method: &str,
    resp: &BridgeResponse,
    close: bool,
) -> Result<()> {
    let reason = http::StatusCode::from_u16(resp.status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("OK");
    let no_body_status = (100..200).contains(&resp.status) || matches!(resp.status, 204 | 304);
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason);
    let mut has_content_length = false;
    for (k, v) in &resp.headers {
        // 防响应头注入（过滤换行）并跳过 hop-by-hop 头。
        if k.contains('\r') || k.contains('\n') || v.contains('\r') || v.contains('\n') {
            continue;
        }
        if k.eq_ignore_ascii_case("content-length") {
            has_content_length = true;
        }
        if is_hop_by_hop_header(k) {
            continue;
        }
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    if !no_body_status && !has_content_length {
        head.push_str(&format!("Content-Length: {}\r\n", resp.body.len()));
    }
    head.push_str(if close {
        "Connection: close\r\n\r\n"
    } else {
        "Connection: keep-alive\r\n\r\n"
    });
    stream.write_all(head.as_bytes()).await?;
    if !no_body_status && method != "HEAD" && !resp.body.is_empty() {
        stream.write_all(&resp.body).await?;
    }
    stream.flush().await?;
    Ok(())
}

fn is_hop_by_hop_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

struct HttpRequest {
    method: String,
    target: String,
    http_1_0: bool,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// 将可能的 absolute-form URI（如 `https://chatgpt.com/realtime/sd?dcid=0`）归一化为 origin-form。
fn normalize_request_target(raw: &str) -> String {
    if raw.starts_with('/') {
        return raw.to_string();
    }
    if let Ok(url) = reqwest::Url::parse(raw) {
        let mut out = url.path().to_string();
        if let Some(q) = url.query() {
            out.push('?');
            out.push_str(q);
        }
        return out;
    }
    raw.to_string()
}

async fn read_http_request<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    buf: &mut Vec<u8>,
) -> std::result::Result<HttpRequest, ReadRequestError> {
    let header_end = loop {
        if let Some(pos) = find_subsequence(buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            return Err(ReadRequestError::Status(431, "headers_too_large"));
        }
        let mut chunk = [0u8; 4096];
        let n = match tokio::time::timeout(Duration::from_secs(60), stream.read(&mut chunk)).await {
            Ok(Ok(n)) => n,
            Ok(Err(_)) | Err(_) => return Err(ReadRequestError::Closed),
        };
        if n == 0 {
            return Err(ReadRequestError::Closed);
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head_bytes = buf.drain(..header_end + 4).collect::<Vec<u8>>();
    let head_text = std::str::from_utf8(&head_bytes[..header_end])
        .map_err(|_| ReadRequestError::Status(400, "invalid_request"))?;
    let mut lines = head_text.split("\r\n");
    let req_line = lines
        .next()
        .ok_or(ReadRequestError::Status(400, "invalid_request"))?;
    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or(ReadRequestError::Status(400, "invalid_request"))?
        .to_string();
    let raw_target = parts
        .next()
        .ok_or(ReadRequestError::Status(400, "invalid_request"))?;
    let version = parts.next().unwrap_or("HTTP/1.1");
    let http_1_0 = version.eq_ignore_ascii_case("HTTP/1.0");
    let target = normalize_request_target(raw_target);

    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut expect_continue = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                let parsed = val
                    .parse::<usize>()
                    .map_err(|_| ReadRequestError::Status(400, "invalid_content_length"))?;
                if content_length.is_some_and(|prev| prev != parsed) {
                    return Err(ReadRequestError::Status(400, "conflicting_content_length"));
                }
                content_length = Some(parsed);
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
        stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .map_err(|e| ReadRequestError::Io(e.into()))?;
        stream
            .flush()
            .await
            .map_err(|e| ReadRequestError::Io(e.into()))?;
    }

    let body = if chunked {
        read_chunked_body(stream, buf).await?
    } else if let Some(len) = content_length {
        if len > MAX_HTTP_BODY_BYTES {
            return Err(ReadRequestError::Status(413, "offer_too_large"));
        }
        while buf.len() < len {
            let mut chunk = [0u8; 8192];
            let n = tokio::time::timeout(HTTP_IO_TIMEOUT, stream.read(&mut chunk))
                .await
                .map_err(|_| ReadRequestError::Status(408, "request_timeout"))?
                .map_err(|e| ReadRequestError::Io(e.into()))?;
            if n == 0 {
                return Err(ReadRequestError::Closed);
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        buf.drain(..len).collect()
    } else {
        Vec::new()
    };

    Ok(HttpRequest {
        method,
        target,
        http_1_0,
        headers,
        body,
    })
}

async fn read_chunked_body<S: AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut Vec<u8>,
) -> std::result::Result<Vec<u8>, ReadRequestError> {
    let mut out = Vec::new();
    loop {
        let crlf = loop {
            if let Some(pos) = find_subsequence(buf, b"\r\n") {
                break pos;
            }
            if buf.len() > MAX_CHUNK_LINE_BYTES {
                return Err(ReadRequestError::Status(400, "invalid_chunked_encoding"));
            }
            let mut tmp = [0u8; 4096];
            let n = tokio::time::timeout(HTTP_IO_TIMEOUT, stream.read(&mut tmp))
                .await
                .map_err(|_| ReadRequestError::Status(408, "request_timeout"))?
                .map_err(|e| ReadRequestError::Io(e.into()))?;
            if n == 0 {
                return Err(ReadRequestError::Closed);
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let size_line = buf.drain(..crlf + 2).collect::<Vec<u8>>();
        let size_str = std::str::from_utf8(&size_line[..crlf])
            .map_err(|_| ReadRequestError::Status(400, "invalid_chunked_encoding"))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| ReadRequestError::Status(400, "invalid_chunked_encoding"))?;
        if size == 0 {
            let mut trailer_scanned = 0usize;
            loop {
                if buf.starts_with(b"\r\n") {
                    buf.drain(..2);
                    return Ok(out);
                }
                if let Some(pos) = find_subsequence(buf, b"\r\n\r\n") {
                    buf.drain(..pos + 4);
                    return Ok(out);
                }
                if trailer_scanned > MAX_HTTP_HEADER_BYTES {
                    return Err(ReadRequestError::Status(431, "headers_too_large"));
                }
                let mut tmp = [0u8; 1024];
                let n = tokio::time::timeout(HTTP_IO_TIMEOUT, stream.read(&mut tmp))
                    .await
                    .map_err(|_| ReadRequestError::Status(408, "request_timeout"))?
                    .map_err(|e| ReadRequestError::Io(e.into()))?;
                if n == 0 {
                    return Ok(out);
                }
                trailer_scanned += n;
                buf.extend_from_slice(&tmp[..n]);
            }
        }
        let next_len = out
            .len()
            .checked_add(size)
            .ok_or(ReadRequestError::Status(413, "offer_too_large"))?;
        if next_len > MAX_HTTP_BODY_BYTES {
            return Err(ReadRequestError::Status(413, "offer_too_large"));
        }
        let needed = size
            .checked_add(2)
            .ok_or(ReadRequestError::Status(413, "offer_too_large"))?;
        while buf.len() < needed {
            let mut tmp = [0u8; 8192];
            let n = tokio::time::timeout(HTTP_IO_TIMEOUT, stream.read(&mut tmp))
                .await
                .map_err(|_| ReadRequestError::Status(408, "request_timeout"))?
                .map_err(|e| ReadRequestError::Io(e.into()))?;
            if n == 0 {
                return Err(ReadRequestError::Closed);
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        if &buf[size..size + 2] != b"\r\n" {
            return Err(ReadRequestError::Status(400, "invalid_chunked_encoding"));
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
) -> BridgeResponse {
    let path_only = req.target.split('?').next().unwrap_or(&req.target);

    // 1. 连通性预检
    if path_only == "/robots.txt" && matches!(req.method.as_str(), "GET" | "HEAD") {
        return BridgeResponse {
            status: 200,
            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            body: Vec::new(),
            hangup_session_id: None,
        };
    }

    // 2. 遥测本地吸收（避免把中转会话遥测报回 OpenAI）
    if path_only == "/ces/v1/rgstr" && req.method == "POST" {
        return BridgeResponse::json(200, b"{}".to_vec(), None);
    }

    // 3. WebRTC 核心信令：经独立 bridge_exchange 改道至所选 Codex++ 中转（不混入外部客户端计数），
    //    绝不把官方 Skydive.app 发来的 ChatGPT OAuth 凭据传给第三方中转。
    if matches!(path_only, "/realtime/sd" | "/v1/connect") && req.method == "POST" {
        match binding.bridge_exchange(&req.body).await {
            Ok(answer) => {
                stats.answered_offers.fetch_add(1, Ordering::Relaxed);
                *stats.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                let session_id = answer["session"]["id"].as_str().map(str::to_string);
                let body = serde_json::to_vec(&answer).unwrap_or_else(|_| b"{}".to_vec());
                return BridgeResponse::json(201, body, session_id);
            }
            Err(Error(code, err_code)) => {
                stats.failed_offers.fetch_add(1, Ordering::Relaxed);
                *stats.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err_code);
                return BridgeResponse::error(
                    code,
                    err_code,
                    &format!("Codex++ Skydive relay error ({err_code})."),
                );
            }
        }
    }

    // 4. 其余所有 chatgpt.com 路径（含登录态、/backend-api/wham/usage、/backend-api/tbo/primary 等）：
    //    透明转发给真实的 chatgpt.com，保留官方账号鉴权与完整请求/响应头，绝不伪造权限或额度。
    forward_to_real_chatgpt(req, cfg, exclude_ports).await
}

async fn forward_to_real_chatgpt(
    req: &HttpRequest,
    cfg: &BridgeProxyConfig,
    exclude_ports: &[u16],
) -> BridgeResponse {
    let Ok(method) = reqwest::Method::from_bytes(req.method.as_bytes()) else {
        return BridgeResponse::error(405, "invalid_method", "Unsupported HTTP method.");
    };

    let mut used_direct_dns = false;
    let (client, target_url) = if let Some(origin) = cfg.fallback_http_origin_override.as_deref() {
        let Ok(client) = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
        else {
            return BridgeResponse::error(500, "bridge_client_error", "Internal bridge client error.");
        };
        (client, format!("{}{}", origin.trim_end_matches('/'), req.target))
    } else if let Some(proxy_url) = tokio::task::spawn_blocking({
        let ports = exclude_ports.to_vec();
        move || dns::external_http_proxy_url(&ports)
    })
    .await
    .ok()
    .flatten()
    {
        let Ok(proxy) = reqwest::Proxy::all(&proxy_url) else {
            return BridgeResponse::error(502, "upstream_proxy_invalid", "Invalid upstream proxy.");
        };
        let Ok(client) = reqwest::Client::builder()
            .proxy(proxy)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
        else {
            return BridgeResponse::error(500, "bridge_client_error", "Internal bridge client error.");
        };
        (client, format!("https://chatgpt.com{}", req.target))
    } else {
        used_direct_dns = true;
        let Ok(ip) = dns::resolve_ipv4_bypassing_hosts("chatgpt.com", &cfg.dns_servers).await
        else {
            return BridgeResponse::error(502, "upstream_dns_failed", "Failed to resolve chatgpt.com.");
        };
        let Ok(client) = reqwest::Client::builder()
            .resolve("chatgpt.com", SocketAddr::new(IpAddr::V4(ip), 443))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
        else {
            return BridgeResponse::error(500, "bridge_client_error", "Internal bridge client error.");
        };
        (client, format!("https://chatgpt.com{}", req.target))
    };

    // 基于 hop-by-hop 黑名单完整透传官方请求头（保留 X-OpenAI-Product-Sku、x-openai-codex-pricing-chooser、
    // originator、OAI-App-Brand、openai-sentinel-*、Authorization、Cookie 等，并支持多值头）。
    let mut header_map = reqwest::header::HeaderMap::new();
    for (k, v) in &req.headers {
        let lower = k.to_ascii_lowercase();
        if is_hop_by_hop_header(&lower)
            || matches!(lower.as_str(), "host" | "content-length" | "expect")
        {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            reqwest::header::HeaderName::from_bytes(k.as_bytes()),
            reqwest::header::HeaderValue::from_str(v),
        ) {
            header_map.append(name, val);
        }
    }

    let mut builder = client.request(method, &target_url).headers(header_map);
    if !req.body.is_empty() {
        builder = builder.body(req.body.clone());
    }

    match builder.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            // 逐条透传非 hop-by-hop 响应头（保留多值 Set-Cookie、Location、Content-Encoding、ETag、Retry-After 等）。
            let mut out_headers = Vec::new();
            for (name, val) in resp.headers() {
                let key = name.as_str();
                if is_hop_by_hop_header(key) || key.eq_ignore_ascii_case("content-length") {
                    continue;
                }
                if let Ok(text) = val.to_str() {
                    out_headers.push((key.to_string(), text.to_string()));
                }
            }
            match resp.bytes().await {
                Ok(bytes) => BridgeResponse {
                    status,
                    headers: out_headers,
                    body: bytes.to_vec(),
                    hangup_session_id: None,
                },
                Err(_) => {
                    if used_direct_dns {
                        dns::evict_cached_host("chatgpt.com", 443);
                    }
                    BridgeResponse::error(502, "upstream_body_failed", "Failed reading upstream response.")
                }
            }
        }
        Err(_) => {
            if used_direct_dns {
                dns::evict_cached_host("chatgpt.com", 443);
            }
            BridgeResponse::error(502, "upstream_forward_failed", "Failed forwarding to chatgpt.com.")
        }
    }
}
