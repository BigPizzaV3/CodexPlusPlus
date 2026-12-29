//! Web 端 / 通用公网外出连接（Cloudflare Tunnel / OpenTunnel）。
//!
//! - 快速连接（Quick Tunnel）：免账号、免域名，自动拉起 `cloudflared` 暴露随机 `https://*.trycloudflare.com`；
//! - 固定域名（Named Tunnel）：用户粘贴 Cloudflare Tunnel Token 与自有域名，重启后地址不变。
//! - OpenTunnel：内置官方 Rust 客户端，首次明确开启时才创建身份，后续复用同一域名。
//! - 仅代理到独立的 `Scope::Tunnel` 回环端口（`127.0.0.1:57362`），不认本机主令牌，
//!   只认配对过的设备令牌，且严格校验 `Host` 与 `Origin`。
//! - 开启期间可选阻止系统闲置休眠（macOS `caffeinate -i -w <pid>`）。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use base64::Engine;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;

mod open_tunnel;

pub const DEFAULT_TUNNEL_PORT: u16 = 57362;
const STABLE_ONLINE_SECS: u64 = 60;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const CLOUDFLARED_RELEASE: &str = "2026.12.2";
const CLOUDFLARED_MAX_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;

fn default_mode() -> String {
    "quick".to_string()
}

fn default_keep_awake() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelConfig {
    #[serde(default)]
    pub enabled: bool,
    /// "quick"、"named" 或 "opentunnel"。
    #[serde(default = "default_mode")]
    pub mode: String,
    /// Named 模式的 Cloudflare Tunnel Token（对外状态绝不回显）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    /// Named 模式的固定公网地址（如 `https://codex.example.com`）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub public_url: String,
    /// 开启外出连接时阻止电脑闲置休眠。
    #[serde(default = "default_keep_awake")]
    pub keep_awake: bool,
}

impl Default for TunnelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: default_mode(),
            token: String::new(),
            public_url: String::new(),
            keep_awake: default_keep_awake(),
        }
    }
}

impl TunnelConfig {
    pub fn is_named(&self) -> bool {
        self.mode.eq_ignore_ascii_case("named")
    }

    pub fn is_opentunnel(&self) -> bool {
        self.mode.eq_ignore_ascii_case("opentunnel")
    }

    fn mode_name(&self) -> &'static str {
        if self.is_opentunnel() {
            "opentunnel"
        } else if self.is_named() {
            "named"
        } else {
            "quick"
        }
    }
}

#[derive(Debug, Clone, Default)]
struct RuntimeState {
    mode: &'static str,
    phase: &'static str,
    public_url: Option<String>,
    public_host: Option<String>,
    error: Option<String>,
    keep_awake_active: bool,
}

#[derive(Clone)]
pub struct State(Arc<Mutex<RuntimeState>>);

impl Default for State {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(RuntimeState {
            phase: "off",
            ..RuntimeState::default()
        })))
    }
}

