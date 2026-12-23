//! 按需租约式 macOS 透明路由守护进程（`/etc/hosts` + `pf` 锚点）。
//!
//! 核心不变式（参考 SkyBridge Route Watchdog，并强化权限与容错）：
//! - `/etc/hosts`（`chatgpt.com -> 127.0.0.1 / ::1`）与 `pf` 锚点（`lo0 :443 -> :<split_port>`）
//!   **仅在** Codex++ 持有活跃 Unix Domain Socket 租约期间生效；
//! - `pfctl -E` 从 `stderr` 与 `stdout` 联合解析引用 `Token` 并原子持久化到
//!   `/var/run/codex-plus-skydive-pf.token`（`0600`），崩溃或卸载时必定 `-X` 归还引用，绝不泄漏；
//! - 控制 Socket 绑定到安装用户（`0600` + `chown`），每次连接通过内核 `LOCAL_PEERPID` /
//!   `LOCAL_PEERCRED` 校验真实对端 UID 与 PID，拒绝非授权本机进程与伪造 PID；
//! - 关闭桥接、切回官方应用、退出 Codex++ 或进程崩溃（EOF + 1 秒 PID 存活巡检）均自动清理。

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, Notify};

pub const WATCHDOG_FLAG: &str = "--codex-plus-skydive-route-watchdog";
pub const WATCHDOG_PROTO_VERSION: u32 = 3;
pub const WATCHDOG_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const ERR_PF_LO0_SKIPPED: &str = "pf_lo0_skipped";
pub const DEFAULT_SOCKET_PATH: &str = "/var/run/codex-plus-skydive-route.sock";
pub const PF_TOKEN_FILE: &str = "/var/run/codex-plus-skydive-pf.token";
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

/// 通过 macOS 内核 `LOCAL_PEERPID` / `LOCAL_PEERCRED` 获取 Unix Socket 真实对端 `(pid, uid)`。
#[cfg(target_os = "macos")]
fn peer_credentials(stream: &tokio::net::UnixStream) -> Option<(i32, u32)> {
    use std::os::fd::AsRawFd;
    const SOL_LOCAL: libc::c_int = 0;
    const LOCAL_PEERCRED: libc::c_int = 1;
    const LOCAL_PEERPID: libc::c_int = 2;
    const XUCRED_SIZE: usize = 76;
    const CR_UID_OFFSET: usize = 4;

    let fd = stream.as_raw_fd();
    let mut pid: libc::pid_t = 0;
    let mut pid_len: libc::socklen_t = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let r_pid = unsafe {
        libc::getsockopt(
            fd,
            SOL_LOCAL,
            LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast::<libc::c_void>(),
            &mut pid_len,
        )
    };
    if r_pid != 0 || pid <= 0 {
        return None;
    }

    let mut cred = [0u8; XUCRED_SIZE];
    let mut cred_len: libc::socklen_t = XUCRED_SIZE as libc::socklen_t;
    let r_cred = unsafe {
        libc::getsockopt(
            fd,
            SOL_LOCAL,
            LOCAL_PEERCRED,
            cred.as_mut_ptr().cast::<libc::c_void>(),
            &mut cred_len,
        )
    };
    if r_cred != 0 || (cred_len as usize) < CR_UID_OFFSET + 4 {
        return None;
    }
    let uid = u32::from_ne_bytes(
        cred[CR_UID_OFFSET..CR_UID_OFFSET + 4]
            .try_into()
            .unwrap(),
    );
    Some((pid as i32, uid))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn peer_credentials(stream: &tokio::net::UnixStream) -> Option<(i32, u32)> {
    stream
        .peer_cred()
        .ok()
        .and_then(|c| c.pid().map(|p| (p, c.uid())))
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
    /// 返回 `(stdout, stderr)`，确保 `pfctl -E` 输出在 `stderr` 的 `Token` 也能被准确解析。
    fn run_output(&self, args: &[&str], stdin: Option<&str>) -> Result<(String, String)>;

    fn run(&self, args: &[&str], stdin: Option<&str>) -> Result<String> {
        let (stdout, _stderr) = self.run_output(args, stdin)?;
        Ok(stdout)
    }
}

struct Pfctl;

impl Pf for Pfctl {
    #[cfg(target_os = "macos")]
    fn run_output(&self, args: &[&str], stdin: Option<&str>) -> Result<(String, String)> {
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
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        if !out.status.success() {
            bail!("pfctl {:?} 失败：{}", args, stderr.trim());
        }
        Ok((stdout, stderr))
    }

    #[cfg(not(target_os = "macos"))]
    fn run_output(&self, _args: &[&str], _stdin: Option<&str>) -> Result<(String, String)> {
        bail!("仅 macOS 支持 /sbin/pfctl");
    }
}

fn watchdog_log(msg: &str) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    eprintln!("[{ts}] [skydive-route-watchdog] {msg}");
}

