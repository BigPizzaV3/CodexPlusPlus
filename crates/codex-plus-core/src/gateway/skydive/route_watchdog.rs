//! 按需租约式 macOS 透明路由守护进程（`/etc/hosts` + `pf` 锚点）。
//!
//! 核心不变式（参考 SkyBridge Route Watchdog）：
//! - `/etc/hosts`（`chatgpt.com -> 127.0.0.1 / ::1`）与 `pf` 锚点（`lo0 :443 -> :<split_port>`）
//!   **仅在** Codex++ 持有活跃 Unix Domain Socket 租约期间生效；
//! - 关闭桥接、切回官方应用、退出 Codex++，或进程崩溃 / `kill -9`（内核立即关闭 socket 触发 EOF）
//!   均会在毫秒内自动删除 `/etc/hosts` 标记行、刷新 DNS 缓存、清空独立 `pf` 锚点并归还 `-E` 引用；
//! - LaunchDaemon 开机自启时先清理历史残留，再进入待机监听，确保绝不留下脏路由。

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, Notify};

pub const WATCHDOG_FLAG: &str = "--codex-plus-skydive-route-watchdog";
pub const DEFAULT_SOCKET_PATH: &str = "/var/run/codex-plus-skydive-route.sock";
pub const HOSTS_FILE_PATH: &str = "/etc/hosts";
pub const HOSTS_TAG: &str = "# codex-plus-skydive-route";
pub const PF_ANCHOR: &str = "com.codexplusplus.skydive";
pub const PF_CHILD_ANCHOR: &str = "com.apple/com.codexplusplus.skydive";
pub const LAUNCH_DAEMON_LABEL: &str = "com.bigpizzav3.codexplusplus.skydive-route";
pub const LAUNCH_DAEMON_PLIST: &str =
    "/Library/LaunchDaemons/com.bigpizzav3.codexplusplus.skydive-route.plist";
pub const WATCHDOG_DIR: &str = "/Library/Application Support/CodexPlusPlus";
pub const WATCHDOG_BIN: &str = "/Library/Application Support/CodexPlusPlus/skydive-route-watchdog";
pub const WATCHDOG_LOG: &str = "/var/log/codex-plus-skydive-route.log";

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
fn is_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let ret = unsafe { kill(pid, 0) };
    if ret == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(3) // 3 == ESRCH
}

#[cfg(not(unix))]
fn is_pid_alive(_pid: i32) -> bool {
    true
}

// ---------------------------------------------------------------------------
// `/etc/hosts` 幂等增删纯函数
// ---------------------------------------------------------------------------

fn is_managed_chatgpt_hosts_line(line: &str) -> bool {
    line.contains(HOSTS_TAG)
}

pub fn hosts_with_route_enabled(existing: &str) -> String {
    let mut cleaned = hosts_with_route_removed(existing);
    if !cleaned.is_empty() && !cleaned.ends_with('\n') {
        cleaned.push('\n');
    }
    cleaned.push_str(&format!("127.0.0.1 chatgpt.com {HOSTS_TAG}\n"));
    cleaned.push_str(&format!("::1 chatgpt.com {HOSTS_TAG}\n"));
    cleaned
}