impl State {
    pub(super) fn is_opentunnel(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).mode == "opentunnel"
    }

    pub fn allowed_host(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .public_host
            .clone()
    }

    pub fn public_url(&self) -> Option<String> {
        let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        (guard.phase == "online")
            .then(|| guard.public_url.clone())
            .flatten()
    }

    pub fn snapshot(&self, config: &TunnelConfig, local_port: Option<u16>) -> Value {
        let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let active = config.enabled && guard.mode == config.mode_name();
        let phase = if active { guard.phase } else { "off" };
        let public_url = if active {
            guard.public_url.clone()
        } else {
            None
        };
        let error = if active { guard.error.clone() } else { None };
        json!({
            "enabled": config.enabled,
            "mode": config.mode_name(),
            "hasToken": !config.token.is_empty(),
            "configuredUrl": config.public_url,
            "keepAwake": config.keep_awake,
            "keepAwakeActive": active && guard.keep_awake_active,
            "phase": phase,
            "online": config.enabled && phase == "online" && public_url.is_some(),
            "publicUrl": public_url,
            "localUrl": local_port.map(|p| format!("http://127.0.0.1:{p}")),
            "error": error,
        })
    }

    pub(super) fn set_off(&self) {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.phase = "off";
        guard.public_url = None;
        guard.public_host = None;
        guard.error = None;
        guard.keep_awake_active = false;
    }

    fn set_phase(&self, phase: &'static str, error: Option<String>) {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if guard.phase == "off" {
            return;
        }
        guard.phase = phase;
        guard.error = error;
        if phase != "online" {
            guard.public_url = None;
            guard.public_host = None;
        }
    }

    fn set_online(&self, url: String) {
        let host = host_from_https_url(&url);
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // watch 通知可能晚于同步关闭；丢弃旧桥接的最后一条「已连接」消息。
        if guard.phase == "off" {
            return;
        }
        guard.phase = "online";
        guard.public_url = Some(url);
        guard.public_host = host;
        guard.error = None;
    }

    fn set_keep_awake_active(&self, active: bool) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keep_awake_active = active;
    }

    pub async fn monitor(&self, mut changes: watch::Receiver<TunnelConfig>, local_port: u16) {
        loop {
            let config = changes.borrow_and_update().clone();
            if !config.enabled {
                self.set_off();
                if changes.changed().await.is_err() {
                    break;
                }
                continue;
            }
            {
                let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
                *guard = RuntimeState {
                    mode: config.mode_name(),
                    phase: "starting",
                    ..RuntimeState::default()
                };
            }
            let _awake = if config.keep_awake {
                let guard = KeepAwakeGuard::start();
                self.set_keep_awake_active(guard.is_active());
                Some(guard)
            } else {
                self.set_keep_awake_active(false);
                None
            };
            let changed = tokio::select! {
                biased;
                result = changes.changed() => Some(result),
                _ = self.run_loop(&config, local_port) => None,
            };
            drop(_awake);
            self.set_keep_awake_active(false);
            // 配置、证书或身份错误必须等用户处理，期间不占用防休眠资源。
            let result = match changed {
                Some(result) => result,
                None => changes.changed().await,
            };
            self.set_off();
            if result.is_err() {
                break;
            }
        }
        self.set_off();
    }

    async fn run_loop(&self, config: &TunnelConfig, local_port: u16) {
        if config.is_opentunnel() {
            return Box::pin(open_tunnel::run(self, local_port)).await;
        }
        let mut backoff_secs = 3u64;
        loop {
            let started_at = Instant::now();
            match self.run_once(config, local_port).await {
                Ok(()) => {
                    // 正常退出但开关仍开着：按短暂退避重连。
                    self.set_phase("starting", Some("Cloudflare 隧道已断开，正在重连…".into()));
                }
                Err(error) => {
                    let message = error.to_string();
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "remote_control.tunnel_error",
                        json!({ "mode": config.mode, "error": message }),
                    );
                    self.set_phase("error", Some(message));
                    // 配置错误（缺 Token / 域名无效）不死循环重试，等用户修改配置。
                    if config.is_named()
                        && (config.token.is_empty()
                            || normalize_public_url(&config.public_url).is_err())
                    {
                        return;
                    }
                }
            }
            if started_at.elapsed() >= Duration::from_secs(STABLE_ONLINE_SECS) {
                backoff_secs = 3;
            } else {
                backoff_secs = (backoff_secs * 2).min(30);
            }
            tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        }
    }

    async fn run_once(&self, config: &TunnelConfig, local_port: u16) -> anyhow::Result<()> {
        let named_url = if config.is_named() {
            ensure!(
                !config.token.trim().is_empty(),
                "固定域名模式缺少 Cloudflare Tunnel Token"
            );
            Some(normalize_public_url(&config.public_url)?)
        } else {
            None
        };

        let binary = ensure_binary(self).await?;
        self.set_phase("starting", None);

        let proxy = detect_tunnel_proxy();
        let mut cmd = Command::new(&binary);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("NO_AUTOUPDATE", "true");
        // 清理可能干扰 cloudflared 的外部隧道环境变量，避免继承到错误的 token。
        for key in [
            "TUNNEL_TOKEN",
            "TUNNEL_URL",
            "TUNNEL_ORIGIN_CERT",
            "TUNNEL_CRED_FILE",
        ] {
            cmd.env_remove(key);
        }
        if let Some(proxy_url) = &proxy {
            cmd.env("HTTPS_PROXY", proxy_url)
                .env("https_proxy", proxy_url)
                .env("HTTP_PROXY", proxy_url)
                .env("http_proxy", proxy_url)
                .env("NO_PROXY", "127.0.0.1,localhost,::1")
                .env("no_proxy", "127.0.0.1,localhost,::1");
        }

        cmd.arg("tunnel").arg("--no-autoupdate");
        if proxy.is_some() {
            // HTTP 代理不支持 UDP QUIC，显式切到 http2。
            cmd.arg("--protocol").arg("http2");
        }
        if config.is_named() {
            cmd.arg("run");
            cmd.env("TUNNEL_TOKEN", config.token.trim());
        } else {
            cmd.arg("--url")
                .arg(format!("http://127.0.0.1:{local_port}"));
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("无法启动 cloudflared（{}）", binary.display()))?;
        let stderr = child.stderr.take().context("无法读取 cloudflared 日志")?;
        let mut lines = BufReader::new(stderr).lines();
        let mut ready = false;
        let mut pending_quick_url: Option<String> = None;
        let mut registered = false;
        let mut last_error_line: Option<String> = None;
        let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;

        loop {
            let line = if ready {
                lines.next_line().await
            } else {
                match tokio::time::timeout_at(deadline, lines.next_line()).await {
                    Ok(res) => res,
                    Err(_) => {
                        let _ = child.kill().await;
                        bail!(
                            "Cloudflare 隧道启动超时{}",
                            last_error_line
                                .as_deref()
                                .map(|s| format!("：{s}"))
                                .unwrap_or_default()
                        );
                    }
                }
            };
            match line {
                Ok(Some(text)) => {
                    if !ready {
                        if is_registered_log(&text) {
                            registered = true;
                        }
                        if named_url.is_none() && pending_quick_url.is_none() {
                            if let Some(url) = extract_quick_url(&text) {
                                pending_quick_url = Some(url);
                            }
                        }
                        // 等到拿到公网地址且 Cloudflare 边缘连接已注册成功再标在线，避免刚扫就撞 530。
                        let ready_url = if registered {
                            named_url.clone().or_else(|| pending_quick_url.clone())
                        } else {
                            None
                        };
                        if let Some(url) = ready_url {
                            ready = true;
                            self.set_online(url.clone());
                            let _ = crate::diagnostic_log::append_diagnostic_log(
                                "remote_control.tunnel_online",
                                json!({ "mode": if named_url.is_some() { "named" } else { "quick" }, "url": url, "proxied": proxy.is_some() }),
                            );
                        }
                    }
                    if let Some(err) = classify_log_error(&text) {
                        last_error_line = Some(err.to_string());
                        if !ready && text.contains("Unauthorized") {
                            let _ = child.kill().await;
                            bail!("Cloudflare 拒绝了该 Tunnel Token，请检查是否有效或已轮换");
                        }
                    }
                }
                Ok(None) => break,
                Err(_) => break,
            }
        }

        let status = child.wait().await.ok();
        if !ready {
            if let Some(err) = last_error_line {
                bail!("Cloudflare 隧道启动失败：{err}");
            }
            bail!(
                "Cloudflare 隧道意外退出（退出码：{}）",
                status
                    .and_then(|s| s.code())
                    .map_or_else(|| "未知".to_string(), |c| c.to_string())
            );
        }
        Ok(())
    }
}