/// 解析 `/sbin/pfctl -s Interfaces -v` 输出，判断 `lo0` 是否带有 `(Skip)` 标记。
pub(crate) fn parse_pf_lo0_skipped(interfaces_output: &str) -> bool {
    let mut in_lo0 = false;
    for raw_line in interfaces_output.lines() {
        let is_header = !raw_line.starts_with(char::is_whitespace) && !raw_line.trim().is_empty();
        if is_header {
            let trimmed = raw_line.trim();
            let iface = trimmed.split_whitespace().next().unwrap_or("");
            in_lo0 = iface == "lo0";
            if in_lo0 && trimmed.contains("(Skip)") {
                return true;
            }
            continue;
        }
        if in_lo0 && raw_line.contains("(Skip)") {
            return true;
        }
    }
    false
}

/// 解析 `/etc/pf.conf` 静态配置，检测是否存在 `set skip on lo0` / `set skip on { ... lo0 ... }`。
/// 供非 root 管理器进程在 Watchdog 未运行时作为只读兜底诊断使用。
pub(crate) fn parse_pf_conf_skips_lo0(pf_conf: &str) -> bool {
    for raw in pf_conf.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() >= 4
            && tokens[0].eq_ignore_ascii_case("set")
            && tokens[1].eq_ignore_ascii_case("skip")
            && tokens[2].eq_ignore_ascii_case("on")
        {
            let rest = tokens[3..].join(" ");
            for item in rest.split(|c: char| c.is_whitespace() || matches!(c, '{' | '}' | ',')) {
                if item == "lo0" || item == "lo" {
                    return true;
                }
            }
        }
    }
    false
}

fn check_pf_lo0_skipped_with_pf(pf: &impl Pf) -> bool {
    pf.run(&["-s", "Interfaces", "-v"], None)
        .map(|out| parse_pf_lo0_skipped(&out))
        .unwrap_or(false)
}

/// 只读探测当前系统 PF 是否跳过 `lo0`（`set skip on lo0`）。
/// 优先使用已运行 root Watchdog 返回的内核实时探测结果，未运行时回退尝试 `pfctl` 与只读解析 `/etc/pf.conf`。
pub fn is_pf_lo0_skipped() -> bool {
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
    #[cfg(target_os = "macos")]
    {
        let probe = probe_watchdog(Path::new(DEFAULT_SOCKET_PATH));
        if probe.ready && probe.proto_compatible {
            return probe.pf_lo0_skipped;
        }
        if let Ok(out) = Pfctl.run(&["-s", "Interfaces", "-v"], None) {
            return parse_pf_lo0_skipped(&out);
        }
        fs::read_to_string("/etc/pf.conf")
            .map(|text| parse_pf_conf_skips_lo0(&text))
            .unwrap_or(false)
    }
}

pub fn is_lo0_skipped_error(err: &anyhow::Error) -> bool {
    err.to_string().contains(ERR_PF_LO0_SKIPPED)
}

