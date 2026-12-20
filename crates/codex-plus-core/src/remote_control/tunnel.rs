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
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;

mod open_tunnel;

pub const DEFAULT_TUNNEL_PORT: u16 = 57362;
const STABLE_ONLINE_SECS: u64 = 60;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);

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
        self.0.lock().unwrap_or_else(|e| e.into_inner()).public_host.clone()
    }

    pub fn public_url(&self) -> Option<String> {
        let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        (guard.phase == "online").then(|| guard.public_url.clone()).flatten()
    }

    pub fn snapshot(&self, config: &TunnelConfig, local_port: Option<u16>) -> Value {
        let guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let active = config.enabled && guard.mode == config.mode_name();
        let phase = if active { guard.phase } else { "off" };
        let public_url = if active { guard.public_url.clone() } else { None };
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
        self.0.lock().unwrap_or_else(|e| e.into_inner()).keep_awake_active = active;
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
                *guard = RuntimeState { mode: config.mode_name(), phase: "starting", ..RuntimeState::default() };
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
                    if config.is_named() && (config.token.is_empty() || normalize_public_url(&config.public_url).is_err()) {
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
            ensure!(!config.token.trim().is_empty(), "固定域名模式缺少 Cloudflare Tunnel Token");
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
        for key in ["TUNNEL_TOKEN", "TUNNEL_URL", "TUNNEL_ORIGIN_CERT", "TUNNEL_CRED_FILE"] {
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
            cmd.arg("--url").arg(format!("http://127.0.0.1:{local_port}"));
        }

        let mut child = cmd.spawn().with_context(|| format!("无法启动 cloudflared（{}）", binary.display()))?;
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
                status.and_then(|s| s.code()).map_or_else(|| "未知".to_string(), |c| c.to_string())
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
    if !candidate.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'/' | b'=')) {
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
    value.get("t").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        && value.get("s").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
}

/// 规范化固定域名模式的公网 HTTPS 地址（例如 `codex.example.com` → `https://codex.example.com`）。
pub fn normalize_public_url(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    ensure!(!trimmed.is_empty(), "请填写固定域名地址（例如 https://codex.example.com）");
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let url = reqwest::Url::parse(&with_scheme).context("公网域名格式无效")?;
    ensure!(url.scheme() == "https", "公网域名必须使用 https://");
    ensure!(url.username().is_empty() && url.password().is_none(), "公网域名不能包含账号密码");
    ensure!(url.query().is_none() && url.fragment().is_none(), "公网域名不能包含查询参数或锚点");
    ensure!(url.path().is_empty() || url.path() == "/", "请只填写域名根地址，不要带路径");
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
                if lower.ends_with(".trycloudflare.com") && lower != "api.trycloudflare.com" && lower.len() > ".trycloudflare.com".len() {
                    let sub = &lower[..lower.len() - ".trycloudflare.com".len()];
                    if !sub.is_empty() && !sub.contains('.') && sub.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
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
    } else if line.contains("Unable to establish connection") || line.contains("context deadline exceeded") {
        Some("无法连接到 Cloudflare 边缘节点，请检查网络或代理")
    } else {
        None
    }
}

/// 检查本机是否配置了到 Cloudflare 的系统代理或环境变量代理。
fn detect_tunnel_proxy() -> Option<String> {
    crate::proxy::detect_system_proxy_for_url("https://api.trycloudflare.com")
        .or_else(|| std::env::var("HTTPS_PROXY").ok().filter(|v| !v.trim().is_empty()))
        .or_else(|| std::env::var("https_proxy").ok().filter(|v| !v.trim().is_empty()))
        .or_else(|| std::env::var("HTTP_PROXY").ok().filter(|v| !v.trim().is_empty()))
        .or_else(|| std::env::var("http_proxy").ok().filter(|v| !v.trim().is_empty()))
        .or_else(|| std::env::var("ALL_PROXY").ok().filter(|v| !v.trim().is_empty()))
}

pub fn managed_binary_path() -> PathBuf {
    let name = if cfg!(windows) { "cloudflared.exe" } else { "cloudflared" };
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
    let binary_name = if cfg!(windows) { "cloudflared.exe" } else { "cloudflared" };
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(binary_name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    #[cfg(target_os = "macos")]
    for candidate in ["/opt/homebrew/bin/cloudflared", "/usr/local/bin/cloudflared"] {
        let path = PathBuf::from(candidate);
        if is_executable_file(&path) {
            return Some(path);
        }
    }
    None
}

fn download_asset_info() -> anyhow::Result<(&'static str, bool)> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok(("cloudflared-darwin-arm64.tgz", true)),
        ("macos", "x86_64") => Ok(("cloudflared-darwin-amd64.tgz", true)),
        ("linux", "x86_64") => Ok(("cloudflared-linux-amd64", false)),
        ("linux", "aarch64") => Ok(("cloudflared-linux-arm64", false)),
        ("windows", "x86_64") => Ok(("cloudflared-windows-amd64.exe", false)),
        ("windows", "aarch64") => Ok(("cloudflared-windows-arm64.exe", false)),
        (os, arch) => bail!("当前平台（{os}/{arch}）暂不支持自动下载 cloudflared，请手动安装到 PATH"),
    }
}

async fn ensure_binary(state: &State) -> anyhow::Result<PathBuf> {
    if let Some(path) = find_existing_binary() {
        return Ok(path);
    }
    state.set_phase("downloading", None);
    let (asset, is_tgz) = download_asset_info()?;
    let url = format!("https://github.com/cloudflare/cloudflared/releases/latest/download/{asset}");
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
    let bytes = response.bytes().await.context("读取 cloudflared 下载内容失败")?;
    ensure!(bytes.len() > 1024 * 1024, "下载到的 cloudflared 文件不完整");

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
        let bin = staging.join(if cfg!(windows) { "cloudflared.exe" } else { "cloudflared" });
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