pub fn hosts_with_route_removed(existing: &str) -> String {
    let mut out = String::with_capacity(existing.len());
    for line in existing.lines() {
        if is_managed_chatgpt_hosts_line(line) {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

pub fn hosts_has_route_entry(content: &str) -> bool {
    content.lines().any(is_managed_chatgpt_hosts_line)
}

// ---------------------------------------------------------------------------
// macOS `pfctl` 隔离锚点与引用计数租约
// ---------------------------------------------------------------------------

pub(crate) trait Pf: Send + Sync {
    fn run(&self, args: &[&str], stdin: Option<&str>) -> Result<String>;
}

struct Pfctl;

impl Pf for Pfctl {
    fn run(&self, args: &[&str], stdin: Option<&str>) -> Result<String> {
        let mut cmd = Command::new("/sbin/pfctl");
        cmd.args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        let mut child = cmd.spawn().context("启动 /sbin/pfctl 失败")?;
        if let Some(input) = stdin
            && let Some(mut handle) = child.stdin.take()
        {
            handle.write_all(input.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("pfctl {:?} 失败：{}", args, stderr.trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

fn pf_hook(nat_table: &str) -> Result<&'static str> {
    if nat_table
        .lines()
        .any(|l| l.trim().contains("rdr-anchor \"com.apple/*\""))
    {
        return Ok(PF_CHILD_ANCHOR);
    }
    if nat_table
        .lines()
        .any(|l| l.trim().contains(&format!("rdr-anchor \"{PF_ANCHOR}\"")))
    {
        return Ok(PF_ANCHOR);
    }
    bail!("PF NAT 表缺少可用的 rdr-anchor")
}

fn ensure_pf_hook(pf: &impl Pf) -> Result<&'static str> {
    let mut nat = pf.run(&["-s", "nat"], None)?;
    if let Ok(anchor) = pf_hook(&nat) {
        return Ok(anchor);
    }
    if nat.trim().is_empty() && pf.run(&["-N", "-f", "/etc/pf.conf"], None).is_ok() {
        nat = pf.run(&["-s", "nat"], None)?;
        if let Ok(anchor) = pf_hook(&nat) {
            return Ok(anchor);
        }
    }
    let mut combined = String::new();
    for line in nat.lines() {
        if !line.trim().is_empty() {
            combined.push_str(line);
            combined.push('\n');
        }
    }
    combined.push_str(&format!("rdr-anchor \"{PF_ANCHOR}\"\n"));
    pf.run(&["-N", "-nf", "-"], Some(&combined))?;
    pf.run(&["-N", "-f", "-"], Some(&combined))?;
    let after = pf.run(&["-s", "nat"], None)?;
    pf_hook(&after)
}

pub(crate) fn pf_rules(port: u16) -> String {
    format!(
        "rdr on lo0 inet proto tcp from 127.0.0.1 to 127.0.0.1 port 443 -> 127.0.0.1 port {port}\n\
         rdr on lo0 inet6 proto tcp from ::1 to ::1 port 443 -> ::1 port {port}\n"
    )
}

pub(crate) fn verify_pf_rules(table: &str, port: u16) -> Result<()> {
    for addr in ["127.0.0.1", "::1"] {
        let expected = format!(" to {addr} port 443 -> {addr} port {port}");
        ensure!(
            table.lines().any(|line| {
                let norm = line
                    .replace("port = ", "port ")
                    .replace("port https ", "port 443 ");
                norm.starts_with("rdr on lo0 ")
                    && norm.contains("proto tcp ")
                    && norm.trim_end().ends_with(&expected)
            }),
            "PF 未加载 {addr}:443 -> :{port} 规则"
        );
    }
    Ok(())
}

#[derive(Debug)]
struct PfLease {
    anchor: &'static str,
    reference: u64,
}

impl PfLease {
    fn acquire(pf: &impl Pf, port: u16) -> Result<Self> {
        ensure!(port != 0 && port != 443, "无效本地分流端口");
        let anchor = ensure_pf_hook(pf)?;
        let text = pf_rules(port);
        pf.run(&["-a", anchor, "-nf", "-"], Some(&text))?;
        let response = pf.run(&["-E"], None)?;
        let reference = response
            .lines()
            .find_map(|line| {
                let (label, value) = line.split_once(':')?;
                if label.trim() != "Token" {
                    return None;
                }
                value.trim().parse::<u64>().ok()
            })
            .context("pfctl -E 未返回引用 Token")?;
        let lease = Self { anchor, reference };
        if let Err(err) = lease.load(pf, port, &text) {
            let _ = lease.release(pf);
            return Err(err);
        }
        Ok(lease)
    }

    fn load(&self, pf: &impl Pf, port: u16, text: &str) -> Result<()> {
        pf.run(&["-a", self.anchor, "-f", "-"], Some(text))?;
        let info = pf.run(&["-s", "info"], None)?;
        ensure!(
            info.lines()
                .any(|s| s.split_whitespace().take(2).eq(["Status:", "Enabled"])),
            "PF 未启用"
        );
        verify_pf_rules(&pf.run(&["-a", self.anchor, "-s", "nat"], None)?, port)
    }

    fn release(self, pf: &impl Pf) -> Result<()> {
        let flush = pf.run(&["-a", self.anchor, "-F", "nat"], None);
        pf.run(&["-X", &self.reference.to_string()], None)?;
        flush.map(|_| ())
    }
}

fn clean_stale_pf(pf: &impl Pf) -> Result<()> {
    for anchor in [PF_ANCHOR, PF_CHILD_ANCHOR] {
        if let Ok(nat) = pf.run(&["-a", anchor, "-s", "nat"], None)
            && !nat.trim().is_empty()
        {
            let _ = pf.run(&["-a", anchor, "-F", "nat"], None);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 路由执行抽象（支持测试替身）
// ---------------------------------------------------------------------------

pub trait RouteApplier: Send + Sync {
    fn activate(&self, split_port: u16) -> Result<()>;
    fn deactivate(&self) -> Result<()>;
    fn is_active(&self) -> bool;
}

pub struct MacOsRouteApplier {
    hosts_path: PathBuf,
    pf_lease: Arc<std::sync::Mutex<Option<PfLease>>>,
}

impl Default for MacOsRouteApplier {
    fn default() -> Self {
        Self {
            hosts_path: PathBuf::from(HOSTS_FILE_PATH),
            pf_lease: Arc::default(),
        }
    }
}

impl MacOsRouteApplier {
    fn write_hosts_atomic(&self, content: &str) -> Result<()> {
        let parent = self.hosts_path.parent().unwrap_or_else(|| Path::new("/etc"));
        let tmp = parent.join(format!(".hosts.codexplus.tmp.{}", std::process::id()));
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644));
        }
        fs::rename(&tmp, &self.hosts_path).map_err(|err| {
            let _ = fs::remove_file(&tmp);
            anyhow!("替换 {} 失败：{err}", self.hosts_path.display())
        })
    }

    fn flush_dns_cache() {
        let _ = Command::new("/usr/bin/dscacheutil")
            .arg("-flushcache")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("/usr/bin/killall")
            .args(["-HUP", "mDNSResponder"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

impl RouteApplier for MacOsRouteApplier {
    fn activate(&self, split_port: u16) -> Result<()> {
        let mut active = self.pf_lease.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = active.take() {
            let _ = old.release(&Pfctl);
        }
        let lease = PfLease::acquire(&Pfctl, split_port)?;
        let update = || -> Result<()> {
            let current = fs::read_to_string(&self.hosts_path)?;
            let updated = hosts_with_route_enabled(&current);
            if updated != current {
                self.write_hosts_atomic(&updated)?;
            }
            Ok(())
        };
        if let Err(err) = update() {
            let _ = lease.release(&Pfctl);
            return Err(err);
        }
        *active = Some(lease);
        Self::flush_dns_cache();
        Ok(())
    }

    fn deactivate(&self) -> Result<()> {
        if let Ok(current) = fs::read_to_string(&self.hosts_path) {
            let cleaned = hosts_with_route_removed(&current);
            if cleaned != current {
                self.write_hosts_atomic(&cleaned)?;
                Self::flush_dns_cache();
            }
        }
        let mut active = self.pf_lease.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(lease) = active.take() {
            lease.release(&Pfctl)?;
        } else {
            let _ = clean_stale_pf(&Pfctl);
        }
        Ok(())
    }

    fn is_active(&self) -> bool {
        self.pf_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
            && fs::read_to_string(&self.hosts_path)
                .map(|s| hosts_has_route_entry(&s))
                .unwrap_or(false)
    }
}

// ---------------------------------------------------------------------------
// Watchdog 服务端（运行在 root LaunchDaemon 或测试任务内）
// ---------------------------------------------------------------------------

#[cfg(unix)]
struct WatchdogState {
    leases: HashMap<u64, (Option<i32>, u16)>,
    active_port: Option<u16>,
}

#[cfg(unix)]
static WATCHDOG_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    WATCHDOG_STOP_REQUESTED.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install_termination_handlers() {
    WATCHDOG_STOP_REQUESTED.store(false, Ordering::SeqCst);
    unsafe {
        libc::signal(
            libc::SIGTERM,
            handle_termination_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            handle_termination_signal as *const () as libc::sighandler_t,
        );
    }
}

#[cfg(unix)]
pub async fn run_watchdog_daemon(socket_path: &Path, default_split_port: u16) -> Result<()> {
    install_termination_handlers();
    let applier = Arc::new(MacOsRouteApplier::default());
    serve_watchdog_with_applier(socket_path, default_split_port, applier, None).await
}

#[cfg(unix)]
pub async fn serve_watchdog_with_applier(
    socket_path: &Path,
    default_split_port: u16,
    applier: Arc<dyn RouteApplier>,
    external_shutdown: Option<Arc<Notify>>,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixListener;

    // 启动不变式：先清空任何历史残留，确保默认系统网络干净。
    let _ = applier.deactivate();

    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if socket_path.exists() {
        let _ = fs::remove_file(socket_path);
    }
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("监听 Watchdog socket 失败：{}", socket_path.display()))?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o666))?;

    let state = Arc::new(Mutex::new(WatchdogState {
        leases: HashMap::new(),
        active_port: None,
    }));
    let next_id = Arc::new(AtomicU64::new(1));

    // 二次保险：1 秒巡检持有租约的客户端 PID 是否存活。
    let guard_state = Arc::clone(&state);
    let guard_applier = Arc::clone(&applier);
    let guard_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let mut g = guard_state.lock().await;
            if g.leases.is_empty() {
                if g.active_port.is_some() {
                    let _ = guard_applier.deactivate();
                    g.active_port = None;
                }
                continue;
            }
            let before = g.leases.len();
            g.leases
                .retain(|_, (pid_opt, _)| pid_opt.is_none_or(is_pid_alive));
            if g.leases.len() < before && g.leases.is_empty() && g.active_port.is_some() {
                let _ = guard_applier.deactivate();
                g.active_port = None;
            }
        }
    });

    let install_signal_watch = external_shutdown.is_none();
    let shutdown = external_shutdown.unwrap_or_else(|| Arc::new(Notify::new()));
    let shutdown_sig = Arc::clone(&shutdown);
    let signal_task = tokio::spawn(async move {
        if !install_signal_watch {
            std::future::pending::<()>().await;
        }
        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        loop {
            ticker.tick().await;
            if WATCHDOG_STOP_REQUESTED.load(Ordering::SeqCst) {
                shutdown_sig.notify_waiters();
                break;
            }
        }
    });

    loop {
        tokio::select! {
            _ = shutdown.notified() => break,
            accept = listener.accept() => {
                let Ok((stream, _)) = accept else { break };
                let st = Arc::clone(&state);
                let ap = Arc::clone(&applier);
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    handle_watchdog_conn(stream, id, default_split_port, st, ap).await;
                });
            }
        }
    }

    guard_task.abort();
    signal_task.abort();
    let _ = applier.deactivate();
    let _ = fs::remove_file(socket_path);
    Ok(())
}

#[cfg(unix)]
async fn handle_watchdog_conn(
    stream: tokio::net::UnixStream,
    lease_id: u64,
    default_split_port: u16,
    state: Arc<Mutex<WatchdogState>>,
    applier: Arc<dyn RouteApplier>,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let mut holding = false;

    loop {
        line.clear();
        let Ok(n) = reader.read_line(&mut line).await else {
            break;
        };
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        let cmd = parts.first().copied().unwrap_or("");
        let reply = match cmd {
            "ENABLE" => {
                let pid = parts.get(1).and_then(|s| s.parse::<i32>().ok());
                let port = parts
                    .get(2)
                    .and_then(|s| s.parse::<u16>().ok())
                    .filter(|&p| p != 0 && p != 443)
                    .unwrap_or(default_split_port);
                let mut g = state.lock().await;
                let need_apply = g.active_port != Some(port);
                let res = if need_apply {
                    applier.activate(port)
                } else {
                    Ok(())
                };
                match res {
                    Ok(()) => {
                        g.leases.insert(lease_id, (pid, port));
                        g.active_port = Some(port);
                        holding = true;
                        format!("OK ACTIVE {port}\n")
                    }
                    Err(err) => format!("ERR {err}\n"),
                }
            }
            "DISABLE" => {
                let mut g = state.lock().await;
                g.leases.remove(&lease_id);
                holding = false;
                if g.leases.is_empty() && g.active_port.is_some() {
                    let _ = applier.deactivate();
                    g.active_port = None;
                }
                "OK CLEAN\n".to_string()
            }
            "STATUS" => {
                let g = state.lock().await;
                let active = usize::from(g.active_port.is_some());
                let port = g.active_port.unwrap_or(0);
                format!("OK ACTIVE={active} LEASES={} PORT={port}\n", g.leases.len())
            }
            _ => "ERR unknown_command\n".to_string(),
        };
        if write_half.write_all(reply.as_bytes()).await.is_err() {
            break;
        }
    }

    // 关键不变式：连接断开（正常关闭、崩溃、kill -9）立即回收该租约。
    if holding {
        let mut g = state.lock().await;
        g.leases.remove(&lease_id);
        if g.leases.is_empty() && g.active_port.is_some() {
            let _ = applier.deactivate();
            g.active_port = None;
        }
    }
}

// ---------------------------------------------------------------------------
// 客户端租约句柄（由 Codex++ 管理器持有）
// ---------------------------------------------------------------------------

#[cfg(unix)]
pub struct RouteLeaseGuard {
    stream: Mutex<Option<tokio::net::UnixStream>>,
    active: AtomicBool,
}

#[cfg(unix)]
impl RouteLeaseGuard {
    pub async fn acquire(socket_path: &Path, split_port: u16) -> Result<Self> {
        let mut stream = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::UnixStream::connect(socket_path),
        )
        .await
        .map_err(|_| anyhow!("连接透明路由守护进程超时"))??;
        let cmd = format!("ENABLE {} {split_port}\n", std::process::id());
        stream.write_all(cmd.as_bytes()).await?;
        let mut reader = BufReader::new(&mut stream);
        let mut reply = String::new();
        tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut reply))
            .await
            .map_err(|_| anyhow!("等待透明路由激活响应超时"))??;
        if !reply.starts_with("OK ") {
            bail!("透明路由激活失败：{}", reply.trim());
        }
        Ok(Self {
            stream: Mutex::new(Some(stream)),
            active: AtomicBool::new(true),
        })
    }

    pub async fn release(&self) {
        self.active.store(false, Ordering::Release);
        if let Some(mut stream) = self.stream.lock().await.take() {
            let _ = stream.write_all(b"DISABLE\n").await;
            let mut reader = BufReader::new(&mut stream);
            let mut reply = String::new();
            let _ = tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut reply)).await;
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