/// 阻止系统闲置休眠（macOS 用系统自带 `caffeinate -i -w <pid>`，进程退出自动释放）。
struct KeepAwakeGuard {
    #[cfg(target_os = "macos")]
    child: Option<std::process::Child>,
}

impl KeepAwakeGuard {
    fn start() -> Self {
        #[cfg(target_os = "macos")]
        {
            let pid = std::process::id().to_string();
            let child = std::process::Command::new("/usr/bin/caffeinate")
                .args(["-i", "-w", &pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .ok();
            Self { child }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self {}
        }
    }

    fn is_active(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.child.is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }
}

impl Drop for KeepAwakeGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// 从粘贴的原文中提取 Cloudflare Tunnel Token（支持裸 Token 或整条 `cloudflared service install <token>` 命令）。
pub fn extract_tunnel_token(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "请填写 Cloudflare Tunnel Token");
    for part in trimmed.split_whitespace() {
        let candidate = part
            .strip_prefix("--token=")
            .unwrap_or(part)
            .trim_matches(|c| matches!(c, '"' | '\'' | ';' | ','));
        if is_valid_cloudflare_token(candidate) {
            return Ok(candidate.to_string());
        }
    }
    bail!("未能识别有效的 Cloudflare Tunnel Token，请粘贴完整的安装命令或 Token")
}

fn is_valid_cloudflare_token(candidate: &str) -> bool {
    if candidate.len() < 32 || candidate.len() > 2048 {
        return false;
    }
    if !candidate
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'/' | b'='))
    {
        return false;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(candidate)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(candidate))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(candidate))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(candidate));
    let Ok(bytes) = decoded else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    value
        .get("t")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
        && value
            .get("s")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
}

/// 规范化固定域名模式的公网 HTTPS 地址（例如 `codex.example.com` → `https://codex.example.com`）。
pub fn normalize_public_url(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    ensure!(
        !trimmed.is_empty(),
        "请填写固定域名地址（例如 https://codex.example.com）"
    );
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let url = reqwest::Url::parse(&with_scheme).context("公网域名格式无效")?;
    ensure!(url.scheme() == "https", "公网域名必须使用 https://");
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "公网域名不能包含账号密码"
    );
    ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "公网域名不能包含查询参数或锚点"
    );
    ensure!(
        url.path().is_empty() || url.path() == "/",
        "请只填写域名根地址，不要带路径"
    );
    let host = url.host_str().context("缺少主机名")?.to_ascii_lowercase();
    ensure!(
        host.contains('.') && host != "localhost" && host.parse::<std::net::IpAddr>().is_err(),
        "请填写公网域名，不要填写 localhost 或 IP"
    );
    match url.port() {
        Some(port) if port != 443 => Ok(format!("https://{host}:{port}")),
        _ => Ok(format!("https://{host}")),
    }
}

pub fn host_from_https_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    match parsed.port() {
        Some(port) if port != 443 => Some(format!("{host}:{port}")),
        _ => Some(host),
    }
}

/// 从 `cloudflared` 日志行中提取 Quick Tunnel 的 `https://<subdomain>.trycloudflare.com` 地址。
pub fn extract_quick_url(line: &str) -> Option<String> {
    let mut search = line;
    while let Some(pos) = search.find("https://") {
        let rest = &search[pos..];
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '|' | '"' | '\'' | ')' | ']' | '>'))
            .unwrap_or(rest.len());
        let candidate = rest[..end].trim_end_matches(['/', '.', ',']);
        if let Ok(parsed) = reqwest::Url::parse(candidate) {
            if let Some(host) = parsed.host_str() {
                let lower = host.to_ascii_lowercase();
                if lower.ends_with(".trycloudflare.com")
                    && lower != "api.trycloudflare.com"
                    && lower.len() > ".trycloudflare.com".len()
                {
                    let sub = &lower[..lower.len() - ".trycloudflare.com".len()];
                    if !sub.is_empty()
                        && !sub.contains('.')
                        && sub
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    {
                        return Some(format!("https://{lower}"));
                    }
                }
            }
        }
        search = &rest[8..];
    }
    None
}

fn is_registered_log(line: &str) -> bool {
    line.contains("Registered tunnel connection") || line.contains("Connection registered")
}

fn classify_log_error(line: &str) -> Option<&'static str> {
    if line.contains("Unauthorized") || line.contains("invalid tunnel token") {
        Some("Tunnel Token 无效或已被撤销")
    } else if line.contains("Register tunnel error from server side") {
        Some("Cloudflare 服务端拒绝注册隧道")
    } else if line.contains("failed to request quick Tunnel") {
        Some("申请临时隧道地址失败，请检查网络或代理设置")
    } else if line.contains("Unable to establish connection")
        || line.contains("context deadline exceeded")
    {
        Some("无法连接到 Cloudflare 边缘节点，请检查网络或代理")
    } else {
        None
    }
}