pub(crate) fn parse_pf_enable_token(stdout: &str, stderr: &str) -> Option<u64> {
    // 实机反汇编 `/sbin/pfctl` 证实 `pfctl -E` 将 `Token : <u64>` 写入 stderr，同时兼容 stdout。
    stderr.lines().chain(stdout.lines()).find_map(|line| {
        let (label, value) = line.split_once(':')?;
        if label.trim() != "Token" {
            return None;
        }
        value.trim().parse::<u64>().ok()
    })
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

fn persist_pf_token(token_path: &Path, token: u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(mut f) = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(token_path)
        {
            let _ = write!(f, "{token}\n");
            let _ = f.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (token_path, token);
    }
}

fn clear_persisted_pf_token(token_path: &Path, pf: &impl Pf) {
    if let Ok(text) = fs::read_to_string(token_path)
        && let Ok(token) = text.trim().parse::<u64>()
    {
        let _ = pf.run_output(&["-X", &token.to_string()], None);
    }
    let _ = fs::remove_file(token_path);
}

#[derive(Debug)]
struct PfLease {
    anchor: &'static str,
    reference: u64,
    token_path: PathBuf,
}

impl PfLease {
    fn acquire(pf: &impl Pf, port: u16, token_path: PathBuf) -> Result<Self> {
        ensure!(port != 0 && port != 443, "无效本地分流端口");
        if check_pf_lo0_skipped_with_pf(pf) {
            watchdog_log("检测到 PF 已配置 set skip on lo0，拒绝激活透明路由");
            bail!("{ERR_PF_LO0_SKIPPED}: PF 已跳过 lo0（set skip on lo0），透明路由规则无法生效");
        }
        // 若存在上次异常崩溃遗留的 token，先归还再申请。
        clear_persisted_pf_token(&token_path, pf);
        let anchor = ensure_pf_hook(pf)?;
        let text = pf_rules(port);
        pf.run(&["-a", anchor, "-nf", "-"], Some(&text))?;
        let (stdout, stderr) = pf.run_output(&["-E"], None)?;
        let reference = parse_pf_enable_token(&stdout, &stderr)
            .context("pfctl -E 未返回引用 Token")?;
        persist_pf_token(&token_path, reference);
        let lease = Self {
            anchor,
            reference,
            token_path,
        };
        if let Err(err) = lease.load(pf, port, &text) {
            let _ = lease.release(pf);
            return Err(err);
        }
        Ok(lease)
    }

    fn reload(&self, pf: &impl Pf, port: u16) -> Result<()> {
        ensure!(port != 0 && port != 443, "无效本地分流端口");
        let text = pf_rules(port);
        pf.run(&["-a", self.anchor, "-nf", "-"], Some(&text))?;
        self.load(pf, port, &text)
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
        let release = pf.run_output(&["-X", &self.reference.to_string()], None);
        let _ = fs::remove_file(&self.token_path);
        release?;
        flush.map(|_| ())
    }
}

fn clean_stale_pf(pf: &impl Pf, token_path: &Path) -> Result<()> {
    for anchor in [PF_ANCHOR, PF_CHILD_ANCHOR] {
        if let Ok(nat) = pf.run(&["-a", anchor, "-s", "nat"], None)
            && !nat.trim().is_empty()
        {
            let _ = pf.run(&["-a", anchor, "-F", "nat"], None);
        }
    }
    clear_persisted_pf_token(token_path, pf);
    Ok(())
}

// ---------------------------------------------------------------------------
// 路由执行抽象（支持测试替身）
// ---------------------------------------------------------------------------

pub trait RouteApplier: Send + Sync {
    fn activate(&self, split_port: u16) -> Result<()>;
    fn deactivate(&self) -> Result<()>;
    fn is_active(&self) -> bool;
    fn is_pf_lo0_skipped(&self) -> bool {
        false
    }
}

pub struct MacOsRouteApplier {
    hosts_path: PathBuf,
    token_path: PathBuf,
    pf_lease: Arc<std::sync::Mutex<Option<PfLease>>>,
}

impl Default for MacOsRouteApplier {
    fn default() -> Self {
        Self {
            hosts_path: PathBuf::from(HOSTS_FILE_PATH),
            token_path: PathBuf::from(PF_TOKEN_FILE),
            pf_lease: Arc::default(),
        }
    }
}

impl MacOsRouteApplier {
    /// 解析 symlink 目标路径（兼容 SwitchHosts 等工具在 `/etc/hosts` 建的软链）后原子替换。
    fn write_hosts_atomic(&self, content: &str) -> Result<()> {
        let target = fs::canonicalize(&self.hosts_path).unwrap_or_else(|_| self.hosts_path.clone());
        let parent = target.parent().unwrap_or_else(|| Path::new("/etc"));
        let tmp = parent.join(format!(
            ".hosts.codexplus.tmp.{}",
            uuid::Uuid::new_v4().simple()
        ));
        let write_result = (|| -> Result<()> {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.custom_flags(libc::O_NOFOLLOW).mode(0o644);
            }
            let mut file = opts.open(&tmp)?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = file.set_permissions(fs::Permissions::from_mode(0o644));
            }
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        fs::rename(&tmp, &target).map_err(|err| {
            let _ = fs::remove_file(&tmp);
            anyhow!("替换 {} 失败：{err}", target.display())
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
        if let Some(existing) = active.as_ref() {
            // 原地重载端口规则，避免先 release 再 acquire 造成 PF 抖动。
            existing.reload(&Pfctl, split_port)?;
        } else {
            let lease = PfLease::acquire(&Pfctl, split_port, self.token_path.clone())?;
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
        }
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
            let _ = clean_stale_pf(&Pfctl, &self.token_path);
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

    fn is_pf_lo0_skipped(&self) -> bool {
        check_pf_lo0_skipped_with_pf(&Pfctl)
    }
}

// ---------------------------------------------------------------------------
// Watchdog 服务端（运行在 root LaunchDaemon 或测试任务内）
// ---------------------------------------------------------------------------

#[cfg(unix)]
struct WatchdogState {
    leases: HashMap<u64, (i32, u16)>,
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
pub async fn run_watchdog_daemon(
    socket_path: &Path,
    default_split_port: u16,
    allowed_uid: Option<u32>,
) -> Result<()> {
    install_termination_handlers();
    let applier = Arc::new(MacOsRouteApplier::default());
    serve_watchdog_with_applier(socket_path, default_split_port, allowed_uid, applier, None).await
}

#[cfg(unix)]
async fn reconcile_leases(
    state: &Arc<Mutex<WatchdogState>>,
    applier_lock: &Arc<Mutex<()>>,
    applier: &Arc<dyn RouteApplier>,
) {
    let _op = applier_lock.lock().await;
    let action = {
        let g = state.lock().await;
        if g.leases.is_empty() {
            if g.active_port.is_some() {
                Some(None)
            } else {
                None
            }
        } else {
            let next_port = g.leases.values().next().map(|(_, p)| *p);
            if next_port != g.active_port {
                Some(next_port)
            } else {
                None
            }
        }
    };
    if let Some(target_port) = action {
        let ap = Arc::clone(applier);
        let res = tokio::task::spawn_blocking(move || match target_port {
            Some(port) => ap.activate(port),
            None => ap.deactivate(),
        })
        .await;
        match res {
            Ok(Ok(())) => {
                let mut g = state.lock().await;
                g.active_port = target_port;
                match target_port {
                    Some(port) => watchdog_log(&format!("透明路由已对账切换至端口 {port}")),
                    None => watchdog_log("所有租约已释放，透明路由已清理"),
                }
            }
            Ok(Err(err)) => {
                watchdog_log(&format!("透明路由对账执行失败（target={target_port:?}）：{err}"));
                if target_port.is_none() {
                    let mut g = state.lock().await;
                    g.active_port = None;
                }
            }
            Err(err) => {
                watchdog_log(&format!("透明路由对账任务异常：{err}"));
            }
        }
    }
}

#[cfg(unix)]
pub async fn serve_watchdog_with_applier(
    socket_path: &Path,
    default_split_port: u16,
    allowed_uid: Option<u32>,
    applier: Arc<dyn RouteApplier>,
    external_shutdown: Option<Arc<Notify>>,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixListener;

    watchdog_log(&format!(
        "启动透明路由守护进程 ver={WATCHDOG_VERSION} proto={WATCHDOG_PROTO_VERSION} default_port={default_split_port} allowed_uid={allowed_uid:?}"
    ));

    // 启动不变式：先清空任何历史残留，确保默认系统网络干净。
    {
        let ap = Arc::clone(&applier);
        if let Ok(Err(err)) = tokio::task::spawn_blocking(move || ap.deactivate()).await {
            watchdog_log(&format!("启动清理历史路由残留失败：{err}"));
        }
    }

    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if socket_path.exists() {
        let _ = fs::remove_file(socket_path);
    }
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("监听 Watchdog socket 失败：{}", socket_path.display()))?;

    // 权限加固：若指定了安装用户 UID，则将 socket 属主设给该用户并限制为 `0600`（不再全局 `0666`）。
    if let Some(uid) = allowed_uid {
        let c_path = std::ffi::CString::new(socket_path.to_string_lossy().as_bytes())
            .context("socket 路径包含 NUL")?;
        unsafe {
            libc::chown(c_path.as_ptr(), uid, u32::MAX);
        }
        fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))?;
    } else {
        fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))?;
    }

    let state = Arc::new(Mutex::new(WatchdogState {
        leases: HashMap::new(),
        active_port: None,
    }));
    // 专用串行锁：串行化全部 activate / deactivate 系统调用，消除 ENABLE 与并发 DISABLE/巡检竞态。
    let applier_lock = Arc::new(Mutex::new(()));
    let next_id = Arc::new(AtomicU64::new(1));

    // 二次保险：1 秒巡检持有租约的内核真实客户端 PID 是否存活。
    let guard_state = Arc::clone(&state);
    let guard_lock = Arc::clone(&applier_lock);
    let guard_applier = Arc::clone(&applier);
    let guard_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let changed = {
                let mut g = guard_state.lock().await;
                let before = g.leases.len();
                g.leases.retain(|_, (pid, _)| is_pid_alive(*pid));
                g.leases.len() < before
            };
            if changed {
                watchdog_log("检测到租约持有进程已退出，触发路由清理对账");
                reconcile_leases(&guard_state, &guard_lock, &guard_applier).await;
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
                watchdog_log("收到终止信号，准备清理并退出");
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
                let Some((peer_pid, peer_uid)) = peer_credentials(&stream) else {
                    watchdog_log("拒绝无法获取对端凭据的 Unix Socket 连接");
                    continue;
                };
                if let Some(expected_uid) = allowed_uid
                    && peer_uid != expected_uid
                    && peer_uid != 0
                {
                    watchdog_log(&format!("拒绝非授权 UID={peer_uid}（期望 {expected_uid}）的连接"));
                    continue;
                }
                let st = Arc::clone(&state);
                let ap_lock = Arc::clone(&applier_lock);
                let ap = Arc::clone(&applier);
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    handle_watchdog_conn(stream, id, peer_pid, default_split_port, st, ap_lock, ap)
                        .await;
                });
            }
        }
    }

    guard_task.abort();
    signal_task.abort();
    {
        let _op = applier_lock.lock().await;
        let ap = Arc::clone(&applier);
        if let Ok(Err(err)) = tokio::task::spawn_blocking(move || ap.deactivate()).await {
            watchdog_log(&format!("退出清理透明路由失败：{err}"));
        }
    }
    let _ = fs::remove_file(socket_path);
    watchdog_log("透明路由守护进程已安全退出");
    Ok(())
}

