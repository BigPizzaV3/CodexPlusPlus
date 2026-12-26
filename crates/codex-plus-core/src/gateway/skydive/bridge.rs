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

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use super::{Binding, Error, Protocol, dns, official, protocol};

pub const DEFAULT_SPLIT_PORT: u16 = 8443;
pub const DEFAULT_PROXY_PORT: u16 = 18443;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 10 * 1024 * 1024;
const MAX_FALLBACK_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 4096;
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(30);
const FALLBACK_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const FALLBACK_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const FALLBACK_CLIENT_CACHE_LIMIT: usize = 16;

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
    const PROC_PIDTBSDINFO: i32 = 3;
    const PROX_FDTYPE_SOCKET: u32 = 2;
    const PROC_PIDFDSOCKETINFO: i32 = 3;
    const PROC_PIDPATHINFO_MAXSIZE: u32 = 4096;
    const PROC_BSDINFO_BUFFER_SIZE: usize = 256;
    const OFFSET_PBI_UID: usize = 20;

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
        // SAFETY: Passing a null buffer with `buffersize = 0` queries the required byte length
        // for `PROC_PIDLISTFDS` without writing any memory.
        let needed = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if needed <= 0 {
            return Vec::new();
        }
        let item_size = std::mem::size_of::<ProcFdInfo>();
        let cap = ((needed as usize) / item_size).saturating_add(64).min(65_536);
        let mut fds = vec![ProcFdInfo::default(); cap];
        // SAFETY: `fds` is an initialized, properly aligned `#[repr(C)]` `proc_fdinfo` buffer of
        // `fds.len() * item_size` bytes (`<= 65_536 * 8`, fits in `i32`).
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
            // SAFETY: `sfi` is a writable stack buffer of `SOCKET_FDINFO_SIZE` bytes matching
            // `sizeof(struct socket_fdinfo)` on macOS.
            let r = unsafe {
                proc_pidfdinfo(
                    pid,
                    entry.proc_fd,
                    PROC_PIDFDSOCKETINFO,
                    sfi.as_mut_ptr().cast::<c_void>(),
                    SOCKET_FDINFO_SIZE as i32,
                )
            };
            if r <= 0 || (r as usize) < OFFSET_INSI_LADDR_V4 + 4 {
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
        // SAFETY: `path_buf` has `PROC_PIDPATHINFO_MAXSIZE` writable bytes matching `buffersize`.
        let len = match i32::try_from(pid) {
            Ok(pid_i32) => unsafe {
                proc_pidpath(
                    pid_i32,
                    path_buf.as_mut_ptr().cast::<c_void>(),
                    PROC_PIDPATHINFO_MAXSIZE,
                )
            },
            Err(_) => 0,
        };
        let exe_path = if len > 0 {
            let valid_len = (len as usize).min(path_buf.len());
            String::from_utf8_lossy(&path_buf[..valid_len]).into_owned()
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

    pub fn lookup_pid_uid(pid: u32) -> Option<u32> {
        let pid_i32 = i32::try_from(pid).ok().filter(|&p| p > 0)?;
        let mut buf = [0u8; PROC_BSDINFO_BUFFER_SIZE];
        // SAFETY: `buf` is a writable stack buffer of `PROC_BSDINFO_BUFFER_SIZE` bytes
        // (`>= sizeof(struct proc_bsdinfo)`) matching `buffersize`.
        let bytes = unsafe {
            proc_pidinfo(
                pid_i32,
                PROC_PIDTBSDINFO,
                0,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as i32,
            )
        };
        if bytes <= 0 || (bytes as usize) < OFFSET_PBI_UID + 4 {
            return None;
        }
        Some(u32::from_ne_bytes(
            buf[OFFSET_PBI_UID..OFFSET_PBI_UID + 4].try_into().unwrap(),
        ))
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
        // SAFETY: Passing a null buffer with `buffersize = 0` queries the required byte length
        // for `PROC_ALL_PIDS` without writing any memory.
        let needed = unsafe { proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
        if needed <= 0 {
            return None;
        }
        let cap = ((needed as usize) / std::mem::size_of::<i32>())
            .saturating_add(128)
            .min(32_768);
        let mut pids = vec![0i32; cap];
        // SAFETY: `pids` is a writable, properly aligned buffer of `pids.len() * 4` bytes
        // (`<= 32_768 * 4`, fits in `i32`).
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

#[cfg(unix)]
fn lookup_pid_uid(pid: u32) -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        darwin_libproc::lookup_pid_uid(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

#[derive(Debug, Default)]
pub struct BridgeStats {
    pub intercepted_connections: AtomicU64,
    pub passthrough_connections: AtomicU64,
    pub answered_offers: AtomicU64,
    pub failed_offers: AtomicU64,
    pub tls_handshake_failed: AtomicU64,
    pub fallback_requests: AtomicU64,
    pub fallback_failed: AtomicU64,
    pub instant_connect_offers: AtomicU64,
    pub last_error: Mutex<Option<&'static str>>,
    pub last_fallback_error: Mutex<Option<&'static str>>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeActivity {
    pub intercepted_connections: u64,
    pub passthrough_connections: u64,
    pub answered_offers: u64,
    pub failed_offers: u64,
    pub tls_handshake_failed: u64,
    pub fallback_requests: u64,
    pub fallback_failed: u64,
    pub instant_connect_offers: u64,
    pub last_error: Option<&'static str>,
    pub last_fallback_error: Option<&'static str>,
}

impl BridgeStats {
    pub fn snapshot(&self) -> BridgeActivity {
        BridgeActivity {
            intercepted_connections: self.intercepted_connections.load(Ordering::Relaxed),
            passthrough_connections: self.passthrough_connections.load(Ordering::Relaxed),
            answered_offers: self.answered_offers.load(Ordering::Relaxed),
            failed_offers: self.failed_offers.load(Ordering::Relaxed),
            tls_handshake_failed: self.tls_handshake_failed.load(Ordering::Relaxed),
            fallback_requests: self.fallback_requests.load(Ordering::Relaxed),
            fallback_failed: self.fallback_failed.load(Ordering::Relaxed),
            instant_connect_offers: self.instant_connect_offers.load(Ordering::Relaxed),
            last_error: *self.last_error.lock().unwrap_or_else(|e| e.into_inner()),
            last_fallback_error: *self
                .last_fallback_error
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterceptDecision {
    Intercept,
    UnknownOwner,
    OtherProcess,
    SignatureRejected,
}

impl BridgeProxyConfig {
    fn classify_intercept(&self, owner: Option<&ProcessIdentity>) -> InterceptDecision {
        let Some(proc_id) = owner else {
            return InterceptDecision::UnknownOwner;
        };
        if self.intercept_pids.contains(&proc_id.pid) {
            return InterceptDecision::Intercept;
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
            return InterceptDecision::OtherProcess;
        }
        if self.require_official_signature && !official::verify_executable(&proc_id.exe_path) {
            return InterceptDecision::SignatureRejected;
        }
        InterceptDecision::Intercept
    }

    pub fn should_intercept(&self, owner: Option<&ProcessIdentity>) -> bool {
        self.classify_intercept(owner) == InterceptDecision::Intercept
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
pub(super) async fn spawn_bridge_proxy(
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
                let decision = if enabled {
                    let cfg_check = Arc::clone(&cfg_c);
                    let owner_check = owner.clone();
                    tokio::task::spawn_blocking(move || {
                        cfg_check.classify_intercept(owner_check.as_ref())
                    })
                    .await
                    .unwrap_or(InterceptDecision::UnknownOwner)
                } else {
                    InterceptDecision::OtherProcess
                };

                if decision == InterceptDecision::Intercept {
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
                    if enabled
                        && matches!(
                            decision,
                            InterceptDecision::UnknownOwner | InterceptDecision::SignatureRejected
                        )
                    {
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "skydive.bridge.passthrough_decision",
                            json!({
                                "reason": match decision {
                                    InterceptDecision::UnknownOwner => "unknown_owner",
                                    InterceptDecision::SignatureRejected => "signature_rejected",
                                    _ => "other",
                                },
                                "process_name": owner.as_ref().map(|o| o.process_name.as_str()),
                                "signature_verified": decision != InterceptDecision::SignatureRejected,
                            }),
                        );
                    }
                    // 无法确认发起进程非代理守护进程（例如以 root 运行的 Clash Verge Service Mode
                    // 导致 libproc 查不到 FD 返回 None）或命中已知代理进程名时，一律跳过外部系统代理防自环递归！
                    let skip_ext_proxy = owner.is_none() || is_local_proxy_daemon(owner.as_ref());
                    if let Err(_) = splice_raw_tcp_upstream(
                        stream,
                        &cfg_c.passthrough_upstream_host,
                        cfg_c.passthrough_upstream_port,
                        &cfg_c,
                        &exclude_c,
                        skip_ext_proxy,
                    )
                    .await
                    {
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "skydive.bridge.passthrough_failed",
                            json!({
                                "host": cfg_c.passthrough_upstream_host,
                                "port": cfg_c.passthrough_upstream_port,
                                "skip_external_proxy": skip_ext_proxy,
                                "owner_known": owner.is_some(),
                            }),
                        );
                    }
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
        let listener_port = listener
            .local_addr()
            .map(|a| a.port())
            .unwrap_or(DEFAULT_PROXY_PORT);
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

            tokio::spawn(async move {
                let owner = tokio::task::spawn_blocking(move || {
                    lookup_local_tcp_owner(peer_addr, listener_port)
                })
                .await
                .ok()
                .flatten();
                #[cfg(unix)]
                if let Some(ref proc_id) = owner {
                    // SAFETY: POSIX `getuid(2)` takes no parameters, cannot fail, and has no
                    // memory-safety preconditions.
                    let current_uid = unsafe { libc::getuid() };
                    let peer_pid = proc_id.pid;
                    let peer_uid =
                        tokio::task::spawn_blocking(move || lookup_pid_uid(peer_pid))
                            .await
                            .ok()
                            .flatten();
                    if peer_uid.is_some_and(|uid| uid != current_uid) {
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "skydive.bridge.proxy_client_rejected",
                            json!({ "reason": "uid_mismatch" }),
                        );
                        return;
                    }
                }
                let enabled = intercept_c.load(Ordering::Acquire);
                if let Err(_) = handle_unified_proxy_client(
                    stream,
                    enabled,
                    owner,
                    cfg_c,
                    tls_c,
                    binding_c,
                    stats_c,
                    exclude_c,
                )
                .await
                {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "skydive.bridge.proxy_client_failed",
                        json!({ "intercept_enabled": enabled }),
                    );
                }
            });
        }
    })
}

/// 同一端口同时兼容 SOCKS5（首字节 `0x05`）与 HTTP `CONNECT`（首字节 `'C'`）。
/// 该端口专供用户在 Clash / Surge / Proxifier 等代理工具中按 `PROCESS-NAME,Skydive` 规则分流，
/// 因此仅在 `enabled` 为真且目标精确匹配 `chatgpt.com:443` 时进入本地 TLS 桥接，
/// 其余一切域名（包括 `ab.chatgpt.com`）均 L4 透明透传。
#[allow(clippy::too_many_arguments)]
async fn handle_unified_proxy_client(
    stream: TcpStream,
    intercept_enabled: bool,
    owner: Option<ProcessIdentity>,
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
            owner,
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
            owner,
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

async fn should_intercept_local_proxy(
    intercept_enabled: bool,
    target_host: &str,
    target_port: u16,
    cfg: &Arc<BridgeProxyConfig>,
    owner: Option<&ProcessIdentity>,
) -> bool {
    if !intercept_enabled || !is_chatgpt_host(target_host) || target_port != 443 {
        return false;
    }
    if !cfg.require_official_signature {
        return true;
    }
    let cfg_check = Arc::clone(cfg);
    let owner_check = owner.cloned();
    let decision = tokio::task::spawn_blocking(move || {
        cfg_check.classify_intercept(owner_check.as_ref())
    })
    .await
    .unwrap_or(InterceptDecision::UnknownOwner);
    if decision != InterceptDecision::Intercept {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "skydive.bridge.proxy_intercept_rejected",
            json!({
                "reason": match decision {
                    InterceptDecision::UnknownOwner => "unknown_owner",
                    InterceptDecision::SignatureRejected => "signature_rejected",
                    _ => "other_process",
                },
                "process_name": owner.map(|o| o.process_name.as_str()),
            }),
        );
        return false;
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn handle_socks5_client(
    mut stream: TcpStream,
    intercept_enabled: bool,
    owner: Option<ProcessIdentity>,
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

    let intercept =
        should_intercept_local_proxy(intercept_enabled, &target_host, target_port, &cfg, owner.as_ref())
            .await;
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

#[allow(clippy::too_many_arguments)]
async fn handle_http_connect_client(
    mut stream: TcpStream,
    intercept_enabled: bool,
    owner: Option<ProcessIdentity>,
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
    let intercept =
        should_intercept_local_proxy(intercept_enabled, &target_host, target_port, &cfg, owner.as_ref())
            .await;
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

enum BridgeBody {
    Buffered(Vec<u8>),
    Streaming {
        response: reqwest::Response,
        used_direct_dns: bool,
        path_for_log: String,
        started: Instant,
    },
}

struct BridgeResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: BridgeBody,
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
            body: BridgeBody::Buffered(body),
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

    fn with_header(mut self, name: &str, value: String) -> Self {
        self.headers.push((name.to_string(), value));
        self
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
    let mut tls = match tls_acceptor.accept(stream).await {
        Ok(tls) => tls,
        Err(err) => {
            stats.tls_handshake_failed.fetch_add(1, Ordering::Relaxed);
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "skydive.bridge.tls_handshake_failed",
                json!({ "error_kind": format!("{:?}", err.kind()) }),
            );
            return Err(err.into());
        }
    };
    let mut buffer = Vec::with_capacity(8192);
    loop {
        let req = match read_http_request(&mut tls, &mut buffer).await {
            Ok(req) => req,
            Err(ReadRequestError::Closed) => return Ok(()),
            Err(ReadRequestError::Status(code, err_code)) => {
                let resp = BridgeResponse::error(code, err_code, "Malformed or oversized HTTP request.");
                let _ = write_http_response(&mut tls, "GET", resp, true, &stats).await;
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
        let hangup_session_id = resp.hangup_session_id.clone();
        let write_res =
            write_http_response(&mut tls, &req.method, resp, client_wants_close, &stats).await;
        if write_res.is_err() {
            if let Some(id) = hangup_session_id.as_deref() {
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
    resp: BridgeResponse,
    close: bool,
    stats: &BridgeStats,
) -> Result<()> {
    let reason = http::StatusCode::from_u16(resp.status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("OK");
    let no_body_status = (100..200).contains(&resp.status) || matches!(resp.status, 204 | 304);
    let dynamic_hop = collect_connection_hop_headers(&resp.headers);
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason);
    let mut has_content_length = false;
    let is_streaming = matches!(resp.body, BridgeBody::Streaming { .. });
    for (k, v) in &resp.headers {
        // 防响应头注入（过滤换行）并跳过 hop-by-hop 头。
        if k.contains('\r') || k.contains('\n') || v.contains('\r') || v.contains('\n') {
            continue;
        }
        if is_hop_by_hop_header(k) || dynamic_hop.contains(&k.to_ascii_lowercase()) {
            continue;
        }
        if k.eq_ignore_ascii_case("content-length") {
            if is_streaming {
                continue;
            }
            has_content_length = true;
        }
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }

    match resp.body {
        BridgeBody::Buffered(body) => {
            if !no_body_status && !has_content_length {
                head.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            head.push_str(if close {
                "Connection: close\r\n\r\n"
            } else {
                "Connection: keep-alive\r\n\r\n"
            });
            stream.write_all(head.as_bytes()).await?;
            if !no_body_status && method != "HEAD" && !body.is_empty() {
                stream.write_all(&body).await?;
            }
            stream.flush().await?;
            Ok(())
        }
        BridgeBody::Streaming {
            mut response,
            used_direct_dns,
            path_for_log,
            started,
        } => {
            if !no_body_status && method != "HEAD" {
                head.push_str("Transfer-Encoding: chunked\r\n");
            }
            head.push_str(if close {
                "Connection: close\r\n\r\n"
            } else {
                "Connection: keep-alive\r\n\r\n"
            });
            stream.write_all(head.as_bytes()).await?;
            stream.flush().await?;
            if no_body_status || method == "HEAD" {
                return Ok(());
            }
            loop {
                let next =
                    tokio::time::timeout(FALLBACK_STREAM_IDLE_TIMEOUT, response.chunk()).await;
                match next {
                    Ok(Ok(Some(chunk))) => {
                        if chunk.is_empty() {
                            continue;
                        }
                        let chunk_head = format!("{:x}\r\n", chunk.len());
                        stream.write_all(chunk_head.as_bytes()).await?;
                        stream.write_all(&chunk).await?;
                        stream.write_all(b"\r\n").await?;
                        stream.flush().await?;
                    }
                    Ok(Ok(None)) => {
                        stream.write_all(b"0\r\n\r\n").await?;
                        stream.flush().await?;
                        return Ok(());
                    }
                    Ok(Err(_)) | Err(_) => {
                        if used_direct_dns {
                            dns::evict_cached_host("chatgpt.com", 443);
                        }
                        let err_code = if next.is_err() {
                            "upstream_stream_timeout"
                        } else {
                            "upstream_stream_failed"
                        };
                        stats.fallback_failed.fetch_add(1, Ordering::Relaxed);
                        *stats
                            .last_fallback_error
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = Some(err_code);
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "skydive.bridge.fallback_failed",
                            json!({
                                "method": method,
                                "path": path_for_log,
                                "error_code": err_code,
                                "streaming": true,
                                "elapsed_ms": started.elapsed().as_millis() as u64,
                            }),
                        );
                        return Err(anyhow!("上游流式透传失败 ({err_code})"));
                    }
                }
            }
        }
    }
}

fn collect_connection_hop_headers(headers: &[(String, String)]) -> HashSet<String> {
    let mut set = HashSet::new();
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("connection") {
            for token in v.split(',') {
                let name = token.trim().to_ascii_lowercase();
                if !name.is_empty() && name != "keep-alive" && name != "close" {
                    set.insert(name);
                }
            }
        }
    }
    set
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

/// 将合法的 origin-form 或指向 `chatgpt.com` 的 absolute-form URI 归一化为 origin-form；
/// 拒绝空串、含空白/控制字符、`//` 开头、非 `chatgpt.com` 域及 `@attacker` / `.attacker` 等权威部注入目标。
fn normalize_request_target(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    if raw.starts_with('/') {
        if raw.starts_with("//") {
            return None;
        }
        return Some(raw.to_string());
    }
    let url = reqwest::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str() != Some("chatgpt.com")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let path = url.path();
    if !path.starts_with('/') || path.starts_with("//") {
        return None;
    }
    let mut out = path.to_string();
    if let Some(q) = url.query() {
        out.push('?');
        out.push_str(q);
    }
    Some(out)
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
    let target = normalize_request_target(raw_target)
        .ok_or(ReadRequestError::Status(400, "invalid_request_target"))?;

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
    let (path_only, query) = req
        .target
        .split_once('?')
        .unwrap_or((req.target.as_str(), ""));
    let has_dcid_zero = query.split('&').any(|pair| pair == "dcid=0");

    // 1. 连通性预检
    if path_only == "/robots.txt" && matches!(req.method.as_str(), "GET" | "HEAD") {
        return BridgeResponse {
            status: 200,
            headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
            body: BridgeBody::Buffered(Vec::new()),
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
        let is_instant = protocol::is_instant_connect_body(&req.body);
        if is_instant {
            stats.instant_connect_offers.fetch_add(1, Ordering::Relaxed);
            if matches!(binding.info.protocol, Protocol::RawRoute | Protocol::OpenDive) {
                stats.failed_offers.fetch_add(1, Ordering::Relaxed);
                *stats.last_error.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some("instant_connect_unsupported");
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "skydive.bridge.instant_connect_rejected",
                    json!({
                        "protocol": binding.info.protocol,
                        "path": path_only,
                    }),
                );
                return BridgeResponse::error(
                    422,
                    "instant_connect_unsupported",
                    "Selected Skydive protocol does not support instant_connect pre-warming.",
                );
            }
        }
        let started = Instant::now();
        match binding.bridge_exchange(&req.body, has_dcid_zero).await {
            Ok(signal_resp) => {
                stats.answered_offers.fetch_add(1, Ordering::Relaxed);
                *stats.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                let session_id = signal_resp.body["session"]["id"]
                    .as_str()
                    .map(str::to_string);
                let body = serde_json::to_vec(&signal_resp.body).unwrap_or_else(|_| b"{}".to_vec());
                let has_cache_exp = signal_resp.cache_expires_at.is_some();
                let mut resp = BridgeResponse::json(201, body, session_id);
                if let Some(expires_at) = signal_resp.cache_expires_at {
                    resp = resp.with_header("OpenAI-Cache-Expires-At", expires_at);
                }
                if let Some(retry_after) = signal_resp.retry_after {
                    resp = resp.with_header("Retry-After", retry_after);
                }
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "skydive.bridge.signal_answered",
                    json!({
                        "protocol": binding.info.protocol,
                        "path": path_only,
                        "instant_connect": is_instant,
                        "has_cache_expires_at": has_cache_exp,
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                    }),
                );
                return resp;
            }
            Err(signal_err) => {
                let Error(code, err_code) = signal_err.error;
                stats.failed_offers.fetch_add(1, Ordering::Relaxed);
                *stats.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(err_code);
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "skydive.bridge.signal_failed",
                    json!({
                        "protocol": binding.info.protocol,
                        "path": path_only,
                        "status": code,
                        "error_code": err_code,
                        "instant_connect": is_instant,
                        "has_retry_after": signal_err.retry_after.is_some(),
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                    }),
                );
                let mut resp = BridgeResponse::error(
                    code,
                    err_code,
                    &format!("Codex++ Skydive relay error ({err_code})."),
                );
                if let Some(retry_after) = signal_err.retry_after {
                    resp = resp.with_header("Retry-After", retry_after);
                }
                return resp;
            }
        }
    }

    // 4. 其余所有 chatgpt.com 路径（含登录态、/backend-api/wham/usage、/backend-api/tbo/primary 等）：
    //    透明转发给真实的 chatgpt.com，保留官方账号鉴权与完整请求/响应头，绝不伪造权限或额度。
    forward_to_real_chatgpt(req, cfg, stats, exclude_ports).await
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FallbackClientTarget {
    DirectOverride,
    Proxy(String),
    ResolvedIpv4(Ipv4Addr),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FallbackClientKey {
    runtime: Option<tokio::runtime::Id>,
    target: FallbackClientTarget,
}

#[derive(Default)]
struct FallbackClientCache {
    entries: HashMap<FallbackClientKey, (reqwest::Client, u64)>,
    tick: u64,
}

fn fallback_client_cache() -> &'static Mutex<FallbackClientCache> {
    static CACHE: OnceLock<Mutex<FallbackClientCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn cached_fallback_client(
    target: FallbackClientTarget,
) -> std::result::Result<reqwest::Client, &'static str> {
    let key = FallbackClientKey {
        runtime: tokio::runtime::Handle::try_current().ok().map(|h| h.id()),
        target,
    };
    {
        let mut cache = fallback_client_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cache.tick += 1;
        let tick = cache.tick;
        if let Some((client, used)) = cache.entries.get_mut(&key) {
            *used = tick;
            return Ok(client.clone());
        }
    }

    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none());
    builder = match &key.target {
        FallbackClientTarget::DirectOverride => builder.no_proxy(),
        FallbackClientTarget::Proxy(proxy_url) => {
            let proxy = reqwest::Proxy::all(proxy_url).map_err(|_| "upstream_proxy_invalid")?;
            builder.proxy(proxy)
        }
        FallbackClientTarget::ResolvedIpv4(ip) => builder
            .resolve("chatgpt.com", SocketAddr::new(IpAddr::V4(*ip), 443))
            .no_proxy(),
    };
    let client = builder.build().map_err(|_| "bridge_client_error")?;

    let mut cache = fallback_client_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cache.tick += 1;
    let tick = cache.tick;
    if let Some((existing, used)) = cache.entries.get_mut(&key) {
        *used = tick;
        return Ok(existing.clone());
    }
    if cache.entries.len() >= FALLBACK_CLIENT_CACHE_LIMIT
        && let Some(oldest) = cache
            .entries
            .iter()
            .min_by_key(|(_, (_, used))| *used)
            .map(|(k, _)| k.clone())
    {
        cache.entries.remove(&oldest);
    }
    cache.entries.insert(key, (client.clone(), tick));
    Ok(client)
}

fn record_fallback_error(
    stats: &BridgeStats,
    method: &str,
    path_only: &str,
    err_code: &'static str,
    started: Instant,
    used_proxy: bool,
) -> BridgeResponse {
    stats.fallback_failed.fetch_add(1, Ordering::Relaxed);
    *stats
        .last_fallback_error
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(err_code);
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "skydive.bridge.fallback_failed",
        json!({
            "method": method,
            "path": path_only,
            "error_code": err_code,
            "used_proxy": used_proxy,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        }),
    );
    let status = if err_code == "bridge_client_error" {
        500
    } else if err_code == "upstream_timeout" {
        504
    } else {
        502
    };
    BridgeResponse::error(status, err_code, "Failed forwarding request to chatgpt.com.")
}

async fn forward_to_real_chatgpt(
    req: &HttpRequest,
    cfg: &BridgeProxyConfig,
    stats: &BridgeStats,
    exclude_ports: &[u16],
) -> BridgeResponse {
    let started = Instant::now();
    let path_only = req.target.split('?').next().unwrap_or(&req.target);
    stats.fallback_requests.fetch_add(1, Ordering::Relaxed);

    let Ok(method) = reqwest::Method::from_bytes(req.method.as_bytes()) else {
        return BridgeResponse::error(405, "invalid_method", "Unsupported HTTP method.");
    };

    let mut used_direct_dns = false;
    let mut used_proxy = false;
    let (client, target_url, expected_host) =
        if let Some(origin) = cfg.fallback_http_origin_override.as_deref() {
            let Ok(origin_url) = reqwest::Url::parse(origin) else {
                return BridgeResponse::error(
                    400,
                    "invalid_request_target",
                    "Invalid fallback origin configuration.",
                );
            };
            let client = match cached_fallback_client(FallbackClientTarget::DirectOverride) {
                Ok(c) => c,
                Err(code) => {
                    return record_fallback_error(
                        stats,
                        &req.method,
                        path_only,
                        code,
                        started,
                        false,
                    );
                }
            };
            (
                client,
                format!("{}{}", origin.trim_end_matches('/'), req.target),
                origin_url.host_str().map(str::to_string),
            )
        } else if let Some(proxy_url) = dns::resolve_reqwest_proxy_url(exclude_ports).await {
            used_proxy = true;
            let client = match cached_fallback_client(FallbackClientTarget::Proxy(proxy_url)) {
                Ok(c) => c,
                Err(code) => {
                    return record_fallback_error(
                        stats,
                        &req.method,
                        path_only,
                        code,
                        started,
                        true,
                    );
                }
            };
            (
                client,
                format!("https://chatgpt.com{}", req.target),
                Some("chatgpt.com".to_string()),
            )
        } else {
            used_direct_dns = true;
            let Ok(ip) = dns::resolve_ipv4_bypassing_hosts("chatgpt.com", &cfg.dns_servers).await
            else {
                return record_fallback_error(
                    stats,
                    &req.method,
                    path_only,
                    "upstream_dns_failed",
                    started,
                    false,
                );
            };
            let client = match cached_fallback_client(FallbackClientTarget::ResolvedIpv4(ip)) {
                Ok(c) => c,
                Err(code) => {
                    return record_fallback_error(
                        stats,
                        &req.method,
                        path_only,
                        code,
                        started,
                        false,
                    );
                }
            };
            (
                client,
                format!("https://chatgpt.com{}", req.target),
                Some("chatgpt.com".to_string()),
            )
        };

    let Ok(parsed_target_url) = reqwest::Url::parse(&target_url) else {
        return BridgeResponse::error(
            400,
            "invalid_request_target",
            "Malformed request target URL.",
        );
    };
    if !req.target.starts_with('/')
        || req.target.starts_with("//")
        || !parsed_target_url.username().is_empty()
        || parsed_target_url.password().is_some()
        || parsed_target_url.host_str() != expected_host.as_deref()
        || (cfg.fallback_http_origin_override.is_none()
            && (parsed_target_url.scheme() != "https"
                || parsed_target_url.host_str() != Some("chatgpt.com")))
    {
        return BridgeResponse::error(
            400,
            "invalid_request_target",
            "Request target must remain on chatgpt.com.",
        );
    }

    // 基于 hop-by-hop 黑名单完整透传官方请求头（保留 X-OpenAI-Product-Sku、x-openai-codex-pricing-chooser、
    // originator、OAI-App-Brand、openai-sentinel-*、Authorization、Cookie 等，并支持多值头）。
    let dynamic_hop = collect_connection_hop_headers(&req.headers);
    let mut header_map = reqwest::header::HeaderMap::new();
    for (k, v) in &req.headers {
        let lower = k.to_ascii_lowercase();
        if is_hop_by_hop_header(&lower)
            || dynamic_hop.contains(&lower)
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

    let mut builder = client.request(method, parsed_target_url).headers(header_map);
    if !req.body.is_empty() {
        builder = builder.body(req.body.clone());
    } else if matches!(req.method.as_str(), "POST" | "PUT" | "PATCH") {
        // 显式写入空体，确保 reqwest 发送 Content-Length: 0 避免部分网关返回 411。
        builder = builder.body(Vec::new());
    }

    let resp = match tokio::time::timeout(FALLBACK_HEADER_TIMEOUT, builder.send()).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(_)) => {
            if used_direct_dns {
                dns::evict_cached_host("chatgpt.com", 443);
            }
            return record_fallback_error(
                stats,
                &req.method,
                path_only,
                "upstream_forward_failed",
                started,
                used_proxy,
            );
        }
        Err(_) => {
            if used_direct_dns {
                dns::evict_cached_host("chatgpt.com", 443);
            }
            return record_fallback_error(
                stats,
                &req.method,
                path_only,
                "upstream_timeout",
                started,
                used_proxy,
            );
        }
    };

    let status = resp.status().as_u16();
    let is_head = req.method == "HEAD";
    let no_body_status = (100..200).contains(&status) || matches!(status, 204 | 304);
    let is_sse = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
    let has_content_length = resp.headers().contains_key("content-length");
    let should_stream = !no_body_status && !is_head && (is_sse || !has_content_length);

    let mut raw_headers = Vec::new();
    for (name, val) in resp.headers() {
        if let Ok(text) = val.to_str() {
            raw_headers.push((name.as_str().to_string(), text.to_string()));
        }
    }
    let resp_dynamic_hop = collect_connection_hop_headers(&raw_headers);
    let mut out_headers = Vec::new();
    for (key, text) in raw_headers {
        let lower = key.to_ascii_lowercase();
        if is_hop_by_hop_header(&lower) || resp_dynamic_hop.contains(&lower) {
            continue;
        }
        if lower == "content-length" && !is_head {
            continue;
        }
        out_headers.push((key, text));
    }

    if should_stream {
        *stats
            .last_fallback_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        return BridgeResponse {
            status,
            headers: out_headers,
            body: BridgeBody::Streaming {
                response: resp,
                used_direct_dns,
                path_for_log: path_only.to_string(),
                started,
            },
            hangup_session_id: None,
        };
    }

    if no_body_status || is_head {
        *stats
            .last_fallback_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        return BridgeResponse {
            status,
            headers: out_headers,
            body: BridgeBody::Buffered(Vec::new()),
            hangup_session_id: None,
        };
    }

    if resp
        .content_length()
        .is_some_and(|len| len > MAX_FALLBACK_BODY_BYTES as u64)
    {
        return record_fallback_error(
            stats,
            &req.method,
            path_only,
            "upstream_body_too_large",
            started,
            used_proxy,
        );
    }

    let mut resp = resp;
    let mut body = Vec::new();
    loop {
        match tokio::time::timeout(HTTP_IO_TIMEOUT, resp.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                if chunk.len() > MAX_FALLBACK_BODY_BYTES - body.len() {
                    return record_fallback_error(
                        stats,
                        &req.method,
                        path_only,
                        "upstream_body_too_large",
                        started,
                        used_proxy,
                    );
                }
                body.extend_from_slice(&chunk);
            }
            Ok(Ok(None)) => break,
            Ok(Err(_)) | Err(_) => {
                if used_direct_dns {
                    dns::evict_cached_host("chatgpt.com", 443);
                }
                return record_fallback_error(
                    stats,
                    &req.method,
                    path_only,
                    "upstream_body_failed",
                    started,
                    used_proxy,
                );
            }
        }
    }

    *stats
        .last_fallback_error
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    BridgeResponse {
        status,
        headers: out_headers,
        body: BridgeBody::Buffered(body),
        hangup_session_id: None,
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;

    #[test]
    fn normalize_request_target_accepts_origin_and_chatgpt_absolute_only() {
        assert_eq!(
            normalize_request_target("/backend-api/wham/usage?source=skydive").as_deref(),
            Some("/backend-api/wham/usage?source=skydive")
        );
        assert_eq!(
            normalize_request_target("https://chatgpt.com/realtime/sd?dcid=0").as_deref(),
            Some("/realtime/sd?dcid=0")
        );
        for bad in [
            "",
            "@attacker.example/steal",
            ".attacker.example/steal",
            "//attacker.example/steal",
            "https://attacker.example/steal",
            "https://chatgpt.com@attacker.example/steal",
            "https://ab.chatgpt.com/api",
            "/path with space",
            "/path\r\nX-Injected: 1",
            "https://chatgpt.com//attacker.example/steal",
        ] {
            assert_eq!(
                normalize_request_target(bad),
                None,
                "invalid target should be rejected: {bad:?}"
            );
        }
    }
}