/// 检查本机是否配置了到 Cloudflare 的系统代理或环境变量代理。
fn detect_tunnel_proxy() -> Option<String> {
    crate::proxy::detect_system_proxy_for_url("https://api.trycloudflare.com")
        .or_else(|| {
            std::env::var("HTTPS_PROXY")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .or_else(|| {
            std::env::var("https_proxy")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .or_else(|| {
            std::env::var("HTTP_PROXY")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .or_else(|| {
            std::env::var("http_proxy")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .or_else(|| {
            std::env::var("ALL_PROXY")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
}

pub fn managed_binary_path() -> PathBuf {
    let name = if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    super::state_path().with_file_name("bin").join(name)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < 1024 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_existing_binary() -> Option<PathBuf> {
    let managed = managed_binary_path();
    if is_executable_file(&managed) {
        return Some(managed);
    }
    let binary_name = if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(binary_name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    #[cfg(target_os = "macos")]
    for candidate in [
        "/opt/homebrew/bin/cloudflared",
        "/usr/local/bin/cloudflared",
    ] {
        let path = PathBuf::from(candidate);
        if is_executable_file(&path) {
            return Some(path);
        }
    }
    None
}

fn download_asset_info() -> anyhow::Result<(&'static str, bool, &'static str)> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok((
            "cloudflared-darwin-arm64.tgz",
            true,
            "9a01239dc2fbdb1af4b7ea7230db612069ae2e6a2ca4466ee70e18b04b7156e3",
        )),
        ("macos", "x86_64") => Ok((
            "cloudflared-darwin-amd64.tgz",
            true,
            "f64432dc7b116f78f70853900cc2bb2fd8bc2d9b38acd704b23dcdce2cacfa97",
        )),
        ("linux", "x86_64") => Ok((
            "cloudflared-linux-amd64",
            false,
            "758796d8fdea3c095a6899865e50a7a80b99d12d63a6e0e881ac14dcb1da51c2",
        )),
        ("linux", "aarch64") => Ok((
            "cloudflared-linux-arm64",
            false,
            "4dcab96c353485a9b7f3919c2762f2875560553469460c821a696b6f16e2d947",
        )),
        ("windows", "x86_64") => Ok((
            "cloudflared-windows-amd64.exe",
            false,
            "6957105acaf646bd45a85f651057bde93738a7124dc41d6324f8abfe530a7264",
        )),
        ("windows", "aarch64") => {
            bail!("Windows ARM64 暂无经过固定校验的 cloudflared 发布资产，请手动安装到 PATH")
        }
        (os, arch) => {
            bail!("当前平台（{os}/{arch}）暂不支持自动下载 cloudflared，请手动安装到 PATH")
        }
    }
}

async fn ensure_binary(state: &State) -> anyhow::Result<PathBuf> {
    if let Some(path) = find_existing_binary() {
        return Ok(path);
    }
    state.set_phase("downloading", None);
    let (asset, is_tgz, expected_sha256) = download_asset_info()?;
    let url = format!(
        "https://github.com/cloudflare/cloudflared/releases/download/{CLOUDFLARED_RELEASE}/{asset}"
    );
    let client = crate::http_client::proxied_client_for_url_with_timeouts(
        "CodexPlusPlus-Tunnel",
        &url,
        Duration::from_secs(20),
        DOWNLOAD_TIMEOUT,
    )?;
    let response = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("下载 cloudflared 失败（请检查网络或代理）：{url}"))?;
    ensure!(
        response.status().is_success(),
        "下载 cloudflared 失败：HTTP {}",
        response.status().as_u16()
    );
    if let Some(length) = response.content_length() {
        ensure!(
            length <= CLOUDFLARED_MAX_DOWNLOAD_BYTES as u64,
            "cloudflared 下载内容超过大小上限"
        );
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    let mut hasher = Sha256::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("读取 cloudflared 下载内容失败")?;
        ensure!(
            bytes.len().saturating_add(chunk.len()) <= CLOUDFLARED_MAX_DOWNLOAD_BYTES,
            "cloudflared 下载内容超过大小上限"
        );
        hasher.update(&chunk);
        bytes.extend_from_slice(&chunk);
    }
    ensure!(bytes.len() > 1024 * 1024, "下载到的 cloudflared 文件不完整");
    let actual_sha256 = format!("{:x}", hasher.finalize());
    ensure!(
        actual_sha256.eq_ignore_ascii_case(expected_sha256),
        "cloudflared 校验失败，拒绝执行下载内容"
    );

    let target = managed_binary_path();
    let bin_dir = target.parent().context("无效的二进制缓存目录")?;
    std::fs::create_dir_all(bin_dir)?;
    let staging = bin_dir.join(format!(".cloudflared-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&staging)?;

    let extracted = if is_tgz {
        let archive = staging.join(asset);
        std::fs::write(&archive, &bytes)?;
        let output = Command::new("/usr/bin/tar")
            .args(["-xzf"])
            .arg(&archive)
            .arg("-C")
            .arg(&staging)
            .arg("cloudflared")
            .output()
            .await
            .context("解压 cloudflared 压缩包失败")?;
        ensure!(
            output.status.success(),
            "解压 cloudflared 失败：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        staging.join("cloudflared")
    } else {
        let bin = staging.join(if cfg!(windows) {
            "cloudflared.exe"
        } else {
            "cloudflared"
        });
        std::fs::write(&bin, &bytes)?;
        bin
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&extracted, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("/usr/bin/xattr")
            .args(["-d", "com.apple.quarantine"])
            .arg(&extracted)
            .output();
    }

    if let Err(err) = std::fs::rename(&extracted, &target) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(err).context("保存 cloudflared 可执行文件失败");
    }
    let _ = std::fs::remove_dir_all(&staging);
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_control::{self as remote, devices, server, service};
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Notify;
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

    const TUNNEL_HOST: &str = "codex.native-contract.opentunnel.xyz";

    /// 进程内模拟桌面端状态，用于在不碰真实 Codex 会话的情况下走通新版桌面远程协议。
    struct MockDesktopState {
        thread_id: String,
        agent_text: String,
        sent_texts: Vec<String>,
        extra_turns: Vec<Value>,
        version: u64,
    }

    impl MockDesktopState {
        fn new(thread_id: String) -> Self {
            Self {
                thread_id,
                agent_text: "初始回复".into(),
                sent_texts: Vec::new(),
                extra_turns: Vec::new(),
                version: 1,
            }
        }

        fn earlier_cursor(&self) -> String {
            json!({
                "threadId": self.thread_id,
                "before": "turn-1",
                "token": "page-1",
            })
            .to_string()
        }

        fn current_view(&self) -> Value {
            let mut turns = vec![
                json!({
                    "turnId": "turn-1",
                    "status": "completed",
                    "error": null,
                    "turnStartedAtMs": 1_700_000_010_000i64,
                    "items": [
                        { "type": "userMessage", "id": "u-1", "content": [{ "type": "text", "text": "历史问题" }] },
                        { "type": "agentMessage", "id": "a-1", "text": "历史回答" },
                    ],
                }),
                json!({
                    "turnId": "turn-2",
                    "status": "inProgress",
                    "error": null,
                    "turnStartedAtMs": 1_700_000_020_000i64,
                    "items": [
                        { "type": "userMessage", "id": "u-2", "content": [{ "type": "text", "text": "继续分析" }] },
                        { "type": "agentMessage", "id": "a-2", "text": self.agent_text },
                    ],
                }),
            ];
            turns.extend(self.extra_turns.clone());
            json!({
                "threadId": self.thread_id,
                "title": "契约测试会话",
                "cwd": "/tmp/mock-workspace",
                "latestModel": "gpt-5.4",
                "latestReasoningEffort": "medium",
                "latestThreadSettings": {
                    "model": "gpt-5.4",
                    "effort": "medium",
                    "activePermissionProfile": { "id": ":workspace", "extends": null },
                    "approvalPolicy": "on-request",
                    "approvalsReviewer": "user",
                },
                "latestCollaborationMode": { "mode": "default" },
                "threadRuntimeStatus": { "type": "active" },
                "requests": [],
                "readState": { "revision": format!("rev-{}", self.version), "firstUnread": null },
                "earlierCursor": self.earlier_cursor(),
                "truncatedTurns": 1,
                "tailOnly": false,
                "idleStamp": format!("stamp-{}", self.version),
                "turns": turns,
            })
        }
    }

    /// 解析 `native.rs` 生成的 `await call("action", JSON.parse("..."))` 表达式。
    fn parse_native_call(expression: &str) -> (String, Value) {
        let after_call = expression.split_once("await call(").expect("call(").1;
        let (action_lit, rest) = after_call.split_once(", JSON.parse(").expect("JSON.parse(");
        let action: String = serde_json::from_str(action_lit.trim()).expect("action literal");
        let payload_lit = rest.split_once(")));").expect(")));").0;
        let payload_json: String =
            serde_json::from_str(payload_lit.trim()).expect("payload literal");
        let params: Value = serde_json::from_str(&payload_json).expect("params json");
        (action, params)
    }

    async fn serve_mock_cdp(
        listener: TcpListener,
        cdp_port: u16,
        state: Arc<Mutex<MockDesktopState>>,
        notify: Arc<Notify>,
    ) {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let state = state.clone();
            let notify = notify.clone();
            tokio::spawn(async move {
                let mut peek = [0u8; 64];
                let Ok(n) = stream.peek(&mut peek).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let head = String::from_utf8_lossy(&peek[..n]);
                if head.starts_with("GET /json") {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let body = json!([{
                        "id": "mock-page",
                        "type": "page",
                        "title": "Codex",
                        "url": "app://-/index.html",
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{cdp_port}/devtools/page/mock"),
                    }])
                    .to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                    return;
                }
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let Ok(cmd) = serde_json::from_str::<Value>(&text) else {
                        break;
                    };
                    let id = cmd["id"].as_u64().unwrap_or(1);
                    let expr = cmd
                        .pointer("/params/expression")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let (action, params) = parse_native_call(expr);
                    let value = match action.as_str() {
                        "list" => {
                            let guard = state.lock().unwrap();
                            json!({
                                "data": [{
                                    "id": guard.thread_id,
                                    "name": "契约测试会话",
                                    "preview": "历史问题",
                                    "cwd": "/tmp/mock-workspace",
                                    "model": "gpt-5.4",
                                    "updatedAt": 1_700_000_020i64,
                                    "status": { "type": "active" },
                                }],
                                "nextCursor": null,
                                "readStates": {},
                            })
                        }
                        "view" => {
                            if params.get("before").and_then(Value::as_str).is_some() {
                                let guard = state.lock().unwrap();
                                assert_eq!(params["before"], "turn-1");
                                let cursor_str = params["cursor"].as_str().expect("earlier cursor");
                                let bound: Value =
                                    serde_json::from_str(cursor_str).expect("cursor json");
                                assert_eq!(bound["threadId"], guard.thread_id);
                                assert_eq!(bound["before"], "turn-1");
                                json!({
                                    "truncatedTurns": 0,
                                    "earlierCursor": null,
                                    "turns": [{
                                        "turnId": "turn-0",
                                        "status": "completed",
                                        "turnStartedAtMs": 1_700_000_000_000i64,
                                        "items": [
                                            { "type": "userMessage", "id": "u-0", "content": [{ "type": "text", "text": "更早的问题" }] },
                                            { "type": "agentMessage", "id": "a-0", "text": "更早的回答" },
                                        ],
                                    }],
                                })
                            } else if params.get("wait").and_then(Value::as_bool) == Some(true) {
                                let last_stamp = params
                                    .get("idleStamp")
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                                loop {
                                    let notified = notify.notified();
                                    {
                                        let guard = state.lock().unwrap();
                                        let cur = format!("stamp-{}", guard.version);
                                        if last_stamp.as_deref() != Some(cur.as_str()) {
                                            break guard.current_view();
                                        }
                                    }
                                    if tokio::time::timeout(Duration::from_millis(200), notified)
                                        .await
                                        .is_err()
                                    {
                                        break json!({ "unchanged": true });
                                    }
                                }
                            } else {
                                state.lock().unwrap().current_view()
                            }
                        }
                        "send" => {
                            let text = params
                                .pointer("/input/0/text")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let mut guard = state.lock().unwrap();
                            guard.sent_texts.push(text.clone());
                            guard.version += 1;
                            guard.extra_turns.push(json!({
                                "turnId": "turn-3",
                                "status": "inProgress",
                                "turnStartedAtMs": 1_700_000_030_000i64,
                                "items": [
                                    { "type": "userMessage", "id": "u-3", "content": [{ "type": "text", "text": text }] },
                                ],
                            }));
                            drop(guard);
                            notify.notify_waiters();
                            json!({ "kind": "start", "result": { "turn": { "id": "turn-3" } } })
                        }
                        other => panic!("unexpected native desktop action: {other}"),
                    };
                    let envelope = json!({ "value": value }).to_string();
                    let reply = json!({
                        "id": id,
                        "result": { "result": { "type": "string", "value": envelope } }
                    });
                    if ws.send(Message::text(reply.to_string())).await.is_err() {
                        break;
                    }
                }
            });
        }
    }

    async fn http_exchange(
        port: u16,
        method: &str,
        target: &str,
        host: &str,
        origin: Option<&str>,
        bearer: Option<&str>,
        body: Option<&Value>,
    ) -> (u16, Value) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let bytes = body
            .map(|v| serde_json::to_vec(v).unwrap())
            .unwrap_or_default();
        let mut raw = format!("{method} {target} HTTP/1.1\r\nHost: {host}\r\n");
        if let Some(origin) = origin {
            raw.push_str(&format!("Origin: {origin}\r\n"));
        }
        if let Some(token) = bearer {
            raw.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if body.is_some() {
            raw.push_str("Content-Type: application/json\r\n");
            raw.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
        }
        raw.push_str("Connection: close\r\n\r\n");
        let mut wire = raw.into_bytes();
        wire.extend_from_slice(&bytes);
        let _ = stream.write_all(&wire).await;
        let mut response = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).await.expect("read http headers");
            assert!(n > 0, "unexpected EOF before HTTP headers");
            response.extend_from_slice(&chunk[..n]);
            if let Some(pos) = response.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
        };
        let head = String::from_utf8(response[..header_end].to_vec()).unwrap();
        let content_length: usize = head
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())
                    .flatten()
            })
            .expect("response Content-Length");
        let body_start = header_end + 4;
        while response.len() - body_start < content_length {
            let n = stream.read(&mut chunk).await.expect("read http body");
            assert!(n > 0, "unexpected EOF before Content-Length");
            response.extend_from_slice(&chunk[..n]);
        }
        let payload =
            String::from_utf8(response[body_start..body_start + content_length].to_vec()).unwrap();
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let json: Value =
            serde_json::from_str(&payload).unwrap_or_else(|_| json!({ "raw": payload }));
        (status, json)
    }

    async fn connect_native_ws(
        port: u16,
        path_and_query: &str,
        host: &str,
        bearer: &str,
    ) -> tokio_tungstenite::WebSocketStream<TcpStream> {
        let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut request = format!("ws://{host}{path_and_query}")
            .into_client_request()
            .unwrap();
        // 原生客户端不带 Origin，仅携带 Host 与 Authorization: Bearer。
        request.headers_mut().remove("Origin");
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {bearer}").parse().unwrap());
        let (ws, response) = tokio_tungstenite::client_async(request, stream)
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 101);
        ws
    }

    fn url_encode_query_value(input: &str) -> String {
        let mut out = String::with_capacity(input.len() * 2);
        for byte in input.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                out.push(byte as char);
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
        out
    }

    /// 契约测试：模拟原生第三方客户端（不带 Origin、仅使用设备令牌）经公网隧道作用域（Scope::Tunnel）
    /// 走完：配对 → 列会话 → 读历史与分页 → WebSocket 订阅与断线游标续传 → 发送 → 撤销后实时断开并被拒，
    /// 同时验证 Host 不符、跨域 Origin、本机主令牌均被拒绝。
    #[test]
    fn native_client_contract_over_tunnel_scope() {
        let _serial = super::super::tests::HOSTS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        remote::set_state_path_for_tests(Some(tmp.path().join("remote-control.json")));
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                remote::set_state_path_for_tests(None);
            }
        }
        let _restore = Restore;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let thread_id = uuid::Uuid::new_v4().to_string();
            let desktop_state = Arc::new(Mutex::new(MockDesktopState::new(thread_id.clone())));
            let desktop_notify = Arc::new(Notify::new());

            // 1. 启动回环模拟桌面 CDP（不碰真实 Codex 会话）。
            let cdp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let cdp_port = cdp_listener.local_addr().unwrap().port();
            let cdp_task = tokio::spawn(serve_mock_cdp(
                cdp_listener,
                cdp_port,
                desktop_state.clone(),
                desktop_notify.clone(),
            ));

            // 2. 启动 Scope::Tunnel 服务端，模拟已在线的 OpenTunnel 公网入口。
            let tunnel_state = State::default();
            {
                let mut guard = tunnel_state.0.lock().unwrap();
                guard.mode = "opentunnel";
                guard.phase = "starting";
            }
            tunnel_state.set_online(format!("https://{TUNNEL_HOST}"));
            let master_token = remote::generate_token();

            let tunnel_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let tunnel_port = tunnel_listener.local_addr().unwrap().port();
            let service = service::RemoteService::new(service::ServiceConfig {
                codex_home: tmp.path().to_path_buf(),
                app_dir: None,
                debug_port: Some(cdp_port),
            });
            let context = Arc::new(server::ServerContext {
                service,
                token: master_token.clone(),
                port: tunnel_port,
                scope: server::Scope::Tunnel,
                tunnel: Some(tunnel_state),
            });
            let server_task = tokio::spawn(server::serve(tunnel_listener, context));

            // 3. 安全边界负向验证：Host 不符 / 跨域 Origin / 本机主令牌均被拒绝。
            let (status, _) = http_exchange(
                tunnel_port,
                "GET",
                "/api/me",
                "evil.example.com",
                None,
                None,
                None,
            )
            .await;
            assert_eq!(status, 421, "Host 不符必须返回 421");

            let (status, _) = http_exchange(
                tunnel_port,
                "GET",
                "/api/me",
                TUNNEL_HOST,
                Some("https://evil.example.com"),
                None,
                None,
            )
            .await;
            assert_eq!(status, 403, "跨域 Origin 必须返回 403");

            let (status, _) = http_exchange(
                tunnel_port,
                "GET",
                "/api/me",
                TUNNEL_HOST,
                None,
                Some(&master_token),
                None,
            )
            .await;
            assert_eq!(status, 401, "公网隧道入口绝不能接受本机主令牌");

            // 4. 配对（不带 Origin，领回设备令牌与角色）。
            let pairing = devices::start_pairing(devices::Role::Message);
            let (status, paired) = http_exchange(
                tunnel_port,
                "POST",
                "/api/pair",
                TUNNEL_HOST,
                None,
                None,
                Some(&json!({ "code": pairing.code, "name": "NativeClient" })),
            )
            .await;
            assert_eq!(status, 200, "原生客户端无 Origin 配对必须成功：{paired}");
            assert_eq!(paired["ok"], true);
            let device_token = paired["data"]["token"].as_str().unwrap().to_string();
            let device_id = paired["data"]["device"]["id"].as_str().unwrap().to_string();
            assert_eq!(device_token.len(), 64);
            assert_eq!(paired["data"]["device"]["role"], "message");

            // 核对 /api/me 与角色越权拦截（message 设备不能改设置）。
            let (status, me) = http_exchange(
                tunnel_port,
                "GET",
                "/api/me",
                TUNNEL_HOST,
                None,
                Some(&device_token),
                None,
            )
            .await;
            assert_eq!(status, 200);
            assert_eq!(me["data"]["kind"], "device");
            assert_eq!(me["data"]["role"], "message");
            assert_eq!(me["data"]["connection"], "opentunnel");

            let (status, _) = http_exchange(
                tunnel_port,
                "POST",
                &format!("/api/threads/{thread_id}/settings"),
                TUNNEL_HOST,
                None,
                Some(&device_token),
                Some(&json!({ "permissionMode": "full-access" })),
            )
            .await;
            assert_eq!(status, 403, "message 角色不能调用需要 full 权限的设置接口");

            // 5. 列会话（不带 Origin）。
            let (status, threads) = http_exchange(
                tunnel_port,
                "GET",
                "/api/threads",
                TUNNEL_HOST,
                None,
                Some(&device_token),
                None,
            )
            .await;
            assert_eq!(status, 200, "列会话失败：{threads}");
            assert_eq!(threads["data"]["threads"][0]["id"], thread_id);
            assert_eq!(threads["data"]["threads"][0]["status"], "active");

            // 6. 读历史与分页拉取更早历史（不带 Origin）。
            let (status, view_resp) = http_exchange(
                tunnel_port,
                "GET",
                &format!("/api/threads/{thread_id}?sync=1"),
                TUNNEL_HOST,
                None,
                Some(&device_token),
                None,
            )
            .await;
            assert_eq!(status, 200, "读会话视图失败：{view_resp}");
            let view = &view_resp["data"];
            assert_eq!(view["live"], true);
            assert_eq!(view["turns"].as_array().unwrap().len(), 2);
            assert_eq!(view["truncatedTurns"], 1);
            let prefix = view["prefix"].as_str().unwrap().to_string();
            assert!(!prefix.is_empty(), "sync=1 且多轮在线会话应返回 prefix");
            let earlier_cursor = view["earlierCursor"].as_str().unwrap().to_string();

            let (status, earlier_resp) = http_exchange(
                tunnel_port,
                "GET",
                &format!(
                    "/api/threads/{thread_id}/earlier?before=turn-1&cursor={}",
                    url_encode_query_value(&earlier_cursor)
                ),
                TUNNEL_HOST,
                None,
                Some(&device_token),
                None,
            )
            .await;
            assert_eq!(status, 200, "分页读更早历史失败：{earlier_resp}");
            assert_eq!(earlier_resp["data"]["turns"][0]["turnId"], "turn-0");
            assert_eq!(earlier_resp["data"]["truncatedTurns"], 0);

            // 7. WebSocket 订阅（不带 Origin，走 Authorization: Bearer）→ 首帧 delta + ack + ping/pong → 断线游标续传。
            let mut ws1 = connect_native_ws(
                tunnel_port,
                &format!("/api/threads/{thread_id}/stream?sync=1&have={prefix}&resume=1"),
                TUNNEL_HOST,
                &device_token,
            )
            .await;
            let frame1_text = tokio::time::timeout(Duration::from_secs(5), ws1.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap();
            let frame1: Value = serde_json::from_str(&frame1_text).unwrap();
            assert_eq!(
                frame1["type"], "delta",
                "携带匹配 prefix 应直接收到增量帧：{frame1}"
            );
            assert_eq!(frame1["base"], 0);
            assert_eq!(frame1["seq"], 1);
            assert_eq!(frame1["keep"], 1);
            let resume_cursor = frame1["cursor"]
                .as_str()
                .expect("resumable cursor")
                .to_string();

            ws1.send(Message::text(r#"{"ack":1}"#)).await.unwrap();
            ws1.send(Message::text("ping")).await.unwrap();
            let pong_text = tokio::time::timeout(Duration::from_secs(5), ws1.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&pong_text).unwrap()["type"],
                "pong"
            );
            let _ = ws1.close(None).await;

            // 断网期间桌面端流式追加文本，随后原生客户端带 have + resume + lastSeq 重连。
            {
                let mut guard = desktop_state.lock().unwrap();
                guard.agent_text.push_str(" + 断线续传增量");
                guard.version += 1;
            }
            desktop_notify.notify_waiters();

            let mut ws2 = connect_native_ws(
                tunnel_port,
                &format!(
                    "/api/threads/{thread_id}/stream?sync=1&have={prefix}&resume={}&lastSeq=1",
                    url_encode_query_value(&resume_cursor)
                ),
                TUNNEL_HOST,
                &device_token,
            )
            .await;
            let frame2_text = tokio::time::timeout(Duration::from_secs(5), ws2.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap();
            let frame2: Value = serde_json::from_str(&frame2_text).unwrap();
            assert_eq!(frame2["type"], "delta", "游标续传应命中 delta：{frame2}");
            assert_eq!(frame2["base"], 1);
            assert_eq!(frame2["seq"], 2);
            assert_eq!(frame2["keep"], 1);
            assert_eq!(
                frame2["append"],
                json!({ "index": 1, "text": " + 断线续传增量" })
            );
            assert_eq!(frame2["turns"], json!([]));
            ws2.send(Message::text(r#"{"ack":2}"#)).await.unwrap();

            // 8. 发送消息（不带 Origin），并确认实时订阅收到新轮次推送。
            let (status, send_resp) = http_exchange(
                tunnel_port,
                "POST",
                &format!("/api/threads/{thread_id}/messages"),
                TUNNEL_HOST,
                None,
                Some(&device_token),
                Some(&json!({ "text": "外出测试消息" })),
            )
            .await;
            assert_eq!(status, 200, "发送消息失败：{send_resp}");
            assert_eq!(send_resp["data"]["kind"], "start");
            assert_eq!(
                desktop_state.lock().unwrap().sent_texts,
                vec!["外出测试消息"]
            );

            let frame3_text = tokio::time::timeout(Duration::from_secs(5), ws2.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap();
            let frame3: Value = serde_json::from_str(&frame3_text).unwrap();
            assert_eq!(frame3["type"], "delta");
            assert_eq!(frame3["seq"], 3);
            assert_eq!(frame3["turns"][0]["turnId"], "turn-3");
            assert_eq!(frame3["turns"][0]["items"][0]["text"], "外出测试消息");
            ws2.send(Message::text(r#"{"ack":3}"#)).await.unwrap();

            // 9. 撤销设备后：在线 WebSocket 收到 revoked 帧并断开，后续 HTTP 请求返回 401。
            devices::revoke(&device_id).unwrap();
            let revoked_text = tokio::time::timeout(Duration::from_secs(6), ws2.next())
                .await
                .expect("撤销后 6 秒内应收到 revoked 帧")
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap();
            let revoked: Value = serde_json::from_str(&revoked_text).unwrap();
            assert_eq!(revoked["type"], "revoked");

            let (status, _) = http_exchange(
                tunnel_port,
                "GET",
                "/api/me",
                TUNNEL_HOST,
                None,
                Some(&device_token),
                None,
            )
            .await;
            assert_eq!(status, 401, "撤销后 /api/me 必须返回 401");
            let (status, _) = http_exchange(
                tunnel_port,
                "GET",
                "/api/threads",
                TUNNEL_HOST,
                None,
                Some(&device_token),
                None,
            )
            .await;
            assert_eq!(status, 401, "撤销后 /api/threads 必须返回 401");

            server_task.abort();
            cdp_task.abort();
        });
    }
}