#[cfg(unix)]
async fn handle_watchdog_conn(
    stream: tokio::net::UnixStream,
    lease_id: u64,
    kernel_peer_pid: i32,
    default_split_port: u16,
    state: Arc<Mutex<WatchdogState>>,
    applier_lock: Arc<Mutex<()>>,
    applier: Arc<dyn RouteApplier>,
) {
    const MAX_WATCHDOG_LINE_BYTES: u64 = 4096;
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let mut holding = false;

    loop {
        line.clear();
        let Ok(n) = (&mut reader)
            .take(MAX_WATCHDOG_LINE_BYTES)
            .read_line(&mut line)
            .await
        else {
            break;
        };
        if n == 0 {
            break;
        }
        if !line.ends_with('\n') && (n as u64) >= MAX_WATCHDOG_LINE_BYTES {
            let _ = write_half.write_all(b"ERR line_too_long\n").await;
            break;
        }
        let trimmed = line.trim();
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        let cmd = parts.first().copied().unwrap_or("");
        let reply = match cmd {
            "ENABLE" => {
                // 强制使用内核 LOCAL_PEERPID，绝不信任客户端文本协议自报的 PID。
                let port = parts
                    .get(2)
                    .or_else(|| parts.get(1))
                    .and_then(|s| s.parse::<u16>().ok())
                    .filter(|&p| p >= 1024)
                    .unwrap_or(default_split_port);
                let _op = applier_lock.lock().await;
                let need_apply = {
                    let g = state.lock().await;
                    g.active_port != Some(port)
                };
                let res = if need_apply {
                    let ap = Arc::clone(&applier);
                    tokio::task::spawn_blocking(move || ap.activate(port))
                        .await
                        .unwrap_or_else(|e| Err(anyhow!("watchdog 任务异常：{e}")))
                } else {
                    Ok(())
                };
                match res {
                    Ok(()) => {
                        let mut g = state.lock().await;
                        g.leases.insert(lease_id, (kernel_peer_pid, port));
                        g.active_port = Some(port);
                        holding = true;
                        watchdog_log(&format!(
                            "租约 #{lease_id} (pid={kernel_peer_pid}) 激活端口 {port}，当前租约数={}",
                            g.leases.len()
                        ));
                        format!("OK ACTIVE {port}\n")
                    }
                    Err(err) => {
                        watchdog_log(&format!(
                            "租约 #{lease_id} (pid={kernel_peer_pid}) 激活端口 {port} 失败：{err}"
                        ));
                        format!("ERR {err}\n")
                    }
                }
            }
            "DISABLE" => {
                {
                    let mut g = state.lock().await;
                    g.leases.remove(&lease_id);
                    holding = false;
                }
                reconcile_leases(&state, &applier_lock, &applier).await;
                "OK CLEAN\n".to_string()
            }
            "STATUS" => {
                let ap = Arc::clone(&applier);
                let lo0_skip = tokio::task::spawn_blocking(move || ap.is_pf_lo0_skipped())
                    .await
                    .unwrap_or(false);
                let g = state.lock().await;
                let active = usize::from(g.active_port.is_some());
                let port = g.active_port.unwrap_or(0);
                format!(
                    "OK ACTIVE={active} LEASES={} PORT={port} VER={WATCHDOG_VERSION} PROTO={WATCHDOG_PROTO_VERSION} LO0_SKIP={}\n",
                    g.leases.len(),
                    usize::from(lo0_skip),
                )
            }
            _ => "ERR unknown_command\n".to_string(),
        };
        if write_half.write_all(reply.as_bytes()).await.is_err() {
            break;
        }
    }

    // 关键不变式：连接断开（正常关闭、崩溃、kill -9）立即回收该租约并重新对账剩余租约。
    if holding {
        {
            let mut g = state.lock().await;
            g.leases.remove(&lease_id);
        }
        watchdog_log(&format!("租约 #{lease_id} (pid={kernel_peer_pid}) 连接断开，回收租约"));
        reconcile_leases(&state, &applier_lock, &applier).await;
    }
}