#[cfg(unix)]
pub fn watchdog_ready(socket_path: &Path) -> bool {
    use std::io::{BufRead, BufReader as StdBufReader};
    use std::os::unix::net::UnixStream;
    let Ok(mut stream) = UnixStream::connect(socket_path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    if stream.write_all(b"STATUS\n").is_err() {
        return false;
    }
    let mut line = String::new();
    let mut reader = StdBufReader::new(stream);
    reader.read_line(&mut line).is_ok() && line.starts_with("OK ")
}

#[cfg(not(unix))]
pub fn watchdog_ready(_socket_path: &Path) -> bool {
    false
}

pub fn watchdog_installed() -> bool {
    #[cfg(target_os = "macos")]
    {
        Path::new(LAUNCH_DAEMON_PLIST).is_file() && Path::new(WATCHDOG_BIN).is_file()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// 通过 macOS 原生管理员认证弹窗安装按需透明路由 LaunchDaemon。
///
/// 守护进程复用当前已签名的 Codex++ 主二进制（`--codex-plus-skydive-route-watchdog`），
/// 开机及空闲时自动保持 `/etc/hosts` 和 `pf` 干净，仅在桥接开启并持有租约时生效。
pub fn install_watchdog_interactive() -> std::result::Result<(), &'static str> {
    #[cfg(not(target_os = "macos"))]
    {
        Err("bridge_unsupported")
    }
    #[cfg(target_os = "macos")]
    {
        let exe = std::env::current_exe().map_err(|_| "route_install_failed")?;
        let exe_str = exe.to_str().ok_or("route_install_failed")?;
        let plist = render_launch_daemon_plist(super::bridge::DEFAULT_SPLIT_PORT);
        let tmp_plist = crate::paths::default_app_state_dir()
            .join(format!("skydive-route-{}.plist", std::process::id()));
        if let Some(parent) = tmp_plist.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&tmp_plist, plist).map_err(|_| "route_install_failed")?;
        let tmp_str = tmp_plist.to_str().ok_or("route_install_failed")?;

        let script_body = format!(
            "set -e\n\
             /bin/mkdir -p '{WATCHDOG_DIR}'\n\
             if [ -f '{LAUNCH_DAEMON_PLIST}' ]; then /bin/launchctl bootout system '{LAUNCH_DAEMON_PLIST}' >/dev/null 2>&1 || true; fi\n\
             /bin/rm -f '{DEFAULT_SOCKET_PATH}'\n\
             /usr/bin/install -o root -g wheel -m 0755 {} '{WATCHDOG_BIN}'\n\
             /usr/bin/install -o root -g wheel -m 0644 {} '{LAUNCH_DAEMON_PLIST}'\n\
             /bin/launchctl bootstrap system '{LAUNCH_DAEMON_PLIST}'\n\
             /bin/launchctl kickstart -k system/{LAUNCH_DAEMON_LABEL} >/dev/null 2>&1 || true\n",
            shell_quote(exe_str),
            shell_quote(tmp_str),
        );
        let result = run_applescript_admin(&script_body);
        let _ = fs::remove_file(&tmp_plist);
        result.map_err(|_| "route_install_failed")?;

        // 最多等 3 秒待 Unix Socket 就绪。
        for _ in 0..15 {
            if watchdog_ready(Path::new(DEFAULT_SOCKET_PATH)) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err("route_watchdog_unavailable")
    }
}

/// 通过 macOS 原生管理员认证弹窗彻底卸载透明路由 LaunchDaemon 并恢复系统 `/etc/hosts` 与 `pf`。
pub fn uninstall_watchdog_interactive() -> std::result::Result<(), &'static str> {
    #[cfg(not(target_os = "macos"))]
    {
        Err("bridge_unsupported")
    }
    #[cfg(target_os = "macos")]
    {
        let script_body = format!(
            "set -e\n\
             if [ -f '{LAUNCH_DAEMON_PLIST}' ]; then /bin/launchctl bootout system '{LAUNCH_DAEMON_PLIST}' >/dev/null 2>&1 || true; fi\n\
             /bin/rm -f '{LAUNCH_DAEMON_PLIST}' '{WATCHDOG_BIN}' '{DEFAULT_SOCKET_PATH}'\n\
             /sbin/pfctl -a '{PF_ANCHOR}' -F nat >/dev/null 2>&1 || true\n\
             /sbin/pfctl -a '{PF_CHILD_ANCHOR}' -F nat >/dev/null 2>&1 || true\n\
             if /usr/bin/grep -q '{HOSTS_TAG}' '{HOSTS_FILE_PATH}' 2>/dev/null; then\n\
               /usr/bin/sed -i.codexplus.bak '/{HOSTS_TAG}/d' '{HOSTS_FILE_PATH}'\n\
               /bin/rm -f '{HOSTS_FILE_PATH}.codexplus.bak'\n\
               /usr/bin/dscacheutil -flushcache >/dev/null 2>&1 || true\n\
               /usr/bin/killall -HUP mDNSResponder >/dev/null 2>&1 || true\n\
             fi\n"
        );
        run_applescript_admin(&script_body).map_err(|_| "route_uninstall_failed")
    }
}

#[cfg(target_os = "macos")]
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(target_os = "macos")]
fn run_applescript_admin(shell_script: &str) -> Result<()> {
    let escaped = shell_script.replace('\\', r"\\").replace('"', r#"\""#);
    let apple_script = format!("do shell script \"{escaped}\" with administrator privileges");
    let out = Command::new("/usr/bin/osascript")
        .args(["-e", &apple_script])
        .output()
        .context("调用 osascript 授权失败")?;
    if !out.status.success() {
        bail!(
            "管理员授权取消或失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

pub fn render_launch_daemon_plist(split_port: u16) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LAUNCH_DAEMON_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{WATCHDOG_BIN}</string>
    <string>{WATCHDOG_FLAG}</string>
    <string>{DEFAULT_SOCKET_PATH}</string>
    <string>{split_port}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>{WATCHDOG_LOG}</string>
  <key>StandardErrorPath</key>
  <string>{WATCHDOG_LOG}</string>
</dict>
</plist>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct FakeApplier {
        active_port: std::sync::Mutex<Option<u16>>,
        activations: AtomicUsize,
        deactivations: AtomicUsize,
    }

    impl FakeApplier {
        fn new() -> Self {
            Self {
                active_port: std::sync::Mutex::new(None),
                activations: AtomicUsize::new(0),
                deactivations: AtomicUsize::new(0),
            }
        }
    }

    impl RouteApplier for FakeApplier {
        fn activate(&self, split_port: u16) -> Result<()> {
            *self.active_port.lock().unwrap() = Some(split_port);
            self.activations.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn deactivate(&self) -> Result<()> {
            *self.active_port.lock().unwrap() = None;
            self.deactivations.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn is_active(&self) -> bool {
            self.active_port.lock().unwrap().is_some()
        }
    }

    #[test]
    fn hosts_enable_and_remove_are_idempotent_and_preserve_user_entries() {
        let original = "127.0.0.1 localhost\n10.0.0.5 intranet.example\n";
        let enabled = hosts_with_route_enabled(original);
        assert!(hosts_has_route_entry(&enabled));
        assert!(enabled.contains("127.0.0.1 chatgpt.com # codex-plus-skydive-route"));
        assert!(enabled.contains("::1 chatgpt.com # codex-plus-skydive-route"));
        // 幂等
        assert_eq!(hosts_with_route_enabled(&enabled), enabled);
        let removed = hosts_with_route_removed(&enabled);
        assert!(!hosts_has_route_entry(&removed));
        assert_eq!(removed, original);
    }

    #[test]
    fn pf_rules_format_and_verification() {
        let text = pf_rules(8443);
        assert!(verify_pf_rules(&text, 8443).is_ok());
        assert!(verify_pf_rules(&text, 9443).is_err());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watchdog_lease_auto_cleans_on_drop_and_disable() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("watchdog.sock");
        let applier = Arc::new(FakeApplier::new());
        let shutdown = Arc::new(Notify::new());
        let server_sock = sock.clone();
        let server_applier = Arc::clone(&applier);
        let server_shutdown = Arc::clone(&shutdown);

        let handle = tokio::spawn(async move {
            let _ = serve_watchdog_with_applier(
                &server_sock,
                8443,
                server_applier,
                Some(server_shutdown),
            )
            .await;
        });

        for _ in 0..40 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(watchdog_ready(&sock));
        assert!(!applier.is_active(), "启动后默认系统路由必须干净");

        // 1. 获取租约激活路由
        let lease1 = RouteLeaseGuard::acquire(&sock, 8443).await.unwrap();
        assert!(applier.is_active());
        assert_eq!(*applier.active_port.lock().unwrap(), Some(8443));

        // 2. 第二个租约进来，第一个显式释放后路由仍保持活跃
        let lease2 = RouteLeaseGuard::acquire(&sock, 8443).await.unwrap();
        lease1.release().await;
        assert!(applier.is_active());

        // 3. 模拟崩溃（直接 drop 不发 DISABLE）：内核关闭 socket -> EOF 自动清理
        drop(lease2);
        for _ in 0..40 {
            if !applier.is_active() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!applier.is_active(), "客户端断开后必须自动清理系统路由");

        shutdown.notify_waiters();
        let _ = handle.await;
    }
}