// ---------------------------------------------------------------------------
// 客户端租约句柄与版本探针（由 Codex++ 管理器持有）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WatchdogProbe {
    pub ready: bool,
    pub outdated: bool,
    pub proto_compatible: bool,
    pub pf_lo0_skipped: bool,
}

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
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut reply))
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
            let _ = tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut reply)).await;
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

pub(crate) fn parse_status_probe(line: &str) -> WatchdogProbe {
    if !line.starts_with("OK ") {
        return WatchdogProbe::default();
    }
    let expected_ver = format!("VER={WATCHDOG_VERSION}");
    let expected_proto = format!("PROTO={WATCHDOG_PROTO_VERSION}");
    let proto_compatible = line.split_whitespace().any(|tok| tok == expected_proto);
    let ver_matches = line.split_whitespace().any(|tok| tok == expected_ver);
    let pf_lo0_skipped = line.split_whitespace().any(|tok| tok == "LO0_SKIP=1");
    WatchdogProbe {
        ready: true,
        outdated: !ver_matches || !proto_compatible,
        proto_compatible,
        pf_lo0_skipped,
    }
}

#[cfg(unix)]
pub fn probe_watchdog(socket_path: &Path) -> WatchdogProbe {
    use std::io::{BufRead, BufReader as StdBufReader};
    use std::os::unix::net::UnixStream;
    let Ok(mut stream) = UnixStream::connect(socket_path) else {
        return WatchdogProbe::default();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    if stream.write_all(b"STATUS\n").is_err() {
        return WatchdogProbe::default();
    }
    let mut line = String::new();
    let mut reader = StdBufReader::new(stream);
    if reader.read_line(&mut line).is_err() {
        return WatchdogProbe::default();
    }
    parse_status_probe(&line)
}

#[cfg(not(unix))]
pub fn probe_watchdog(_socket_path: &Path) -> WatchdogProbe {
    WatchdogProbe::default()
}

pub fn watchdog_ready(socket_path: &Path) -> bool {
    probe_watchdog(socket_path).ready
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

/// 通过 macOS 原生管理员认证弹窗安装/升级按需透明路由 LaunchDaemon。
///
/// 全程在 root shell 内联生成 plist（消除用户目录临时文件 TOCTOU 风险），
/// 并将当前桌面用户的 UID 写入 LaunchDaemon 参数以将控制 Socket 权限收窄为 `0600`。
pub fn install_watchdog_interactive() -> std::result::Result<(), &'static str> {
    #[cfg(not(target_os = "macos"))]
    {
        Err("bridge_unsupported")
    }
    #[cfg(target_os = "macos")]
    {
        let exe = std::env::current_exe().map_err(|_| "route_install_failed")?;
        let exe_str = exe.to_str().ok_or("route_install_failed")?;
        let owner_uid = unsafe { libc::getuid() };
        let plist = render_launch_daemon_plist(super::bridge::DEFAULT_SPLIT_PORT, owner_uid);

        let script_body = format!(
            "set -e\n\
             /bin/mkdir -p '{WATCHDOG_DIR}'\n\
             if [ -f '{LAUNCH_DAEMON_PLIST}' ]; then /bin/launchctl bootout system '{LAUNCH_DAEMON_PLIST}' >/dev/null 2>&1 || true; fi\n\
             /bin/rm -f '{DEFAULT_SOCKET_PATH}'\n\
             /usr/bin/install -o root -g wheel -m 0755 {} '{WATCHDOG_BIN}'\n\
             /bin/cat <<'CODEX_PLUS_PLIST_EOF' > '{LAUNCH_DAEMON_PLIST}'\n\
{plist}\
CODEX_PLUS_PLIST_EOF\n\
             /usr/sbin/chown root:wheel '{LAUNCH_DAEMON_PLIST}'\n\
             /bin/chmod 0644 '{LAUNCH_DAEMON_PLIST}'\n\
             /bin/launchctl bootstrap system '{LAUNCH_DAEMON_PLIST}'\n\
             /bin/launchctl kickstart -k system/{LAUNCH_DAEMON_LABEL} >/dev/null 2>&1 || true\n",
            shell_quote(exe_str),
        );
        run_applescript_admin(&script_body, "route_install_failed")?;

        for _ in 0..20 {
            let probe = probe_watchdog(Path::new(DEFAULT_SOCKET_PATH));
            if probe.ready && !probe.outdated && probe.proto_compatible {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "skydive.watchdog.installed",
                    serde_json::json!({
                        "version": WATCHDOG_VERSION,
                        "proto": WATCHDOG_PROTO_VERSION,
                        "pfLo0Skipped": probe.pf_lo0_skipped,
                    }),
                );
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "skydive.watchdog.install_unavailable",
            serde_json::json!({ "version": WATCHDOG_VERSION }),
        );
        Err("route_watchdog_unavailable")
    }
}

/// 通过 macOS 原生管理员认证弹窗彻底卸载透明路由 LaunchDaemon，等待守护进程退出后归还 PF Token 并清理 `/etc/hosts`（保留 symlink）。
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
             for _ in 1 2 3 4 5 6 7 8 9 10; do\n\
               /usr/bin/pgrep -f '{WATCHDOG_BIN}' >/dev/null 2>&1 || break\n\
               /bin/sleep 0.1\n\
             done\n\
             /bin/rm -f '{LAUNCH_DAEMON_PLIST}' '{WATCHDOG_BIN}' '{DEFAULT_SOCKET_PATH}' '{WATCHDOG_LOG}'\n\
             /bin/rmdir '{WATCHDOG_DIR}' >/dev/null 2>&1 || true\n\
             /sbin/pfctl -a '{PF_ANCHOR}' -F nat >/dev/null 2>&1 || true\n\
             /sbin/pfctl -a '{PF_CHILD_ANCHOR}' -F nat >/dev/null 2>&1 || true\n\
             if [ -f '{PF_TOKEN_FILE}' ]; then\n\
               tok=$(/bin/cat '{PF_TOKEN_FILE}' 2>/dev/null | /usr/bin/tr -dc '0-9')\n\
               if [ -n \"$tok\" ]; then /sbin/pfctl -X \"$tok\" >/dev/null 2>&1 || true; fi\n\
               /bin/rm -f '{PF_TOKEN_FILE}'\n\
             fi\n\
             hosts_target=$(/usr/bin/python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' '{HOSTS_FILE_PATH}' 2>/dev/null || echo '{HOSTS_FILE_PATH}')\n\
             hosts_dir=$(/usr/bin/dirname \"$hosts_target\")\n\
             if /usr/bin/grep -qF '{HOSTS_TAG}' \"$hosts_target\" 2>/dev/null; then\n\
               tmp=$(/usr/bin/mktemp \"$hosts_dir/.hosts.codexplus.XXXXXX\")\n\
               /usr/bin/grep -vF '{HOSTS_TAG}' \"$hosts_target\" > \"$tmp\" || true\n\
               /bin/chmod 0644 \"$tmp\"\n\
               /bin/mv -f \"$tmp\" \"$hosts_target\"\n\
               /usr/bin/dscacheutil -flushcache >/dev/null 2>&1 || true\n\
               /usr/bin/killall -HUP mDNSResponder >/dev/null 2>&1 || true\n\
             fi\n"
        );
        let res = run_applescript_admin(&script_body, "route_uninstall_failed");
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "skydive.watchdog.uninstall",
            serde_json::json!({ "ok": res.is_ok(), "error": res.err() }),
        );
        res
    }
}

#[cfg(target_os = "macos")]
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(target_os = "macos")]
fn run_applescript_admin(
    shell_script: &str,
    default_err: &'static str,
) -> std::result::Result<(), &'static str> {
    if shell_script.contains('\0') || shell_script.contains('\r') {
        return Err(default_err);
    }
    let escaped = shell_script.replace('\\', r"\\").replace('"', r#"\""#);
    let apple_script = format!("do shell script \"{escaped}\" with administrator privileges");
    let out = Command::new("/usr/bin/osascript")
        .args(["-e", &apple_script])
        .output()
        .map_err(|_| default_err)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
        if stderr.contains("-128") || stderr.contains("user canceled") || stderr.contains("cancelled") {
            return Err("auth_cancelled");
        }
        return Err(default_err);
    }
    Ok(())
}

pub fn render_launch_daemon_plist(split_port: u16, owner_uid: u32) -> String {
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
    <string>{owner_uid}</string>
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
        assert_eq!(hosts_with_route_enabled(&enabled), enabled);
        let removed = hosts_with_route_removed(&enabled);
        assert!(!hosts_has_route_entry(&removed));
        assert_eq!(removed, original);
    }

    #[test]
    fn parses_pfctl_enable_token_from_stderr_as_well_as_stdout() {
        assert_eq!(
            parse_pf_enable_token("", "pf enabled\nToken : 12345678901234\n"),
            Some(12345678901234)
        );
        assert_eq!(
            parse_pf_enable_token("Token : 42\n", ""),
            Some(42)
        );
        assert_eq!(parse_pf_enable_token("pf enabled\n", ""), None);
    }

    #[test]
    fn detects_pf_lo0_skip_from_interfaces_and_pf_conf() {
        let skipped_inline = "en0\n\tCleared: Mon Dec 21\nlo0 (Skip)\n\tCleared: Mon Dec 21\n";
        assert!(parse_pf_lo0_skipped(skipped_inline));
        let skipped_body = "lo0\n\tCleared: Mon Dec 21\n\tFlags: (Skip)\n";
        assert!(parse_pf_lo0_skipped(skipped_body));
        let other_skipped = "en0 (Skip)\n\tCleared: Mon Dec 21\nlo0\n\tCleared: Mon Dec 21\n";
        assert!(!parse_pf_lo0_skipped(other_skipped));

        assert!(parse_pf_conf_skips_lo0("set skip on lo0\n"));
        assert!(parse_pf_conf_skips_lo0("set skip on { utun0, lo0 }\n"));
        assert!(!parse_pf_conf_skips_lo0("# set skip on lo0\nrdr-anchor \"com.apple/*\"\n"));
    }

    #[test]
    fn rejects_pf_lease_when_lo0_is_skipped() {
        struct SkipLo0Pf;
        impl Pf for SkipLo0Pf {
            fn run_output(&self, args: &[&str], _stdin: Option<&str>) -> Result<(String, String)> {
                if args == ["-s", "Interfaces", "-v"] {
                    return Ok(("lo0 (Skip)\n".to_string(), String::new()));
                }
                panic!("不应继续调用 pfctl {args:?}");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let err = PfLease::acquire(&SkipLo0Pf, 8443, dir.path().join("pf.token")).unwrap_err();
        assert!(is_lo0_skipped_error(&err));
    }

    #[test]
    fn parses_watchdog_status_probe_compatibility_and_lo0_skip() {
        let ok = format!(
            "OK ACTIVE=0 LEASES=0 PORT=0 VER={WATCHDOG_VERSION} PROTO={WATCHDOG_PROTO_VERSION} LO0_SKIP=0\n"
        );
        assert_eq!(
            parse_status_probe(&ok),
            WatchdogProbe {
                ready: true,
                outdated: false,
                proto_compatible: true,
                pf_lo0_skipped: false,
            }
        );
        let old_proto = format!("OK ACTIVE=0 LEASES=0 PORT=0 VER={WATCHDOG_VERSION} PROTO=2\n");
        let probed = parse_status_probe(&old_proto);
        assert!(probed.ready && probed.outdated && !probed.proto_compatible);
        let skipped = format!(
            "OK ACTIVE=0 LEASES=0 PORT=0 VER={WATCHDOG_VERSION} PROTO={WATCHDOG_PROTO_VERSION} LO0_SKIP=1\n"
        );
        assert!(parse_status_probe(&skipped).pf_lo0_skipped);
    }

    #[test]
    fn pf_rules_format_and_verification() {
        let text = pf_rules(8443);
        assert!(verify_pf_rules(&text, 8443).is_ok());
        assert!(verify_pf_rules(&text, 9443).is_err());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watchdog_lease_auto_cleans_on_drop_and_reconciles_multi_port_leases() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("watchdog.sock");
        let applier = Arc::new(FakeApplier::new());
        let shutdown = Arc::new(Notify::new());
        let server_sock = sock.clone();
        let server_applier = Arc::clone(&applier);
        let server_shutdown = Arc::clone(&shutdown);
        let uid = unsafe { libc::getuid() };

        let handle = tokio::spawn(async move {
            let _ = serve_watchdog_with_applier(
                &server_sock,
                8443,
                Some(uid),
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
        let probe = probe_watchdog(&sock);
        assert!(probe.ready && !probe.outdated);
        assert!(!applier.is_active(), "启动后默认系统路由必须干净");

        // 1. 租约 1 申请 8443
        let lease1 = RouteLeaseGuard::acquire(&sock, 8443).await.unwrap();
        assert_eq!(*applier.active_port.lock().unwrap(), Some(8443));

        // 2. 租约 2 申请 9443；租约 2 释放后应自动回切回租约 1 的 8443
        let lease2 = RouteLeaseGuard::acquire(&sock, 9443).await.unwrap();
        assert_eq!(*applier.active_port.lock().unwrap(), Some(9443));
        lease2.release().await;
        assert_eq!(*applier.active_port.lock().unwrap(), Some(8443));

        // 3. 模拟崩溃直接 drop 租约 1：内核 EOF 自动清空系统路由
        drop(lease1);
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

    #[test]
    fn write_hosts_atomic_uses_random_temp_file_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let hosts = dir.path().join("hosts");
        fs::write(&hosts, "127.0.0.1 localhost\n").unwrap();
        let applier = MacOsRouteApplier {
            hosts_path: hosts.clone(),
            token_path: dir.path().join("pf.token"),
            pf_lease: Arc::default(),
        };
        applier
            .write_hosts_atomic("127.0.0.1 localhost\n127.0.0.1 chatgpt.com # codex-plus-skydive-route\n")
            .unwrap();
        let updated = fs::read_to_string(&hosts).unwrap();
        assert!(updated.contains("chatgpt.com"));
        let leftover_tmps: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".hosts.codexplus.tmp.")
            })
            .collect();
        assert!(leftover_tmps.is_empty(), "不应遗留临时文件");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watchdog_rejects_oversized_command_line_without_oom() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("watchdog-limit.sock");
        let applier = Arc::new(FakeApplier::new());
        let shutdown = Arc::new(Notify::new());
        let server_sock = sock.clone();
        let server_applier = Arc::clone(&applier);
        let server_shutdown = Arc::clone(&shutdown);
        let uid = unsafe { libc::getuid() };

        let handle = tokio::spawn(async move {
            let _ = serve_watchdog_with_applier(
                &server_sock,
                8443,
                Some(uid),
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

        let mut client = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let oversized = vec![b'A'; 8192];
        client.write_all(&oversized).await.unwrap();
        let mut reply = String::new();
        let mut reader = BufReader::new(client);
        let n = reader.read_line(&mut reply).await.unwrap();
        assert!(n > 0);
        assert!(
            reply.starts_with("ERR line_too_long"),
            "超长命令行应返回 ERR line_too_long，实际: {reply}"
        );

        shutdown.notify_waiters();
        let _ = handle.await;
    }
}
