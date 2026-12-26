//! Codex Responses API 与 OpenAI Chat Completions 的本地协议转换。
//!
//! Codex Chat 与 Responses 协议之间的转换实现。

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;
use base64::Engine as _;
use serde_json::{Map, Value, json};

use crate::relay_rotation::{RotationContext, RotationEvent};
use crate::settings::{RelayProtocol, SettingsStore};

pub(crate) mod buffered_chat;
pub(crate) mod inline_reasoning;
mod local_compaction;
mod responses_tool_retry;
pub(crate) mod sse_framing;
mod sse_repair;

use sse_framing::{
    append_utf8_safe, next_sse_boundary_bytes as next_sse_boundary, replace_sse_data_line,
    strip_sse_field,
};

pub const DEFAULT_PROTOCOL_PROXY_PORT: u16 = 57321;

/// 工具调用上需要跨 turn 原样带回的供应商附带数据，按 `call_id` 索引。
///
/// Gemini 3 系在 functionCall 上要求回传 `thought_signature`（OpenAI 兼容层放在
/// tool_call 的 `extra_content.google.thought_signature`），缺失时整轮 400
/// （issue #332 / #1012）。这类字段由上游产生、本仓不理解其语义，因此不硬编码
/// 任何字段名，而是把整个 `extra_content` 原样记住，下一轮构造请求时挂回对应
/// tool_call。只做透传，解析失败/无该字段时行为与改动前完全一致。
///
/// 键是 call_id：上游保证同一次调用内唯一，跨 turn 也由客户端原样回传。
fn tool_call_extra_content_cache() -> &'static Mutex<ExtraContentCache> {
    static CACHE: OnceLock<Mutex<ExtraContentCache>> = OnceLock::new();
    // 缓存上限：一次会话里同时活跃的工具调用远小于此数；超出后按插入序淘汰最旧的，
    // 避免长时间运行时无界增长。
    CACHE.get_or_init(|| Mutex::new(ExtraContentCache::new(256)))
}

#[derive(Debug)]
struct ExtraContentCache {
    entries: BTreeMap<String, Value>,
    order: VecDeque<String>,
    capacity: usize,
}

impl ExtraContentCache {
    fn new(capacity: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    fn remember(&mut self, call_id: &str, extra_content: Value) {
        if call_id.is_empty() {
            return;
        }
        if self
            .entries
            .insert(call_id.to_string(), extra_content)
            .is_none()
        {
            self.order.push_back(call_id.to_string());
        }
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                // 只有仍是最旧那一条时才删，避免把刚更新过的键误删。
                if !self.order.contains(&oldest) {
                    self.entries.remove(&oldest);
                }
            }
        }
    }

    fn recall(&self, call_id: &str) -> Option<Value> {
        self.entries.get(call_id).cloned()
    }
}

/// 从 chat 侧的 tool_call 里取出需要透传的附带数据。
///
/// `extra_content` 是 OpenAI 兼容层的通用扩展位（Gemini 的 thought_signature 在此）；
/// 部分供应商也会用 `thought_signature` / `thoughtSignature` 直接挂在 tool_call 上，
/// 两种形态都收。
fn tool_call_extra_content(tool_call: &Value) -> Option<Value> {
    if let Some(value) = tool_call.get("extra_content") {
        if value.is_object() && !value.as_object().is_some_and(Map::is_empty) {
            return Some(value.clone());
        }
    }
    for key in ["thought_signature", "thoughtSignature"] {
        if let Some(value) = tool_call.get(key) {
            if !value.is_null() {
                return Some(json!({ "google": { "thought_signature": value } }));
            }
        }
    }
    None
}

/// 记住本次上游返回的工具调用附带数据（按 call_id）。
fn remember_tool_call_extra_content(call_id: &str, tool_call: &Value) {
    let Some(extra) = tool_call_extra_content(tool_call) else {
        return;
    };
    if let Ok(mut cache) = tool_call_extra_content_cache().lock() {
        cache.remember(call_id, extra);
    }
}

/// 取回该 call_id 之前记住的附带数据，用于下一轮请求回传。
fn recall_tool_call_extra_content(call_id: &str) -> Option<Value> {
    tool_call_extra_content_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.recall(call_id))
}

const PROTOCOL_PROXY_PORT_FILE: &str = "protocol-proxy-port";
const PROTOCOL_PROXY_PORT_HISTORY_FILE: &str = "protocol-proxy-port-history";

/// 协议代理的实际生效端口，默认 [`DEFAULT_PROTOCOL_PROXY_PORT`]，
/// 可用环境变量 `CODEX_PLUS_PROTOCOL_PROXY_PORT` 覆盖。
///
/// 端口要写进 `config.toml` 的 `base_url`，不能像普通 helper 端口那样自动换；
/// 但少数机器（issue #2189 / #1163）上 57321 恰好被 Hyper-V/WSL 开机划进了
/// Windows 动态端口排除区间，bind 报 os error 10013 永远起不来，只能整体挪
/// 一个端口。迁移后的端口持久化在状态目录里，管理器与启动器读同一份值。
/// 写入 base_url 与读取校验必须都走本函数，保证同一进程内一致。
pub fn protocol_proxy_port() -> u16 {
    if let Some(port) = env_protocol_proxy_port() {
        return port;
    }
    read_persisted_protocol_proxy_port(&persisted_protocol_proxy_port_path())
        .unwrap_or(DEFAULT_PROTOCOL_PROXY_PORT)
}

fn env_protocol_proxy_port() -> Option<u16> {
    std::env::var("CODEX_PLUS_PROTOCOL_PROXY_PORT")
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0)
}

fn persisted_protocol_proxy_port_path() -> std::path::PathBuf {
    crate::paths::default_app_state_dir().join(PROTOCOL_PROXY_PORT_FILE)
}

fn read_persisted_protocol_proxy_port(path: &std::path::Path) -> Option<u16> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
}

fn persist_protocol_proxy_port(path: &std::path::Path, port: u16) -> anyhow::Result<()> {
    // 在覆盖当前值前保存迁移链。只记录本工具实际使用过的端口，不能把任意
    // loopback URL 当成自己的代理，否则会覆盖用户配置的其它本地服务。
    let history_path = path.with_file_name(PROTOCOL_PROXY_PORT_HISTORY_FILE);
    let mut ports = read_protocol_proxy_port_history(&history_path);
    ports.extend(read_persisted_protocol_proxy_port(path));
    ports.insert(port);
    let history = ports.iter().map(u16::to_string).collect::<Vec<_>>().join("\n") + "\n";
    crate::settings::atomic_write(&history_path, history.as_bytes())
        .context("持久化协议代理历史端口失败")?;
    crate::settings::atomic_write(path, format!("{port}\n").as_bytes())
        .with_context(|| format!("持久化协议代理端口失败：{}", path.display()))
}

fn read_protocol_proxy_port_history(path: &std::path::Path) -> BTreeSet<u16> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.trim().parse::<u16>().ok())
        .filter(|port| *port > 0)
        .collect()
}

/// 界面里能填的最小端口（#3082）：1024 以下是特权端口，普通进程绑不上。
pub const MIN_CUSTOM_PROTOCOL_PROXY_PORT: u16 = 1024;

/// 管理器「本地网关端口」一行要显示的状态。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolProxyPortState {
    /// 下次启动使用的端口：环境变量 > 持久化文件 > 默认值。
    pub configured: u16,
    /// 内置默认端口。
    pub default_port: u16,
    /// 设置了 `CODEX_PLUS_PROTOCOL_PROXY_PORT` 时的值；此时界面不能改端口。
    pub env_override: Option<u16>,
}

pub fn protocol_proxy_port_state() -> ProtocolProxyPortState {
    protocol_proxy_port_state_at(
        &persisted_protocol_proxy_port_path(),
        env_protocol_proxy_port(),
    )
}

fn protocol_proxy_port_state_at(
    path: &std::path::Path,
    env_override: Option<u16>,
) -> ProtocolProxyPortState {
    ProtocolProxyPortState {
        configured: env_override
            .or_else(|| read_persisted_protocol_proxy_port(path))
            .unwrap_or(DEFAULT_PROTOCOL_PROXY_PORT),
        default_port: DEFAULT_PROTOCOL_PROXY_PORT,
        env_override,
    }
}

/// 校验界面填的端口：只接受 1024–65535。
pub fn validate_custom_protocol_proxy_port(port: u32) -> anyhow::Result<u16> {
    match u16::try_from(port) {
        Ok(port) if port >= MIN_CUSTOM_PROTOCOL_PROXY_PORT => Ok(port),
        _ => anyhow::bail!("端口要在 {MIN_CUSTOM_PROTOCOL_PROXY_PORT}–65535 之间，{port} 不可用。"),
    }
}

/// 端口当前能不能给本地网关用：有人在监听、或系统禁止绑定（Windows 保留区间）都算不能用。
pub fn ensure_loopback_port_free(port: u16) -> anyhow::Result<()> {
    // 先连一下：macOS 上别人监听 0.0.0.0 时，带 SO_REUSEADDR 的 127.0.0.1 bind 仍可能成功。
    if crate::ports::can_connect_loopback_port(port) {
        anyhow::bail!("端口 {port} 已被其他程序占用，请换一个端口。");
    }
    match std::net::TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => {
            drop(listener);
            Ok(())
        }
        Err(error) if crate::ports::port_bind_forbidden(&error) => {
            anyhow::bail!("端口 {port} 在系统保留范围内，无法监听，请换一个端口。")
        }
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            anyhow::bail!("端口 {port} 已被其他程序占用，请换一个端口。")
        }
        Err(error) => Err(error).with_context(|| format!("检测端口 {port} 失败")),
    }
}

/// 在界面里改本地网关端口（#3082），写进持久化端口文件，下次启动 Codex++ 生效。
///
/// - 环境变量指定了端口时拒绝修改（环境变量优先，改了文件也不会生效）；
/// - `running` 是本进程正在监听的端口：改回它不用检测占用（占着它的就是自己）；
/// - 复用 [`persist_protocol_proxy_port`]，旧端口进历史，旧配置里的地址仍被认作受管地址。
///
/// 返回是否真的改了（填的就是当前端口时什么都不写）。
pub fn set_custom_protocol_proxy_port(port: u32, running: Option<u16>) -> anyhow::Result<bool> {
    let previous = protocol_proxy_port();
    let changed = set_custom_protocol_proxy_port_at(
        &persisted_protocol_proxy_port_path(),
        port,
        env_protocol_proxy_port(),
        running,
        ensure_loopback_port_free,
    )?;
    if changed {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "manager.protocol_proxy_port_changed",
            serde_json::json!({ "from": previous, "to": port }),
        );
    }
    Ok(changed)
}

fn set_custom_protocol_proxy_port_at(
    path: &std::path::Path,
    port: u32,
    env_override: Option<u16>,
    running: Option<u16>,
    probe: impl Fn(u16) -> anyhow::Result<()>,
) -> anyhow::Result<bool> {
    if let Some(env_port) = env_override {
        anyhow::bail!(
            "端口已由环境变量 CODEX_PLUS_PROTOCOL_PROXY_PORT 指定为 {env_port}，界面里改不了；请先去掉该环境变量。"
        );
    }
    let port = validate_custom_protocol_proxy_port(port)?;
    let current = read_persisted_protocol_proxy_port(path).unwrap_or(DEFAULT_PROTOCOL_PROXY_PORT);
    if port == current {
        return Ok(false);
    }
    if running != Some(port) {
        probe(port)?;
    }
    persist_protocol_proxy_port(path, port)?;
    Ok(true)
}

pub(crate) fn managed_protocol_proxy_base_urls() -> Vec<String> {
    let path = persisted_protocol_proxy_port_path();
    let mut ports = read_protocol_proxy_port_history(&path.with_file_name(PROTOCOL_PROXY_PORT_HISTORY_FILE));
    ports.insert(DEFAULT_PROTOCOL_PROXY_PORT);
    ports.insert(protocol_proxy_port());
    // 即使显式环境覆盖了当前端口，之前持久化的端口也仍是本工具写入过的值。
    ports.extend(read_persisted_protocol_proxy_port(&path));
    ports.into_iter().map(local_responses_proxy_base_url).collect()
}

/// 仅校验当前直连供应商列表与启用中的网关供应商池是否全部为原生 Responses 协议。
/// 不看临时 HTTP 回退窗口，避免 30 分钟上游回退把已写入 `config.toml` 的 `supports_websockets = true` 清掉。
pub fn websocket_protocol_pool_compatible(
    settings: &crate::settings::BackendSettings,
    gateway: &crate::gateway::store::GatewaySettings,
) -> bool {
    let native_responses = |relay: &crate::settings::RelayProfile| {
        relay.protocol == crate::settings::RelayProtocol::Responses
    };
    if settings.relay_profiles_enabled
        && !settings.relay_profiles.iter().all(native_responses)
    {
        return false;
    }
    // 网关成员各自有协议；池里只要有一位是 Chat / Anthropic，升级成功也可能在路由阶段失败。
    gateway
        .clone()
        .with_extension_providers()
        .providers
        .iter()
        .filter(|provider| provider.enabled)
        .all(|provider| native_responses(&provider.relay))
}

/// 检查当前进程是否仍处于最近一次上游 WS HTTP 回退窗口内（由 `responses_websocket` 写入诊断日志）。
fn recent_ws_http_fallback_active() -> bool {
    use std::io::{Read, Seek, SeekFrom};
    use std::time::{SystemTime, UNIX_EPOCH};

    const TAIL_BYTES: u64 = 64 * 1024;
    const DEFAULT_WINDOW_SECS: u64 = 30 * 60;
    const EVENT_NAME: &str = "helper.responses_websocket_http_fallback";

    let path = crate::diagnostic_log::diagnostic_log_path();
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(len) = file.metadata().map(|meta| meta.len()) else {
        return false;
    };
    if len == 0 {
        return false;
    }
    let start = len.saturating_sub(TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return false;
    }
    let text = String::from_utf8_lossy(&bytes);
    if !text.contains(EVENT_NAME) {
        return false;
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64;
    let current_pid = u64::from(std::process::id());
    for line in text.lines().rev() {
        if !line.contains(EVENT_NAME) {
            continue;
        }
        let Ok(record) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if record.get("event").and_then(serde_json::Value::as_str) != Some(EVENT_NAME) {
            continue;
        }
        if record.get("pid").and_then(serde_json::Value::as_u64) != Some(current_pid) {
            continue;
        }
        let Some(timestamp_ms) = record.get("timestamp_ms").and_then(serde_json::Value::as_u64)
        else {
            continue;
        };
        let window_ms = record
            .pointer("/detail/windowSecs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(DEFAULT_WINDOW_SECS)
            .saturating_mul(1000);
        return timestamp_ms <= now_ms.saturating_add(60_000)
            && now_ms.saturating_sub(timestamp_ms) < window_ms;
    }
    false
}

/// 本地 WS 入口只能把 `response.create` 转给原生 Responses 上游；Chat Completions /
/// Anthropic 兼容路由只能走 HTTP/SSE。混合协议池一律在握手阶段回 426，让客户端继续
/// 用 HTTP，而不是升级成功后在路由阶段把整轮请求打成失败（#2963 的能力边界）。
/// 给定设置与网关配置下，不允许 WS 升级的原因；`None` 表示可以升级。
/// 握手、配置同步与诊断共用这一份判断口径。
pub fn websocket_upgrade_block_reason_for(
    settings: &crate::settings::BackendSettings,
    gateway: &crate::gateway::store::GatewaySettings,
) -> Option<&'static str> {
    // 默认关：Codex 走 HTTP/SSE，与 2.6 一致（见 `GatewaySettings::responses_websocket`）。
    if !gateway.responses_websocket {
        return Some("websocket_disabled");
    }
    if !websocket_protocol_pool_compatible(settings, gateway) {
        return Some("mixed_protocol_relays");
    }
    if recent_ws_http_fallback_active() {
        return Some("upstream_requires_http");
    }
    None
}

/// 不允许 WS 升级的原因（诊断日志用）；`None` 表示可以升级。
pub(crate) fn websocket_upgrade_block_reason(
    settings: &crate::settings::BackendSettings,
) -> Option<&'static str> {
    // 读不到网关配置时不能假定可以用 WS，否则会把错误推迟到 101 之后。
    let Ok(gateway) = crate::gateway::store::GatewayStore::default().load() else {
        return Some("gateway_settings_unreadable");
    };
    websocket_upgrade_block_reason_for(settings, &gateway)
}

pub(crate) fn is_managed_protocol_proxy_base_url(value: &str) -> bool {
    let Ok(mut parsed) = reqwest::Url::parse(value.trim()) else {
        return false;
    };
    let path = parsed.path().trim_end_matches('/').to_string();
    parsed.set_path(&path);
    managed_protocol_proxy_base_urls().iter().any(|url| parsed.as_str() == url)
}

#[cfg(test)]
mod managed_port_history_tests {
    use super::*;

    #[test]
    fn repeated_port_migrations_keep_every_managed_port() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROTOCOL_PROXY_PORT_FILE);
        // 模拟旧版本只有当前端口文件；首次升级迁移也要保留该端口。
        std::fs::write(&path, "58077\n").unwrap();
        persist_protocol_proxy_port(&path, 58088).unwrap();
        persist_protocol_proxy_port(&path, 58099).unwrap();
        assert_eq!(read_persisted_protocol_proxy_port(&path), Some(58099));
        assert_eq!(
            read_protocol_proxy_port_history(&dir.path().join(PROTOCOL_PROXY_PORT_HISTORY_FILE)),
            BTreeSet::from([58077, 58088, 58099]),
        );
    }

    fn free(_: u16) -> anyhow::Result<()> {
        Ok(())
    }

    #[test]
    fn custom_port_validation_accepts_only_1024_to_65535() {
        for bad in [0u32, 80, 1023, 65536, 70000] {
            assert!(validate_custom_protocol_proxy_port(bad).is_err(), "{bad}");
        }
        assert_eq!(validate_custom_protocol_proxy_port(1024).unwrap(), 1024);
        assert_eq!(validate_custom_protocol_proxy_port(65535).unwrap(), 65535);
    }

    #[test]
    fn custom_port_is_persisted_and_old_ports_stay_managed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROTOCOL_PROXY_PORT_FILE);
        std::fs::write(&path, "58077\n").unwrap();
        assert!(set_custom_protocol_proxy_port_at(&path, 58123, None, Some(58077), free).unwrap());
        assert_eq!(read_persisted_protocol_proxy_port(&path), Some(58123));
        assert_eq!(protocol_proxy_port_state_at(&path, None).configured, 58123);
        // 旧端口进历史：旧配置里 58077 的地址仍被认作本工具写入的受管地址。
        assert_eq!(
            read_protocol_proxy_port_history(&dir.path().join(PROTOCOL_PROXY_PORT_HISTORY_FILE)),
            BTreeSet::from([58077, 58123]),
        );
    }

    #[test]
    fn custom_port_rejects_invalid_env_override_and_occupied_ports_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROTOCOL_PROXY_PORT_FILE);
        assert!(set_custom_protocol_proxy_port_at(&path, 80, None, None, free).is_err());
        let error = set_custom_protocol_proxy_port_at(&path, 58123, Some(59000), None, free)
            .unwrap_err()
            .to_string();
        assert!(error.contains("CODEX_PLUS_PROTOCOL_PROXY_PORT"), "{error}");
        let occupied = |port: u16| -> anyhow::Result<()> {
            anyhow::bail!("端口 {port} 已被其他程序占用")
        };
        assert!(set_custom_protocol_proxy_port_at(&path, 58123, None, None, occupied).is_err());
        assert!(!path.exists(), "校验失败不能写端口文件");
        assert!(!dir.path().join(PROTOCOL_PROXY_PORT_HISTORY_FILE).exists());

        let state = protocol_proxy_port_state_at(&path, Some(59000));
        assert_eq!(state.configured, 59000);
        assert_eq!(state.env_override, Some(59000));
        assert_eq!(
            protocol_proxy_port_state_at(&path, None).configured,
            DEFAULT_PROTOCOL_PROXY_PORT
        );
    }

    #[test]
    fn custom_port_same_as_current_is_noop_and_running_port_skips_probe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROTOCOL_PROXY_PORT_FILE);
        let never = |_: u16| -> anyhow::Result<()> { panic!("不该检测占用") };
        assert!(
            !set_custom_protocol_proxy_port_at(
                &path,
                u32::from(DEFAULT_PROTOCOL_PROXY_PORT),
                None,
                None,
                never
            )
            .unwrap()
        );
        assert!(!path.exists());
        // 改到别处后再改回正在监听的端口：占着它的就是本进程，不检测占用。
        set_custom_protocol_proxy_port_at(&path, 58200, None, None, free).unwrap();
        assert!(
            set_custom_protocol_proxy_port_at(
                &path,
                u32::from(DEFAULT_PROTOCOL_PROXY_PORT),
                None,
                Some(DEFAULT_PROTOCOL_PROXY_PORT),
                never,
            )
            .unwrap()
        );
        assert_eq!(
            read_persisted_protocol_proxy_port(&path),
            Some(DEFAULT_PROTOCOL_PROXY_PORT)
        );
    }

    #[test]
    fn listening_port_is_reported_as_occupied() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let error = ensure_loopback_port_free(port).unwrap_err().to_string();
        assert!(error.contains("占用"), "{error}");
        drop(listener);
    }
}

/// 启动前确认协议代理端口可绑定。
///
/// 端口被**占用**（AddrInUse）时保持原值，交给既有的等待与重试逻辑——旧
/// launcher 释放端口通常只需要几秒。只有 `PermissionDenied`（Windows 10013，
/// 端口落在系统排除区间）才会永久失败，此时换一个空闲端口并持久化，让
/// `config.toml` 的 base_url、helper 绑定和路由校验都跟随同一个新端口。
///
/// 显式设置 `CODEX_PLUS_PROTOCOL_PROXY_PORT` 时尊重用户选择，不自动迁移。
pub fn ensure_protocol_proxy_port_available() -> u16 {
    let port = protocol_proxy_port();
    if env_protocol_proxy_port().is_some() {
        return port;
    }
    match std::net::TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => {
            drop(listener);
            port
        }
        Err(error) if crate::ports::port_bind_forbidden(&error) => {
            let replacement = crate::ports::find_available_loopback_port();
            if replacement != 0 && replacement != port {
                let path = persisted_protocol_proxy_port_path();
                match persist_protocol_proxy_port(&path, replacement) {
                    Ok(()) => {
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "launcher.protocol_proxy_port_relocated",
                            serde_json::json!({
                                "from": port,
                                "to": replacement,
                                "path": path.to_string_lossy(),
                                "error": error.to_string(),
                            }),
                        );
                        return replacement;
                    }
                    Err(persist_error) => {
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "launcher.protocol_proxy_port_relocate_failed",
                            serde_json::json!({
                                "from": port,
                                "to": replacement,
                                "error": persist_error.to_string(),
                            }),
                        );
                    }
                }
            }
            port
        }
        Err(_) => port,
    }
}
pub const NO_AUTH_PROXY_BEARER_TOKEN: &str = "codex-plus-no-auth";
const UPSTREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const UPSTREAM_STREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(120);
const UPSTREAM_IMAGE_HEADER_TIMEOUT: Duration = Duration::from_secs(600);
/// 压缩请求、以及发给 Codex++ 本地服务的请求等响应头的上限（#2759）。
///
/// - 原生压缩要整段读完、确认拿到 checkpoint 才回响应头，大上下文压缩常超过两分钟；
/// - Codex 登录 ChatGPT 时请求先到本地代理、再转给网关：网关这一跳自己也会等上游响应头、
///   并按住推理阶段等首段可见输出（各最多 120 秒），压缩时整段读完才回响应头。
///
/// 按流式的 120 秒等，会把本来正常的长推理和压缩判成超时（502），Codex 每两分钟重连一次。
/// 网关那一跳有自己的超时与换家，这里只兜底真正卡死的连接。
const UPSTREAM_SLOW_HEADER_TIMEOUT: Duration = Duration::from_secs(600);
/// 连接/TLS 握手阶段的失败发生在请求送达上游之前，可以安全重试。
/// 系统代理抖动时（如 `client error (Connect): tls handshake eof`）直接返回 502
/// 会让采样/压缩无故失败，两次短退避能把大部分瞬时故障挡在本地。
const UPSTREAM_CONNECT_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(150), Duration::from_millis(400)];
/// 复用连接被对端关闭时，只有请求发出后这么短时间内就断开才换新连接重发（#2761）。
///
/// 空闲连接早已被对端关掉、本地还没察觉时，请求一写出去就会读到 EOF，几乎是立刻失败；
/// 而上游收全请求、处理到一半才被中转或 NAT 断开时，往往已经过了一段时间，
/// 这时重发会让非流式 / 压缩请求在上游完整执行两次（重复计费），所以超过这个时长断开的原样报错。
/// 请求根本没发出去的情况由底层 HTTP 库自己重试，不归这里管。
const UPSTREAM_STALE_CONNECTION_RETRY_WINDOW: Duration = Duration::from_secs(1);

/// 「请求避震」单次等待上限，避免把 Agent 的请求挂太久。
/// 上游的 Retry-After 比它还长时不重试：提前重发只会再挨一次，错误照原样交回。
const PROXY_AUTO_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
/// 即使用户把间隔设成 0 秒，也给一个短地板值，避免容量错误被打成热循环。
const PROXY_AUTO_RETRY_MIN_DELAY: Duration = Duration::from_millis(250);

/// HTTP 错误重试前预读错误体的上限：用来认出额度耗尽 / 登录失效并记请求日志；
/// 不重试时连同原响应头原样交回。
const PROXY_AUTO_RETRY_ERROR_BODY_LIMIT: usize = 64 * 1024;

/// 「请求避震」（自动退避重试）的状态：200 流内的过载/容量失败，以及命中用户所选状态码的
/// HTTP 错误共用同一份次数与等待预算。不跨请求持久化。
///
/// 只对这一次请求的当前候选退避重发，不换 Key、不换供应商；网关模式下每次退避前后都查
/// 这个 Key / 模型是否已冷却（#3229），已冷却就不再重试。
struct ProxyAutoRetry {
    remaining: Option<u32>,
    next_delay: Duration,
    retry_index: u32,
    waited: Duration,
    total_wait_budget: Duration,
    status_codes: Vec<u16>,
    /// 网关候选的 Key 与发往上游的模型（冷却表的键）；直连经本地代理时为 None。
    gateway_key: Option<(crate::gateway::key_pool::KeyRef, String)>,
}

/// Codex 自动审批（`codex-auto-review`）客户端硬超时 90 秒，重试等待总预算封顶 60 秒（#3952）。
const AUTO_REVIEW_RETRY_TOTAL_WAIT_CAP: Duration = Duration::from_secs(60);

impl ProxyAutoRetry {
    fn from_settings(settings: &crate::settings::BackendSettings) -> Option<Self> {
        if !settings.protocol_proxy_auto_retry {
            return None;
        }
        let attempts = (settings.protocol_proxy_auto_retry_max_attempts > 0)
            .then_some(settings.protocol_proxy_auto_retry_max_attempts);
        let base = Duration::from_secs(settings.protocol_proxy_auto_retry_interval_seconds)
            .max(PROXY_AUTO_RETRY_MIN_DELAY);
        let total_wait_budget = Duration::from_secs(
            crate::settings::clamp_protocol_proxy_auto_retry_total_wait_seconds(
                settings.protocol_proxy_auto_retry_total_wait_seconds,
            ),
        );
        Some(Self {
            remaining: attempts,
            next_delay: base,
            retry_index: 0,
            waited: Duration::ZERO,
            total_wait_budget,
            status_codes: settings.protocol_proxy_auto_retry_status_codes.clone(),
            gateway_key: None,
        })
    }

    /// 自动审批请求（`codex-auto-review` / `<provider>/codex-auto-review`）收紧总等待预算，
    /// 避免瞬时 5xx 或用户加入重试表的 4xx 把单次审批拖过 Codex 客户端 90s 超时上限（#3952）。
    fn cap_for_source_model(&mut self, source_model: &str) {
        let trimmed = source_model.trim();
        let bare = trimmed.rsplit('/').next().unwrap_or(trimmed);
        if trimmed.eq_ignore_ascii_case("codex-auto-review")
            || bare.eq_ignore_ascii_case("codex-auto-review")
        {
            self.total_wait_budget = self.total_wait_budget.min(AUTO_REVIEW_RETRY_TOTAL_WAIT_CAP);
        }
    }

    /// 是否还可能安排下一次合法退避。两条流提交分支和 HTTP 错误预读都用同一判断，
    /// 避免次数不限但累计预算耗尽后还继续等待提交窗口或吞读错误响应体。
    fn has_budget(&self) -> bool {
        self.remaining != Some(0)
            && self.total_wait_budget.saturating_sub(self.waited) >= PROXY_AUTO_RETRY_MIN_DELAY
    }

    fn retries_status(&self, status_code: u16) -> bool {
        // 410 Gone 表示模型/资源已永久下线，永不自动重试（#3939）。
        status_code != 410 && self.status_codes.contains(&status_code)
    }

    /// 网关模式下这个 Key / 模型现在是否不该再发（冷却、停用、熔断），返回原因。
    fn blocked(&self) -> Option<&'static str> {
        let (key, model) = self.gateway_key.as_ref()?;
        crate::gateway::key_pool::retry_blocked(key, model, Instant::now())
    }

    /// 返回本次应等待的时长；None 表示不再重试（次数或总预算用尽、上游要求等得比单次上限还久）。
    ///
    /// 指数退避取 50%–100% 的随机抖动；Retry-After 是等待下限，不参与指数序列。
    fn schedule(&mut self, retry_after: Option<Duration>) -> Option<Duration> {
        if !self.has_budget() {
            return None;
        }
        if retry_after.is_some_and(|after| after > PROXY_AUTO_RETRY_MAX_DELAY) {
            return None;
        }
        let backoff = jittered_retry_delay(self.next_delay, self.retry_index);
        let delay = retry_after
            .map_or(backoff, |after| after.max(backoff))
            .clamp(PROXY_AUTO_RETRY_MIN_DELAY, PROXY_AUTO_RETRY_MAX_DELAY);
        if self.waited.saturating_add(delay) > self.total_wait_budget {
            return None;
        }
        if let Some(remaining) = self.remaining.as_mut() {
            *remaining -= 1;
        }
        self.retry_index = self.retry_index.saturating_add(1);
        self.waited += delay;
        self.next_delay = self
            .next_delay
            .saturating_mul(2)
            .min(PROXY_AUTO_RETRY_MAX_DELAY);
        Some(delay)
    }
}

/// 上游报「并发上限」、又没有别的候选可换时，原地等别的请求结束再发（#3963）。
///
/// Codex 自己不重试 429，直接交回会让会话立刻失败，而这类限制通常一两秒内就解除。
/// 与「请求避震」的开关无关：它不是重试一个失败的上游，只是在排队。
#[derive(Default)]
struct ConcurrencyLimitWait {
    started: Option<Instant>,
    attempts: u32,
}

impl ConcurrencyLimitWait {
    const BASE_DELAY: Duration = Duration::from_secs(1);
    const MAX_DELAY: Duration = Duration::from_secs(4);

    /// 下一次等多久；从第一次被拒算起，总时长不超过网关等冷却的上限，超过返回 None。
    fn next_delay(&mut self, retry_after: Option<Duration>, now: Instant) -> Option<Duration> {
        let deadline =
            *self.started.get_or_insert(now) + crate::gateway::pipeline::COOLING_WAIT_LIMIT;
        let base = Self::BASE_DELAY
            .saturating_mul(1 << self.attempts.min(2))
            .min(Self::MAX_DELAY);
        // 抖动错开同时被拒的几个会话，免得它们又一起撞上去。
        let backoff = jittered_retry_delay(base, self.attempts);
        let delay = retry_after.map_or(backoff, |after| after.max(backoff));
        if now + delay > deadline {
            return None;
        }
        self.attempts += 1;
        Some(delay)
    }
}

fn jittered_retry_delay(base: Duration, retry_index: u32) -> Duration {
    use std::hash::{BuildHasher, Hash, Hasher};

    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    retry_index.hash(&mut hasher);
    let spread = base / 2;
    let jitter_nanos = spread.as_nanos().max(1);
    let jitter = Duration::from_nanos((hasher.finish() as u128 % jitter_nanos) as u64);
    (base / 2).saturating_add(jitter)
}

/// 网关的 Key / 模型已冷却等情况下放弃重试：诊断日志留痕。
fn log_proxy_auto_retry_skipped(
    relay: &crate::settings::RelayProfile,
    request_attempt: usize,
    reason: &str,
    skipped_because: &str,
) {
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.upstream_auto_retry_skipped",
        json!({
            "relayId": relay.id,
            "relayName": relay.name,
            "reason": reason,
            "skippedBecause": skipped_because,
            "requestAttempt": request_attempt,
        }),
    );
}

/// 占用一次重试预算并等待；返回本次退避时长，None 表示不重试（调用方照原样交回错误）。
async fn schedule_proxy_auto_retry(
    state: &mut Option<ProxyAutoRetry>,
    relay: &crate::settings::RelayProfile,
    request_attempt: usize,
    reason: &str,
    retry_after: Option<Duration>,
    retry_reasons: &mut Vec<String>,
    live_request_id: Option<&str>,
) -> Option<Duration> {
    let state = state.as_mut()?;
    if let Some(blocked) = state.blocked() {
        log_proxy_auto_retry_skipped(relay, request_attempt, reason, blocked);
        return None;
    }
    let delay = state.schedule(retry_after)?;
    wait_scheduled_proxy_auto_retry(
        state,
        delay,
        relay,
        request_attempt,
        reason,
        retry_reasons,
        live_request_id,
    )
    .await
    .then_some(delay)
}

/// 已经占用了一次重试预算之后的等待：写诊断日志、更新请求日志并 sleep。
///
/// 等完再查一次网关冷却：等待期间别的请求可能已把这个 Key / 模型打进冷却，这时不再重发，
/// 返回 false，调用方把手上的错误交回（本次不计入重试次数）。
async fn wait_scheduled_proxy_auto_retry(
    state: &ProxyAutoRetry,
    delay: Duration,
    relay: &crate::settings::RelayProfile,
    request_attempt: usize,
    reason: &str,
    retry_reasons: &mut Vec<String>,
    live_request_id: Option<&str>,
) -> bool {
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.upstream_auto_retry",
        json!({
            "relayId": relay.id,
            "relayName": relay.name,
            "reason": reason,
            "requestAttempt": request_attempt,
            "delayMs": delay.as_millis(),
            "retriesRemaining": state.remaining,
        }),
    );
    if let Some(id) = live_request_id {
        let mut next_reasons = retry_reasons.clone();
        next_reasons.push(reason.to_string());
        crate::request_log::update_running_retry(
            id,
            request_attempt as u32,
            next_reasons.len() as u32,
            next_reasons,
        );
        crate::request_log::update_running_phase(id, "retrying");
    }
    tokio::time::sleep(delay).await;
    if let Some(blocked) = state.blocked() {
        log_proxy_auto_retry_skipped(relay, request_attempt, reason, blocked);
        if let Some(id) = live_request_id {
            crate::request_log::update_running_retry(
                id,
                request_attempt as u32,
                retry_reasons.len() as u32,
                retry_reasons.clone(),
            );
            crate::request_log::update_running_phase(id, "waiting");
        }
        return false;
    }
    retry_reasons.push(reason.to_string());
    true
}

/// 上游错误是否明确是额度耗尽或登录失效：这类错误重试也不会好，「请求避震」一律不重试。
/// HTTP 错误按网关同一套分类（[`crate::gateway::key_pool::classify_failure`]）判断；
/// 流内失败事件只有 code / message，按同样的关键字认。
fn failure_is_quota_or_auth(code: Option<&str>, message: Option<&str>) -> bool {
    let text = format!(
        "{} {}",
        code.unwrap_or_default(),
        message.unwrap_or_default()
    )
    .to_ascii_lowercase();
    [
        "insufficient_quota",
        "usage_limit_reached",
        "usage_limit_exceeded",
        "quota exceeded",
        "quota_exceeded",
        "exceeded your current quota",
        "billing_hard_limit",
        "insufficient balance",
        "insufficient_balance",
        "credit balance is too low",
        "invalid_api_key",
        "invalid api key",
        "incorrect api key",
        "token_expired",
        "token_invalidated",
        "unauthorized",
    ]
    .iter()
    .any(|hint| text.contains(hint))
}

/// #3952：`invalid_encrypted_content` 这类加密内容校验失败是不可恢复的请求错误
/// （同一对话的加密历史换了签发方，重发同样的请求不会变好）。识别出来时跳过
/// 「请求避震」退避，立即把错误交回客户端，避免把 Codex 90 秒审批 deadline 拖满。
fn auto_retry_skip_for_invalid_encrypted_content(status_code: u16, body: &[u8]) -> Option<&'static str> {
    crate::foreign_reasoning::is_unverifiable_reasoning_rejection(status_code, body)
        .then_some("invalid_encrypted_content")
}

/// 把上游错误响应体先读进内存（最多 `limit` 字节），再按原状态码、响应头重建一个响应：
/// 决定不重试时原样交回，调用方看到的和没预读一样。
async fn buffer_upstream_error_response(
    mut response: reqwest::Response,
    limit: usize,
    wait: Option<crate::launcher::UpstreamWait<'_>>,
) -> anyhow::Result<(Vec<u8>, reqwest::Response)> {
    let status = response.status();
    let version = response.version();
    let headers = response.headers().clone();
    let mut body: Vec<u8> = Vec::new();
    let mut chunks = Vec::new();
    while body.len() < limit {
        let next = match wait {
            Some(wait) => wait.run(response.chunk()).await.map_err(buffered_chat::Aborted)?,
            None => response.chunk().await,
        };
        match next {
            Ok(Some(chunk)) => {
                body.extend_from_slice(&chunk);
                chunks.push(Ok(chunk));
            }
            Ok(None) => break,
            Err(error) => {
                chunks.push(Err(error));
                break;
            }
        }
    }
    // 读到上限还没完的部分接着流式交回；已到 EOF 时后面的流是空的。
    let stream = futures_util::StreamExt::chain(
        futures_util::stream::iter(chunks),
        response.bytes_stream(),
    );
    let mut rebuilt = http::Response::new(reqwest::Body::wrap_stream(stream));
    *rebuilt.status_mut() = status;
    *rebuilt.version_mut() = version;
    *rebuilt.headers_mut() = headers;
    Ok((body, reqwest::Response::from(rebuilt)))
}

/// 构造一次失败尝试的日志摘要；message 只保留前 200 字符，避免日志膨胀。
fn attempt_detail(
    request_attempt: usize,
    code: Option<&str>,
    message: Option<&str>,
    delay: Duration,
) -> crate::request_log::RequestAttemptDetail {
    crate::request_log::RequestAttemptDetail {
        attempt: request_attempt as u32,
        code: code.map(str::to_string),
        message: message.map(|message| message.chars().take(200).collect()),
        delay_ms: Some(delay.as_millis() as u64),
    }
}
/// 流式响应预读上限：推理阶段可能带加密推理内容，留足空间；超过则直接放行。
const STREAM_RETRY_PEEK_MAX_BYTES: usize = 8 * 1024 * 1024;
/// 预读最长等待：超时后放行已读前缀，之后不再具备重试条件。
const STREAM_RETRY_PEEK_MAX_WAIT: Duration = Duration::from_secs(120);
/// 整段缓冲模式的上限：超过后回退为流式（已读部分作为前缀转发）。
const BUFFERED_STREAM_MAX_BYTES: usize = 32 * 1024 * 1024;
/// 整段缓冲模式的最长等待，避免客户端请求无限挂起。
const BUFFERED_STREAM_MAX_WAIT: Duration = Duration::from_secs(300);

/// 整段缓冲模式的读取结果。
enum BufferedResponsesStream {
    /// 已读到终态事件或 EOF：body 是完整的 SSE 文本。
    Complete {
        body: Vec<u8>,
        first_output_at_ms: Option<u64>,
        terminal_failure: Option<(Option<String>, Option<String>)>,
    },
    /// 超过容量/时间上限：把已读部分作为流式前缀交给调用方继续转发。
    Overflow {
        prefix: Vec<u8>,
        first_output_at_ms: Option<u64>,
    },
}

pub(crate) fn estimated_tokens_from_chars(chars: usize) -> u64 {
    ((chars as u64) + 3) / 4
}

// 部分兼容站在 HTTP 200 的 SSE 中只返回顶层 error，既没有 event 名也没有 type。
// 仅接受明确的错误对象，不能把工具结果或普通响应中的 error: null 当成错误。
fn untyped_stream_error(data: &Value) -> bool {
    data.get("type").is_none_or(Value::is_null)
        && data.get("error").and_then(Value::as_object).is_some_and(|error| {
            ["code", "type", "message"].iter().any(|key| {
                error.get(*key).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty())
            })
        })
}

fn explicit_responses_terminal(data: &Value) -> bool {
    match data["type"].as_str() {
        Some("response.completed") => {
            data.pointer("/response/status").is_none_or(|s| s == "completed")
                && data.pointer("/response/error").is_none_or(Value::is_null)
                && data.get("error").is_none_or(Value::is_null)
        }
        Some("response.failed" | "response.incomplete" | "error") => true,
        _ => untyped_stream_error(data),
    }
}

/// 个别兼容站在最后一个完整 JSON 与 data: [DONE] 之间只写一个换行。
/// 只在前一段已经是明确终态时修复分帧。普通多行 data、残缺 JSON 和仅有
/// [DONE] 都不能生成成功事件，失败终态也必须继续按失败处理。
pub(crate) fn split_joined_done(block: &str, responses: bool) -> Option<(&str, &str)> {
    let trimmed = block.trim_end_matches(['\r', '\n']);
    if !trimmed.trim_end().ends_with("[DONE]") {
        return None;
    }
    let split = trimmed.rfind('\n')? + 1;
    if strip_sse_field(&trimmed[split..], "data")?.trim() != "[DONE]" {
        return None;
    }
    let (event, marker) = block.split_at(split);
    let data = sse_block_json(event)?;
    let terminal = if responses {
        explicit_responses_terminal(&data)
    } else {
        data.pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
            || data.get("error").is_some_and(Value::is_object)
    };
    terminal.then_some((event, marker))
}

/// 部分上游在最后一个 data 行后直接正常结束 HTTP。只给完整 JSON 中明确的
/// Responses 终态补分隔符，不能仅凭 event 行、[DONE]、残缺 JSON 或 EOF 判成功。
fn responses_eof_separator(tail: &[u8]) -> Option<&'static [u8]> {
    if tail.is_empty() || tail.len() >= RESPONSES_SSE_MAX_EVENT_BYTES {
        return None;
    }
    let block = std::str::from_utf8(tail).ok()?;
    if sse_repair::joined(block, true).is_none() {
        let frame = split_joined_done(block, true).map_or(block, |(event, _)| event);
        let json = sse_block_json(frame)?;
        if !explicit_responses_terminal(&json) && sse_repair::terminal_name(frame, &json).is_none() {
            return None;
        }
    }
    Some(if tail.ends_with(b"\r\n") {
        b"\r\n"
    } else if tail.ends_with(b"\n") {
        b"\n"
    } else {
        b"\n\n"
    })
}

/// 整段读取 Responses SSE：用于 buffered 模式在转发前识别过载并整段重试。
async fn read_responses_stream_for_buffering(
    upstream: &mut reqwest::Response,
    live_request_id: Option<&str>,
) -> BufferedResponsesStream {
    let started = Instant::now();
    let mut buffered: Vec<u8> = Vec::new();
    let mut scanned = 0usize;
    let mut first_output_at_ms: Option<u64> = None;
    let mut estimated_delta_chars = 0usize;
    let mut last_estimate_update = Instant::now();
    loop {
        let remaining = BUFFERED_STREAM_MAX_WAIT.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return BufferedResponsesStream::Overflow {
                prefix: buffered,
                first_output_at_ms,
            };
        }
        let mut resume = buffered.len().saturating_sub(2);
        match tokio::time::timeout(remaining, upstream.chunk()).await {
            Ok(Ok(Some(chunk))) => buffered.extend_from_slice(&chunk),
            Ok(end) => {
                // 只在正常 EOF 补分隔符，让真实终态走下方同一套判定，避免重发已完成的请求。
                if end.is_ok() && let Some(separator) = responses_eof_separator(&buffered[scanned..]) {
                    buffered.extend_from_slice(separator);
                } else {
                    // 未见终态或传输失败，保留既有整段缓冲的断流处理（#3563）。
                    return BufferedResponsesStream::Complete {
                        body: buffered,
                        first_output_at_ms,
                        terminal_failure: Some((
                            Some(STREAM_INCOMPLETE_CODE.to_string()),
                            Some("upstream stream ended before response.completed".to_string()),
                        )),
                    };
                }
            }
            // 等满了整段缓冲时限：上游还在输出，已读部分作为前缀接着流式转发，不截断。
            Err(_) => {
                return BufferedResponsesStream::Overflow {
                    prefix: buffered,
                    first_output_at_ms,
                };
            }
        };
        if buffered.len() > BUFFERED_STREAM_MAX_BYTES {
            return BufferedResponsesStream::Overflow {
                prefix: buffered,
                first_output_at_ms,
            };
        }
        while let Some(boundary) = sse_repair::next_boundary(&mut buffered, scanned, &mut resume) {
            let raw = &buffered[scanned..boundary];
            // 只在 UTF-8 有效时用文本字节偏移修改原始流，不能拿替换字符的长度定位。
            let split = std::str::from_utf8(raw).ok()
                .and_then(|text| split_joined_done(text, true))
                .map(|(event, _)| event.len());
            let block = String::from_utf8_lossy(&raw[..split.unwrap_or(raw.len())]).into_owned();
            if let Some(offset) = split {
                buffered.insert(scanned + offset, b'\n');
            }
            scanned = boundary + usize::from(split.is_some());
            let Some(event) = sse_block_type(&block) else {
                continue;
            };
            if !is_pre_output_stream_event(&event) && first_output_at_ms.is_none() {
                first_output_at_ms = Some(current_epoch_ms());
                if let Some(id) = live_request_id {
                    crate::request_log::update_running_first_token(id);
                }
            }
            if event.ends_with(".delta")
                && let Some(delta) = sse_block_json(&block)
                    .and_then(|json| json.get("delta").and_then(Value::as_str).map(str::to_string))
            {
                estimated_delta_chars += delta.chars().count();
                if let Some(id) = live_request_id
                    && last_estimate_update.elapsed() >= Duration::from_millis(300)
                {
                    crate::request_log::update_running_output_estimate(
                        id,
                        estimated_tokens_from_chars(estimated_delta_chars),
                    );
                    last_estimate_update = Instant::now();
                }
            }
            match event.as_str() {
                "response.completed" => {
                    if let Some(id) = live_request_id {
                        crate::request_log::update_running_output_estimate(
                            id,
                            estimated_tokens_from_chars(estimated_delta_chars),
                        );
                    }
                    return BufferedResponsesStream::Complete {
                        body: buffered,
                        first_output_at_ms,
                        terminal_failure: None,
                    };
                }
                "response.failed" | "response.incomplete" | "error" => {
                    let (code, message) = stream_failure_payload(&block);
                    return BufferedResponsesStream::Complete {
                        body: buffered,
                        first_output_at_ms,
                        terminal_failure: Some((code, message)),
                    };
                }
                _ => {}
            }
        }
    }
}

/// 流式预读的提交模式。旧模式保留给需要「退回旧行为」的用户。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamCommitMode {
    /// 旧行为：遇到第一个不可安全重放的事件就立即提交，工具调用参数不缓冲。
    Immediate,
    /// 工具调用参数整项缓冲，首段可见输出后再等宽限窗口才提交。
    VisibleGrace,
    /// 只按住响应生命周期事件（response.created 等），之后第一个事件就提交。
    /// 没开「请求避震」时只为识别「先回 200、流里才拒收加密内容」（#2777）预读，
    /// 不能为此拖慢推理摘要等内容的转发。
    PreOutputOnly,
}

/// 流式预读的提交策略：决定什么时候把已缓冲字节交给 Codex。
///
/// 「提交」之后响应就不可回滚，上游再报过载只能交给 Codex 原生重试；所以
/// 新模式下预读会尽量把提交点往后挪，且只在不影响可见延迟的阶段多缓冲。
#[derive(Debug, Clone, Copy)]
struct StreamStartCommitPolicy {
    mode: StreamCommitMode,
    /// 首段可见输出出现后继续缓冲的时长；0 表示一出现可见输出就提交。
    first_visible_grace: Duration,
}

impl StreamStartCommitPolicy {
    fn from_settings(settings: &crate::settings::BackendSettings) -> Self {
        let mode = if settings.protocol_proxy_auto_retry_mode == "streaming-legacy" {
            StreamCommitMode::Immediate
        } else {
            StreamCommitMode::VisibleGrace
        };
        Self {
            mode,
            // 设置加载/部分更新都会夹取；这里再兜一层，避免直接构造的设置
            // 让 `Instant + Duration` 溢出。
            first_visible_grace: Duration::from_millis(
                settings
                    .protocol_proxy_auto_retry_commit_delay_ms
                    .min(10_000),
            ),
        }
    }

    /// 重试预算已用尽时退回旧提交时机：继续缓冲不会带来任何重试收益。
    fn without_retry_budget(self) -> Self {
        Self {
            mode: StreamCommitMode::Immediate,
            first_visible_grace: Duration::ZERO,
            ..self
        }
    }

    /// 没开「请求避震」、只为识别流内拒收加密内容（#2777）预读时的提交时机。
    fn pre_output_only() -> Self {
        Self {
            mode: StreamCommitMode::PreOutputOnly,
            first_visible_grace: Duration::ZERO,
        }
    }
}

fn attempt_commit_policy(
    configured: StreamStartCommitPolicy,
    auto_retry: Option<&ProxyAutoRetry>,
) -> StreamStartCommitPolicy {
    match auto_retry {
        Some(retry) if retry.has_budget() => configured,
        Some(_) => configured.without_retry_budget(),
        None => StreamStartCommitPolicy::pre_output_only(),
    }
}

/// 预读阶段单个事件的分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamStartEventKind {
    /// 预读可以结束：正常完成、终态失败、或非消息输出项已完成。
    Terminal,
    /// 用户可见内容（正文/拒绝/音频/图片）：开始或继续首字提交宽限。
    Visible,
    /// 不可见阶段（推理、工具调用参数、工具项生命周期、未知事件）：继续缓冲。
    Hold,
}

/// 判断事件属于哪一类。默认「继续按住」：未知事件宁可多缓冲（最坏退化成
/// 接近整段缓冲），也不要把还能重试的窗口提前关掉；总长度仍受 8 MiB / 120 秒
/// 预读上限约束，不会无限期扣住响应。
///
/// `event` 应使用 data JSON 里的 `type`（没有时回退 SSE `event:` 名），与
/// `ResponsesSseTransformer` 的判定顺序保持一致。
fn stream_start_event_kind(
    block: &str,
    event: &str,
    mode: StreamCommitMode,
) -> StreamStartEventKind {
    // 只按住生命周期事件：第一个其它事件（含推理增量、失败事件）就结束预读。
    if mode == StreamCommitMode::PreOutputOnly {
        return if is_pre_output_stream_event(event) {
            StreamStartEventKind::Hold
        } else {
            StreamStartEventKind::Terminal
        };
    }
    if stream_event_is_retry_safe(block, event) {
        return StreamStartEventKind::Hold;
    }
    // 旧行为：任何不可安全重放的事件（正文、工具调用参数、图片等）都立即提交。
    if mode == StreamCommitMode::Immediate {
        return StreamStartEventKind::Terminal;
    }
    match event {
        "response.completed" | "response.failed" | "response.incomplete" | "error" => {
            return StreamStartEventKind::Terminal;
        }
        // 非消息输出项完成（function_call / custom_tool_call / web_search_call …）：
        // Codex 要等参数完整才会执行工具，此时提交没有可见延迟损失；后续事件
        // 按普通流式转发，也不再占用重试窗口。
        "response.output_item.done" => {
            let item_type = sse_block_json(block)
                .and_then(|json| {
                    json.pointer("/item/type")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_default();
            return if !item_type.is_empty() && item_type != "reasoning" && item_type != "message" {
                StreamStartEventKind::Terminal
            } else {
                StreamStartEventKind::Hold
            };
        }
        _ => {}
    }
    match event {
        // 正常流式上游会先发 delta；部分兼容上游只在 done 事件里带完整文本，
        // 这里也算可见输出，避免白等预读上限。
        "response.output_text.delta"
        | "response.output_text.done"
        | "response.refusal.delta"
        | "response.refusal.done"
        | "response.audio.delta"
        | "response.audio.done"
        | "response.audio.transcript.delta"
        | "response.audio.transcript.done"
        | "response.image_generation_call.partial_image" => StreamStartEventKind::Visible,
        _ => StreamStartEventKind::Hold,
    }
}

fn forward_replay_safe(prefix: Vec<u8>, first_output_at_ms: Option<u64>) -> StreamStartPeek {
    StreamStartPeek::Forward {
        prefix,
        first_output_at_ms,
    }
}

/// 预读 200 SSE 开头后的结果。
enum StreamStartPeek {
    /// 放行：`prefix` 是已经读出的字节，必须原样写给 Codex，剩余部分继续流式转发。
    Forward {
        prefix: Vec<u8>,
        first_output_at_ms: Option<u64>,
    },
    /// 收到终态失败（response.failed / incomplete / error），尚未提交给 Codex。
    ///
    /// 即使之前已经缓冲了可见输出（宽限窗口内），只要还没提交就仍可重试；
    /// 不能重试时把 `prefix` 和首字时间一起交回，避免请求日志把首字耗时
    /// 记成提交时刻。
    Failed {
        prefix: Vec<u8>,
        code: Option<String>,
        message: Option<String>,
        first_output_at_ms: Option<u64>,
    },
}

fn current_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// 响应生命周期事件：既没有内容，也不代表模型开始产出。官方后端在容量不足时
/// 先回 200 和 response.created/in_progress，再在流里发 response.failed
/// （Codex 映射为 server_overloaded）。这些事件留在预读缓冲里不影响正确性。
fn is_pre_output_stream_event(event: &str) -> bool {
    matches!(
        event,
        "response.created" | "response.in_progress" | "response.queued" | "response.metadata"
    )
}

/// 该事件是否还处于「可以安全重放」的阶段：没有给 Codex 看过可见内容。
///
/// 除了响应创建类事件，推理摘要与加密推理项也先按住——官方过载错误经常在
/// 模型思考阶段才返回；此时客户端还没收到正文，重放不会出现重复内容。
/// 可见正文/图片等由 [`stream_start_event_kind`] 单独判定，不再「一出现就放行」。
fn stream_event_is_retry_safe(block: &str, event: &str) -> bool {
    if is_pre_output_stream_event(event) {
        return true;
    }
    match event {
        "response.output_item.added" | "response.output_item.done" => sse_block_json(block)
            .and_then(|json| {
                json.pointer("/item/type")
                    .and_then(Value::as_str)
                    .map(|item_type| item_type == "reasoning")
            })
            .unwrap_or(false),
        "response.reasoning_summary_part.added"
        | "response.reasoning_summary_text.delta"
        | "response.reasoning_summary_text.done"
        | "response.reasoning_text.delta"
        | "response.reasoning_text.done" => true,
        "response.content_part.added" => sse_block_json(block)
            .and_then(|json| {
                json.pointer("/part/type")
                    .and_then(Value::as_str)
                    .map(|part_type| part_type.starts_with("reasoning"))
            })
            .unwrap_or(false),
        _ => false,
    }
}

/// 把上游过载错误规范成 Codex 能识别的 `response.failed` 事件。
///
/// 官方有时用 `error` 事件 + `server_is_overloaded`，Codex 只把它当普通流错误
/// （显示 stream disconnected 并走重连）。改写成 `response.failed` 且 code 使用
/// Codex 已登记过的 `server_overloaded`，客户端会按容量错误走自己的重试阶梯。
fn normalized_overload_failure_event(data_json: &Value) -> Option<String> {
    let (code, message) = (
        data_json
            .pointer("/error/code")
            .or_else(|| data_json.pointer("/response/error/code"))
            .and_then(Value::as_str),
        data_json
            .pointer("/error/message")
            .or_else(|| data_json.pointer("/response/error/message"))
            .and_then(Value::as_str),
    );
    let message = message.unwrap_or("Our servers are currently overloaded. Please try again later.");
    let response_id = data_json
        .pointer("/response/id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let payload = json!({
        "type": "response.failed",
        "response": {
            "id": response_id,
            "status": "failed",
            "error": {
                "code": "server_overloaded",
                "message": message,
            }
        }
    });
    let _ = code;
    Some(format!(
        "event: response.failed\ndata: {}\n\n",
        serde_json::to_string(&payload).ok()?
    ))
}

/// 把不可重试的策略拒绝（裸 `error` 事件 + cyber_policy 等 code）规范成
/// Codex 认作终态的 `response.failed` 事件（issue #3298）。
///
/// Codex 只把 `response.failed` / `response.incomplete` 当终态；裸 `error`
/// 事件会被当成网络断流（stream closed before response.completed）自动重试，
/// 而策略拒绝重试也不会成功，只会反复触发。只认明确的策略/审核类 code，
/// 另处理上游明确拒绝输入长度的错误，其它事件保持原样。
fn normalized_permanent_failure_event(data_json: &Value) -> Option<String> {
    let error = data_json.get("error")?;
    let code = error.get("code").and_then(Value::as_str).unwrap_or_default();
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let lowered = format!("{code} {message}").to_ascii_lowercase();
    let is_policy_rejection = lowered.contains("cyber_policy")
        || lowered.contains("cyber policy")
        || lowered.contains("content_policy")
        || lowered.contains("moderation");
    // 已超出窗口的同一份输入也不能靠重连恢复。仅匹配明确错误码，避免把
    // 过载、网关超时等可重试问题一并归为不可重试。
    let context_exceeded = matches!(
        code.to_ascii_lowercase().as_str(),
        "context_length_exceeded" | "max_context_length_exceeded" | "request_too_large"
    );
    if !is_policy_rejection && !context_exceeded {
        return None;
    }
    let response_id = data_json
        .pointer("/response/id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let payload = json!({
        "type": "response.failed",
        "response": {
            "id": response_id,
            "status": "failed",
            "error": error.clone(),
        }
    });
    Some(format!(
        "event: response.failed\ndata: {}\n\n",
        serde_json::to_string(&payload).ok()?
    ))
}

/// 从 response.failed / error 事件里提取 (code, message)，兼容几种常见包裹层级。
fn stream_failure_payload(block: &str) -> (Option<String>, Option<String>) {
    let mut data_parts = Vec::new();
    for line in block.lines() {
        if let Some(data) = strip_sse_field(line.trim_end_matches('\r'), "data") {
            data_parts.push(data);
        }
    }
    let data = data_parts.join("\n");
    let Ok(json) = serde_json::from_str::<Value>(data.trim()) else {
        return (None, None);
    };
    let error = json
        .get("response")
        .and_then(|response| response.get("error"))
        .or_else(|| json.get("error"));
    let code = error
        .and_then(|error| error.get("code").or_else(|| error.get("type")))
        .and_then(Value::as_str)
        .or_else(|| json.get("code").and_then(Value::as_str))
        .map(ToString::to_string);
    // 有的上游（如 xAI）把 `error` 直接写成字符串：这时它本身就是 message。
    let message = error
        .and_then(|error| error.as_str().or_else(|| error.get("message")?.as_str()))
        .or_else(|| json.get("message").and_then(Value::as_str))
        .map(ToString::to_string);
    (code, message)
}

/// 把流内失败事件的 code/message 压成一行，写进请求日志与错误原因。
fn stream_failure_detail(code: Option<&str>, message: Option<&str>) -> String {
    let message = message
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(|message| message.chars().take(200).collect::<String>());
    let mut parts = Vec::new();
    if let Some(code) = code.map(str::trim).filter(|code| !code.is_empty()) {
        parts.push(format!("code={code}"));
    }
    if let Some(message) = message {
        parts.push(format!("message={message}"));
    }
    parts.join("，")
}

/// 整段缓冲没有终态或预读期间首字前断流时记的失败码（#3563、#3716）。
const STREAM_INCOMPLETE_CODE: &str = "stream_incomplete";

/// 流内只重试断流、容量与过载错误。额度耗尽、登录失效即使带 overloaded 也不重试。
fn stream_failure_is_retryable(code: Option<&str>, message: Option<&str>) -> bool {
    if code.is_some_and(|c| c.trim().eq_ignore_ascii_case(STREAM_INCOMPLETE_CODE)) {
        return !failure_is_quota_or_auth(code, message);
    }
    stream_failure_is_overload(code, message)
}

// 断流可参与既有的预读重试判定，但不能把断流错误转译成 server_overloaded。
fn stream_failure_is_overload(code: Option<&str>, message: Option<&str>) -> bool {
    if failure_is_quota_or_auth(code, message) {
        return false;
    }
    let code = code.unwrap_or("").trim().to_ascii_lowercase();
    if code == STREAM_INCOMPLETE_CODE {
        return false;
    }
    // 官方至少见过两种拼法：server_overloaded 与 server_is_overloaded；
    // 其它上游也会用 capacity / overloaded / DeepSeek 的 insufficient_system_resource。
    if code.contains("overload")
        || code.contains("capacity")
        || matches!(
            code.as_str(),
            "server_overloaded" | "server_is_overloaded" | "insufficient_system_resource"
        )
    {
        return true;
    }
    let message = message.unwrap_or("").trim().to_ascii_lowercase();
    message.contains("selected model is at capacity")
        || message.contains("model is at capacity")
        || message.contains("at capacity")
        || message.contains("overloaded")
}

/// 预读 Responses 流开头：识别「200 + 流内 response.failed」的容量错误，
/// 并尽量推迟不可回滚的提交点，给代理重试多留窗口。
///
/// 提交时机：
/// - `streaming-legacy`：遇到第一个不可安全重放的事件立即提交（旧行为）；
/// - 推理、工具调用参数等不可见阶段一直按住，随时可以整体丢弃重发；
/// - 非消息输出项完成（例如 function_call 参数收齐）立即提交：Codex 本来就要
///   等参数完整才会执行工具，这里没有可见延迟；
/// - 第一段可见输出（正文/拒绝/音频/图片）后，再等
///   [`StreamStartCommitPolicy::first_visible_grace`]；窗口内遇到容量错误仍丢弃
///   重试，窗口到期才提交；
/// - response.completed、失败事件、EOF/读失败、8 MiB/120 秒上限都结束预读。
async fn peek_responses_stream_start(
    upstream: &mut reqwest::Response,
    policy: StreamStartCommitPolicy,
    live_request_id: Option<&str>,
) -> StreamStartPeek {
    let started = Instant::now();
    let mut buffered: Vec<u8> = Vec::new();
    let mut scanned = 0usize;
    let mut first_output_at_ms: Option<u64> = None;
    let mut visible_deadline: Option<Instant> = None;
    // 只在响应还没有产生内容时自动恢复断流。未知数据不能当作空响应重放。
    let mut lifecycle_only = true;
    loop {
        if buffered.len() > STREAM_RETRY_PEEK_MAX_BYTES {
            return forward_replay_safe(buffered, first_output_at_ms);
        }
        let now = Instant::now();
        if visible_deadline.is_some_and(|deadline| now >= deadline) {
            return forward_replay_safe(buffered, first_output_at_ms);
        }
        let remaining = STREAM_RETRY_PEEK_MAX_WAIT.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return forward_replay_safe(buffered, first_output_at_ms);
        }
        // 同时受预读总超时和首字提交宽限约束：宽限到期也要醒来提交，
        // 不能等上游再发 chunk 才检查。
        let wait = match visible_deadline {
            Some(deadline) => remaining.min(deadline.saturating_duration_since(now)),
            None => remaining,
        };
        let chunk = match tokio::time::timeout(wait, upstream.chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            // 只收到创建/排队事件就断开时，沿用已有避震预算与退避。不开避震、
            // 尚有未解析的残帧、已开始生成或只到达预读时限时，都不能据此重发。
            Ok(Ok(None)) | Ok(Err(_))
                if policy.mode != StreamCommitMode::PreOutputOnly
                    && lifecycle_only
                    && scanned == buffered.len() =>
            {
                return StreamStartPeek::Failed {
                    prefix: buffered,
                    code: Some(STREAM_INCOMPLETE_CODE.to_string()),
                    message: Some("upstream stream ended before first output".to_string()),
                    first_output_at_ms,
                };
            }
            Ok(Err(_)) => {
                // 此处已消费读错误，后续 bytes_stream 可能只见 EOF。只交付完整帧，
                // 避免转发层把传输中断的残帧当成正常 EOF 的末帧，也不重发。
                buffered.truncate(scanned);
                return forward_replay_safe(buffered, first_output_at_ms);
            }
            Ok(Ok(None)) | Err(_) => {
                return forward_replay_safe(buffered, first_output_at_ms);
            }
        };
        let mut resume = buffered.len().saturating_sub(2);
        buffered.extend_from_slice(&chunk);
        while let Some(boundary) = sse_repair::next_boundary(&mut buffered, scanned, &mut resume) {
            let block = String::from_utf8_lossy(&buffered[scanned..boundary]).into_owned();
            scanned = boundary;
            let Some(event) = sse_block_type(&block) else {
                lifecycle_only &= block.lines().all(|line| line.is_empty() || line.starts_with(':'));
                continue;
            };
            lifecycle_only &= is_pre_output_stream_event(&event);
            if first_output_at_ms.is_none() && !is_pre_output_stream_event(&event) {
                first_output_at_ms = Some(current_epoch_ms());
                // 请求日志的「首字耗时」仍按上游第一段输出计；预读可能还要
                // 继续按住一段时间，这里先让进行中的日志行看到首字。
                if let Some(id) = live_request_id {
                    crate::request_log::update_running_first_token(id);
                }
            }
            match stream_start_event_kind(&block, &event, policy.mode) {
                StreamStartEventKind::Terminal => {
                    if matches!(
                        event.as_str(),
                        "response.failed" | "response.incomplete" | "error"
                    ) {
                        let (code, message) = stream_failure_payload(&block);
                        return StreamStartPeek::Failed {
                            prefix: buffered,
                            code,
                            message,
                            first_output_at_ms,
                        };
                    }
                    return forward_replay_safe(buffered, first_output_at_ms);
                }
                StreamStartEventKind::Visible => {
                    if policy.first_visible_grace.is_zero() {
                        return forward_replay_safe(buffered, first_output_at_ms);
                    }
                    visible_deadline
                        .get_or_insert_with(|| Instant::now() + policy.first_visible_grace);
                }
                StreamStartEventKind::Hold => {}
            }
        }
    }
}

/// Responses 透传流中途读取失败且尚未送出终态事件时，合成标准 `response.failed` SSE 帧（#3952）。
pub(crate) fn synthetic_responses_stream_error_event(message: &str, code: &str) -> Vec<u8> {
    let mut output = String::new();
    push_sse(
        &mut output,
        "response.failed",
        json!({
            "type": "response.failed",
            "response": {
                "id": format!("resp_stream_error_{}", current_epoch_ms()),
                "object": "response",
                "status": "failed",
                "error": {
                    "code": code,
                    "type": code,
                    "message": message,
                }
            }
        }),
    );
    output.into_bytes()
}

#[derive(Debug, PartialEq, Eq)]
enum ChatStreamPeekBlock {
    /// 空行、SSE 注释、仅含 role/usage/空 delta 的预热帧：继续按住。
    PreOutput,
    /// 首段非空正文/推理/refusal/工具调用增量或正常 finish_reason：立即放行转发。
    Output,
    /// 尚未收到任何有效输出便遇到 `[DONE]`。
    DoneWithoutOutput,
    /// 流内错误事件或 `insufficient_system_resource` 终态失败。
    Failed {
        code: Option<String>,
        message: Option<String>,
    },
}

fn chat_delta_has_output(delta: &Value) -> bool {
    if chat_delta_reasoning_text(delta).is_some() {
        return true;
    }
    if let Some(content) = delta.get("content") {
        if let Some(text) = content.as_str() {
            if !text.is_empty() {
                return true;
            }
        } else if let Some(parts) = content.as_array() {
            for part in parts {
                if chat_content_part_thought_text(part).is_some()
                    || part
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.is_empty())
                    || (part.get("type").and_then(Value::as_str) != Some("text")
                        && !part.is_null()
                        && part.as_str().is_none_or(|text| !text.is_empty()))
                {
                    return true;
                }
            }
        }
    }
    if delta
        .get("refusal")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return true;
    }
    if delta
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty())
    {
        return true;
    }
    if delta.get("function_call").is_some_and(|v| !v.is_null())
        || delta.get("audio").is_some_and(|v| !v.is_null())
    {
        return true;
    }
    false
}

fn classify_chat_sse_block(block: &str) -> ChatStreamPeekBlock {
    if let Some(frames) = sse_repair::joined(block, false) {
        for frame in frames {
            let kind = classify_chat_sse_block(frame);
            if kind != ChatStreamPeekBlock::PreOutput {
                return kind;
            }
        }
        return ChatStreamPeekBlock::PreOutput;
    }
    if let Some((event, marker)) = split_joined_done(block, false) {
        let kind = classify_chat_sse_block(event);
        if kind != ChatStreamPeekBlock::PreOutput {
            return kind;
        }
        return classify_chat_sse_block(marker);
    }
    let mut event_name: Option<String> = None;
    let mut data_parts = Vec::new();
    for line in block.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(event) = strip_sse_field(line, "event") {
            event_name = Some(event.trim().to_string());
        }
        if let Some(data) = strip_sse_field(line, "data") {
            data_parts.push(data.to_string());
        }
    }
    if data_parts.is_empty() {
        return ChatStreamPeekBlock::PreOutput;
    }
    let data = data_parts.join("\n");
    let trimmed = data.trim();
    if trimmed == "[DONE]" {
        return ChatStreamPeekBlock::DoneWithoutOutput;
    }
    let Ok(chunk) = serde_json::from_str::<Value>(trimmed) else {
        // 无法解析的未知帧不能当作空流重放，直接放行给转换器处理。
        return ChatStreamPeekBlock::Output;
    };
    if event_name.as_deref() == Some("error") || chunk.get("error").is_some_and(|e| !e.is_null()) {
        let (message, error_type) = extract_chat_sse_error(&chunk);
        let error = chunk.get("error").unwrap_or(&chunk);
        let code = error
            .get("code")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or(error_type);
        return ChatStreamPeekBlock::Failed {
            code,
            message: Some(message),
        };
    }
    if let Some(choices) = chunk.get("choices").and_then(Value::as_array) {
        for choice in choices {
            if let Some(finish_reason) = choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if finish_reason == "insufficient_system_resource" {
                    return ChatStreamPeekBlock::Failed {
                        code: Some(finish_reason.to_string()),
                        message: Some("上游推理资源不足，响应未完成".to_string()),
                    };
                }
                return ChatStreamPeekBlock::Output;
            }
            if choice.get("delta").is_some_and(chat_delta_has_output)
                || choice.get("message").is_some_and(chat_delta_has_output)
            {
                return ChatStreamPeekBlock::Output;
            }
        }
    }
    ChatStreamPeekBlock::PreOutput
}

/// 轻量预读 Chat Completions SSE 开头（#3952）：
/// 仅在首段非空正文/推理/工具调用增量或终态事件到达前暂存字节，
/// 让 HTTP 200 后立刻发生 TCP/TLS 断流或首字前过载错误的候选可以安全切换或退避重试。
async fn peek_chat_stream_start(
    upstream: &mut reqwest::Response,
    live_request_id: Option<&str>,
) -> StreamStartPeek {
    let started = Instant::now();
    let mut buffered: Vec<u8> = Vec::new();
    let mut scanned = 0usize;
    let mut first_output_at_ms: Option<u64> = None;
    loop {
        if buffered.len() > STREAM_RETRY_PEEK_MAX_BYTES {
            return forward_replay_safe(buffered, first_output_at_ms);
        }
        let remaining = STREAM_RETRY_PEEK_MAX_WAIT.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return forward_replay_safe(buffered, first_output_at_ms);
        }
        let chunk = match tokio::time::timeout(remaining, upstream.chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => {
                let trailing = buffered[scanned..].trim_ascii();
                // 兼容部分忽略 stream=true 直接回单帧 JSON 的上游。
                if trailing.starts_with(b"{")
                    && let Ok(parsed) = serde_json::from_slice::<Value>(trailing)
                {
                    if parsed.get("error").is_some_and(|e| !e.is_null()) {
                        let (message, error_type) = extract_chat_sse_error(&parsed);
                        let code = parsed
                            .get("error")
                            .and_then(|e| e.get("code"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                            .or(error_type);
                        return StreamStartPeek::Failed {
                            prefix: buffered,
                            code,
                            message: Some(message),
                            first_output_at_ms,
                        };
                    }
                    if parsed.get("choices").is_some() {
                        return forward_replay_safe(buffered, first_output_at_ms);
                    }
                }
                if !trailing.is_empty() {
                    let block = String::from_utf8_lossy(&buffered[scanned..]).into_owned();
                    match classify_chat_sse_block(&block) {
                        ChatStreamPeekBlock::Output => {
                            if first_output_at_ms.is_none() {
                                first_output_at_ms = Some(current_epoch_ms());
                                if let Some(id) = live_request_id {
                                    crate::request_log::update_running_first_token(id);
                                }
                            }
                            return forward_replay_safe(buffered, first_output_at_ms);
                        }
                        ChatStreamPeekBlock::Failed { code, message } => {
                            return StreamStartPeek::Failed {
                                prefix: buffered,
                                code,
                                message,
                                first_output_at_ms,
                            };
                        }
                        ChatStreamPeekBlock::PreOutput
                        | ChatStreamPeekBlock::DoneWithoutOutput => {}
                    }
                }
                return StreamStartPeek::Failed {
                    prefix: buffered,
                    code: Some(STREAM_INCOMPLETE_CODE.to_string()),
                    message: Some("upstream stream ended before first output".to_string()),
                    first_output_at_ms,
                };
            }
            Ok(Err(error)) => {
                return StreamStartPeek::Failed {
                    prefix: buffered,
                    code: Some(STREAM_INCOMPLETE_CODE.to_string()),
                    message: Some(format!(
                        "upstream stream read failed before first output: {error}"
                    )),
                    first_output_at_ms,
                };
            }
            Err(_) => {
                return forward_replay_safe(buffered, first_output_at_ms);
            }
        };
        let mut resume = buffered.len().saturating_sub(2);
        buffered.extend_from_slice(&chunk);
        while let Some(boundary) = sse_repair::next_boundary(&mut buffered, scanned, &mut resume) {
            let block = String::from_utf8_lossy(&buffered[scanned..boundary]).into_owned();
            scanned = boundary;
            match classify_chat_sse_block(&block) {
                ChatStreamPeekBlock::PreOutput => {}
                ChatStreamPeekBlock::Output => {
                    if first_output_at_ms.is_none() {
                        first_output_at_ms = Some(current_epoch_ms());
                        if let Some(id) = live_request_id {
                            crate::request_log::update_running_first_token(id);
                        }
                    }
                    return forward_replay_safe(buffered, first_output_at_ms);
                }
                ChatStreamPeekBlock::DoneWithoutOutput => {
                    return StreamStartPeek::Failed {
                        prefix: buffered,
                        code: Some(STREAM_INCOMPLETE_CODE.to_string()),
                        message: Some(
                            "upstream stream ended with [DONE] before first output".to_string(),
                        ),
                        first_output_at_ms,
                    };
                }
                ChatStreamPeekBlock::Failed { code, message } => {
                    return StreamStartPeek::Failed {
                        prefix: buffered,
                        code,
                        message,
                        first_output_at_ms,
                    };
                }
            }
        }
    }
}

/// 采集开启时，在发往上游前记录 protocol_proxy 出站请求体与脱敏后的 URL（#3933）。
fn record_proxy_outbound_capture(
    live_request_id: Option<&str>,
    endpoint: &str,
    wire_api: UpstreamWireApi,
    relay: &crate::settings::RelayProfile,
    fallback_model: &str,
    upstream_body: &Value,
) {
    if !crate::gateway::capture::is_enabled() {
        return;
    }
    let Some(id) = live_request_id else {
        return;
    };
    let upstream_model = upstream_body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or(fallback_model);
    if let Ok(bytes) = serde_json::to_vec(upstream_body) {
        crate::gateway::capture::record_outbound(
            id,
            endpoint,
            upstream_wire_api_label(wire_api),
            &relay.id,
            &relay.name,
            upstream_model,
            &bytes,
        );
    }
}

/// 请求日志里使用的上游协议名。
fn upstream_wire_api_label(api: UpstreamWireApi) -> &'static str {
    match api {
        UpstreamWireApi::Responses => "responses",
        UpstreamWireApi::ChatCompletions => "chatCompletions",
        UpstreamWireApi::AnthropicMessages => "anthropicMessages",
        UpstreamWireApi::Gemini => "gemini",
        UpstreamWireApi::AudioTranscriptions => "audioTranscriptions",
        UpstreamWireApi::ImageGenerations => "imageGenerations",
        UpstreamWireApi::ImageEdits => "imageEdits",
    }
}

const MAX_NATIVE_COMPACTION_PROBE_BODY_BYTES: usize = 32 * 1024 * 1024;
const THINK_OPEN_TAG: &str = "<think>";
const THINK_CLOSE_TAG: &str = "</think>";
const EXTRA_CHAT_PASSTHROUGH_FIELDS: &[&str] = &[
    "frequency_penalty",
    "logit_bias",
    "logprobs",
    "metadata",
    "n",
    "presence_penalty",
    "response_format",
    "seed",
    "service_tier",
    "stop",
    "stream_options",
    "top_logprobs",
    "user",
];
const ERROR_BODY_PREVIEW_LIMIT: usize = 1024;

pub(crate) fn exec_retry_after_duration(
    headers: &reqwest::header::HeaderMap,
    now: SystemTime,
) -> Option<Duration> {
    let value = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let retry_at = httpdate::parse_http_date(value).ok()?;
    Some(retry_at.duration_since(now).unwrap_or_default())
}

/// codex v2 远程压缩请求在 input 末尾携带的控制 item（openai/codex compact_remote_v2）。
const COMPACTION_TRIGGER_TYPE: &str = "compaction_trigger";
/// codex 期望响应里恰好包含一个的压缩结果 item，`encrypted_content` 只透传不校验。
const COMPACTION_OUTPUT_TYPE: &str = "compaction";
/// 本地摘要的持久化格式标识；原生 encrypted_content 不使用这个命名空间。
/// 后缀为 JSON string，不依赖客户端可能丢弃的 item id 或额外字段。
const LOCAL_COMPACTION_PREFIX: &str = "codexplusplus:summary:v1:";
/// 本地代理生成摘要时注入的 user 指令（对齐 openai/codex prompts/templates/compact/prompt.md）。
/// Codex 内联压缩发的也是这段，网关按它认压缩请求（见 [`is_inline_compaction_request`]）。
pub const COMPACTION_SUMMARY_INSTRUCTION: &str = "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task.\n\nInclude:\n- Current progress and key decisions made\n- Important context, constraints, or user preferences\n- What remains to be done (clear next steps)\n- Any critical data, examples, or references needed to continue\n\nBe concise, structured, and focused on helping the next LLM seamlessly continue the work.";
/// 历史回放时 `compaction` item 展开成的文本前缀（对齐 codex SUMMARY_PREFIX 语义）。
const COMPACTION_REPLAY_PREFIX: &str = "Another language model started to solve this problem and produced a summary of its thinking process. Here is the summary produced by the other language model:\n";

/// 请求日志建好后，响应侧不再需要整份历史。上游、重试和请求中间件仍从原文取数。
/// 保留工具发现结果、压缩标记和响应中间件的最后一条用户文本及 inputItems。
pub(crate) fn trim_response_context(request: &mut Value) {
    let Some(input) = request.get_mut("input") else { return };
    let Some(items) = input.as_array_mut() else {
        // 非数组输入不参与工具还原，request_summary 对它也不提取历史。
        *input = Value::Null;
        return;
    };
    let mut found_user = false;
    for item in items.iter_mut().rev() {
        let last_user = !found_user && item.get("role").and_then(Value::as_str) == Some("user");
        found_user |= last_user;
        if matches!(
            item.get("type").and_then(Value::as_str),
            Some("tool_search_output" | COMPACTION_TRIGGER_TYPE)
        ) {
            continue;
        }
        if last_user {
            if let Some(blocks) = item.get_mut("content").and_then(Value::as_array_mut) {
                blocks.retain(|block| block.get("text").is_some_and(Value::is_string));
            }
        } else {
            // 保持项数，不让中间件观察到的 inputItems 发生变化。
            *item = Value::Null;
        }
    }
}

/// 判断 Responses 请求体是否为 codex v2 远程压缩请求。
/// 当前 Codex 把 trigger 追加在 input 末尾；这里仍接受任意位置，避免漏检。
pub fn request_has_compaction_trigger(body: &Value) -> bool {
    body.get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.get("type").and_then(Value::as_str) == Some(COMPACTION_TRIGGER_TYPE)
            })
        })
}

/// Codex 自己的内联压缩请求（非 OpenAI 供应商时）：普通 `/responses` 请求，
/// 末尾是压缩提示词（或 turn 元数据标明 `request_kind: compaction`）。答复是普通的文字摘要。
pub fn is_inline_compaction_request(body: &Value) -> bool {
    !request_has_compaction_trigger(body)
        && local_compaction::is_summary_request(body, COMPACTION_SUMMARY_INSTRUCTION)
}

/// input 里是否有上游签发的原生压缩项（不是 Codex++ 本地摘要）：这种密文只有签发它的那家读得懂。
pub fn input_has_upstream_compaction(body: &Value) -> bool {
    let upstream = |item: &Value| {
        item.get("type").and_then(Value::as_str) == Some(COMPACTION_OUTPUT_TYPE)
            && expand_compaction_item(item).is_none()
    };
    match body.get("input") {
        Some(Value::Array(items)) => items.iter().any(upstream),
        Some(input @ Value::Object(_)) => upstream(input),
        _ => false,
    }
}

/// 从请求 input 中剥离全部 compaction_trigger 控制项。
/// 只在确认上游没有原生 compaction 项、需要改写成普通摘要时使用。
fn strip_compaction_trigger(mut body: Value) -> Value {
    if let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) {
        items.retain(|item| {
            item.get("type").and_then(Value::as_str) != Some(COMPACTION_TRIGGER_TYPE)
        });
    }
    body
}

/// 把压缩摘要请求改写成上游能理解的普通生成请求：
/// - input 末尾注入 user 摘要指令；
/// - tools/parallel_tool_calls 清空，避免摘要阶段触发工具调用；
/// - 移除 tool_choice：无工具时传 `tool_choice: "none"` 无语义，且会被按字段筛选上游的聚合中转当成能力约束而 404（#3395）。
///   若后续 `ensure_web_search_tool_for_history` 补回 `web_search` 声明，它内部会自行设回 `"none"`。
fn rewrite_request_for_compaction(mut body: Value) -> Value {
    if let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) {
        items.push(json!({
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": COMPACTION_SUMMARY_INSTRUCTION }]
        }));
    }
    body["tools"] = json!([]);
    if let Some(object) = body.as_object_mut() {
        object.remove("tool_choice");
    }
    body["parallel_tool_calls"] = json!(false);
    body
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatReasoningStyle {
    Default,
    DeepSeek,
    LowHigh,
    OpenRouter,
    Thinking,
    EnableThinking,
    ReasoningSplit,
}

#[derive(Debug, Clone, Default)]
struct CodexToolContext {
    custom_tools: BTreeMap<String, CodexCustomToolSpec>,
    function_tools: BTreeMap<String, CodexFunctionToolSpec>,
    has_custom_tools: bool,
    has_namespace_tools: bool,
    /// 只用于拒绝模型虚构的已移除原生调用，不参与客户端工具映射。
    rejected_native_search: BTreeSet<String>,
}

#[derive(Debug, Clone)]
struct CodexCustomToolSpec {
    openai_name: String,
    kind: CodexCustomToolKind,
}

#[derive(Debug, Clone, Default)]
struct CodexFunctionToolSpec {
    namespace: String,
    name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexCustomToolKind {
    Raw,
    ApplyPatch,
    BuiltIn,
    /// Codex 的 tool_search 工具（MCP 延迟加载检索，execution: client）。
    ToolSearch,
}

impl Default for CodexCustomToolKind {
    fn default() -> Self {
        Self::Raw
    }
}

impl CodexToolContext {
    fn is_custom_tool_proxy(&self, upstream_name: &str) -> bool {
        self.custom_tools.contains_key(upstream_name)
    }

    fn is_tool_search_proxy(&self, upstream_name: &str) -> bool {
        self.custom_tools.get(upstream_name).map(|spec| spec.kind)
            == Some(CodexCustomToolKind::ToolSearch)
    }

    /// 上游把 codex 的原生 `web_search` 工具当成普通自定义工具回传时，中转层
    /// 此前一律产出 `custom_tool_call`，而客户端只认 `web_search_call`
    /// （issue #1209 / #586：web_search 被错译成 custom_tool_call 后，客户端
    /// 拿不到搜索结果，表现为「工具调用后无反应」或上游报 tool 名不识别）。
    fn is_builtin_web_search_proxy(&self, upstream_name: &str) -> bool {
        self.rejected_native_search.contains(upstream_name) || self.custom_tools.get(upstream_name).is_some_and(|spec| {
            spec.kind == CodexCustomToolKind::BuiltIn && spec.openai_name == "web_search"
        })
    }

    fn original_custom_tool_name(&self, upstream_name: &str) -> String {
        self.custom_tools
            .get(upstream_name)
            .map(|spec| spec.openai_name.clone())
            .unwrap_or_else(|| upstream_name.to_string())
    }

    fn openai_name_for_function_tool(&self, upstream_name: &str) -> (String, String) {
        let Some(spec) = self.function_tools.get(upstream_name) else {
            return (upstream_name.to_string(), String::new());
        };
        let name = if spec.name.is_empty() {
            upstream_name.to_string()
        } else {
            spec.name.clone()
        };
        (name, spec.namespace.clone())
    }
}

pub fn local_responses_proxy_base_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/v1")
}

#[derive(Debug)]
pub(crate) struct UnsupportedEncryptedAgentContent;

impl std::fmt::Display for UnsupportedEncryptedAgentContent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "unsupported_encrypted_agent_content: Chat Completions 上游无法处理加密的 agent 消息内容，请使用支持该协议的 Responses 上游"
        )
    }
}

impl std::error::Error for UnsupportedEncryptedAgentContent {}

impl UnsupportedEncryptedAgentContent {
    pub(crate) fn response_body(&self) -> Value {
        json!({"error":{
            "type":"invalid_request_error",
            "code":"unsupported_encrypted_agent_content",
            "param":"input",
            "message":self.to_string()
        }})
    }
}

#[derive(Debug)]
pub(crate) struct UnsupportedNativeWebSearch;

impl std::fmt::Display for UnsupportedNativeWebSearch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "unsupported_native_web_search: Chat 路由不执行服务端原生搜索，请使用客户端搜索工具或支持原生搜索的 Responses 上游"
        )
    }
}

impl std::error::Error for UnsupportedNativeWebSearch {}

impl UnsupportedNativeWebSearch {
    pub(crate) fn response_body(&self) -> Value {
        json!({"error": {
            "type": "invalid_request_error", "code": "unsupported_native_web_search",
            "param": "tool_choice", "message": self.to_string()
        }})
    }
}

/// 附件尚无 Chat 映射，必须在任何上游发送之前明确拒绝。
#[derive(Debug)]
pub(crate) struct UnsupportedInputFile {
    param: String,
}

impl std::fmt::Display for UnsupportedInputFile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Chat/Anthropic 转换不支持 input_file 附件，请使用支持附件的 Responses 上游"
        )
    }
}

impl std::error::Error for UnsupportedInputFile {}

impl UnsupportedInputFile {
    pub(crate) fn response_body(&self) -> Value {
        json!({"error":{"type":"invalid_request_error", "code":"unsupported_input_file",
            "param":self.param, "message":self.to_string()}})
    }
}

fn validate_chat_attachments(body: &Value) -> anyhow::Result<()> {
    fn content(value: &Value, path: &str) -> anyhow::Result<()> {
        if value.get("type").and_then(Value::as_str) == Some("input_file") {
            return Err(UnsupportedInputFile {
                param: path.to_string(),
            }
            .into());
        }
        if let Some(parts) = value.as_array() {
            for (index, part) in parts.iter().enumerate() {
                if part.get("type").and_then(Value::as_str) == Some("input_file") {
                    return Err(UnsupportedInputFile {
                        param: format!("{path}[{index}]"),
                    }
                    .into());
                }
            }
        }
        Ok(())
    }
    fn item(value: &Value, path: &str) -> anyhow::Result<()> {
        content(value, path)?;
        let kind = value.get("type").and_then(Value::as_str);
        if matches!(kind, None | Some("message" | "agent_message")) {
            if let Some(parts) = value.get("content") {
                content(parts, &format!("{path}.content"))?;
            }
        } else if kind == Some("function_call_output") {
            if let Some(parts) = value.get("output") {
                content(parts, &format!("{path}.output"))?;
            }
        }
        Ok(())
    }
    if let Some(input) = body.get("input") {
        if let Some(items) = input.as_array() {
            for (index, value) in items.iter().enumerate() {
                item(value, &format!("input[{index}]"))?;
            }
        } else {
            item(input, "input")?;
        }
    }
    Ok(())
}
fn remove_unsupported_native_search(body: &mut Value) -> anyhow::Result<()> {
    let choice = body.get("tool_choice");
    if choice
        .and_then(|choice| choice.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| matches!(kind, "web_search" | "web_search_preview"))
    {
        return Err(UnsupportedNativeWebSearch.into());
    }
    let required = choice.and_then(Value::as_str) == Some("required");
    let choice_search_name = choice
        .filter(|value| chat_function_namespace(value).is_empty())
        .and_then(chat_function_name)
        .filter(|name| matches!(*name, "web_search" | "web_search_preview"))
        .map(str::to_string);
    let mut clear_dangling_choice = false;
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        let before = tools.len();
        // 同名 function/custom 和命名空间工具由客户端执行，必须保留。
        tools.retain(|tool| {
            !matches!(
                tool.get("type").and_then(Value::as_str),
                Some("web_search" | "web_search_preview")
            )
        });
        if before != tools.len() && required && tools.is_empty() {
            return Err(UnsupportedNativeWebSearch.into());
        }
        // 若 tool_choice 指向被剔除的 web_search 函数，同步清除以免悬空引用（#3408）。
        if before != tools.len() {
            if let Some(target_name) = choice_search_name.as_deref() {
                if !tools
                    .iter()
                    .any(|tool| chat_function_name(tool) == Some(target_name))
                {
                    clear_dangling_choice = true;
                }
            }
        }
    }
    if clear_dangling_choice {
        if let Some(object) = body.as_object_mut() {
            object.remove("tool_choice");
        }
    }
    Ok(())
}

fn request_has_native_web_search(body: &Value) -> bool {
    body.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| {
            tools.iter().any(|tool| {
                matches!(
                    tool.get("type").and_then(Value::as_str),
                    Some("web_search" | "web_search_preview")
                )
            })
        })
        || matches!(
            body.pointer("/tool_choice/type").and_then(Value::as_str),
            Some("web_search" | "web_search_preview")
        )
}

pub fn responses_to_chat_completions(body: Value) -> anyhow::Result<Value> {
    responses_to_chat_completions_with_options(body, false)
}

pub fn responses_to_chat_completions_with_options(
    body: Value,
    standard: bool,
) -> anyhow::Result<Value> {
    responses_to_chat_completions_with_context(body, standard, false, false, false, false)
}

/// 按真实供应商上下文转换。HY4 的 `none/high` 上限只在 OpenCode Go 上成立，
/// 不能仅凭模型名影响其它供应商；Copilot 订阅的 `/chat/completions` 严格遵守标准 OpenAI
/// 形状，不接受 `thinking` / `reasoning_content` / `strict: false` / `xhigh`（#3408）。
pub fn responses_to_chat_completions_for_relay(
    body: Value,
    relay: &crate::settings::RelayProfile,
) -> anyhow::Result<Value> {
    responses_to_chat_completions_for_relay_with_web_search(body, relay, false)
}

pub fn responses_to_chat_completions_for_relay_with_web_search(
    body: Value,
    relay: &crate::settings::RelayProfile,
    execute_web_search: bool,
) -> anyhow::Result<Value> {
    let is_copilot =
        crate::gateway::accounts::relay_account_kind(relay).as_deref() == Some("copilot");
    responses_to_chat_completions_with_context(
        body,
        relay.standard_openai_protocol || is_copilot,
        crate::gateway::opencode::is_go_relay(relay),
        upstream_needs_bare_base64_images(relay),
        is_copilot,
        execute_web_search,
    )
}

fn web_search_execution_enabled(
    settings: &crate::settings::BackendSettings,
    relay: &crate::settings::RelayProfile,
    request_json: &Value,
    request_path: &str,
) -> bool {
    settings.enhancements_enabled
        && settings.web_search.enabled
        && relay.protocol == RelayProtocol::ChatCompletions
        && request_has_native_web_search(request_json)
        && !request_has_compaction_trigger(request_json)
        && !is_responses_compact_proxy_path(request_path)
}

pub(crate) fn responses_to_chat_completions_with_web_search(
    body: Value,
    standard: bool,
    execute_web_search: bool,
) -> anyhow::Result<Value> {
    responses_to_chat_completions_with_context(
        body,
        standard,
        false,
        false,
        false,
        execute_web_search,
    )
}

/// 按真实供应商上下文转换。HY4 的 `none/high` 上限只在 OpenCode Go 上成立，
/// 不能仅凭模型名影响其它供应商。
fn responses_to_chat_completions_with_context(
    mut body: Value,
    standard: bool,
    opencode_go_hy4_reasoning: bool,
    bare_base64_images: bool,
    copilot_chat: bool,
    execute_web_search: bool,
) -> anyhow::Result<Value> {
    if !execute_web_search {
        remove_unsupported_native_search(&mut body)?;
    }
    validate_chat_attachments(&body)?;
    expand_local_compaction_history(&mut body);
    // #3106：剩下的是原生上游签发的加密压缩项，Chat 协议无法表达，换成占位说明，其余历史照常转换。
    // 代理入口已按候选决定过是切换还是降级（见 open_responses_proxy_request_once），这里兜底。
    degrade_native_compaction_history(&mut body);
    // #3288：上一家 Responses 上游签发的加密 agent 消息，Chat 协议同样无法表达，
    // 与加密压缩项一致换成占位说明继续对话；已确认明文形态的片段仍按文本透传。
    degrade_unreadable_encrypted_agent_history(&mut body);
    // agent_message 的 encrypted_content 片段在 multi_agent v2 里实际承载明文任务；
    // 转换时按文本透传，opaque 内容则明确失败，避免静默发空任务。
    let mut result = json!({});

    if let Some(model) = body.get("model") {
        result["model"] = model.clone();
    }

    let mut messages = Vec::new();
    if let Some(instructions) = body.get("instructions") {
        let text = instruction_text(instructions);
        if !text.is_empty() {
            messages.push(json!({ "role": "system", "content": text }));
        }
    }

    if let Some(input) = body.get("input") {
        append_responses_input(input, &mut messages)?;
    }
    // 必须在 enforce_tool_call_pairing 之前：配对一旦被错误摘除就无法恢复。
    relocate_interleaved_non_tool_messages(&mut messages);
    enforce_tool_call_pairing(&mut messages);
    // 配对判定之后仍有无主 tool 消息（上游会直接 400），降级成 user 保住内容。
    degrade_unpaired_tool_messages(&mut messages);
    // 必须在 enforce_tool_call_pairing 之后：它依赖 tool 消息的连续性，
    // 而这一步会往中间插入 user 消息。
    relocate_tool_output_images(&mut messages);
    if copilot_chat {
        // Copilot CAPI `/chat/completions` 是严格 OpenAI 协议，不接受 DeepSeek 的 `reasoning_content`（#3408）。
        for message in &mut messages {
            if let Some(object) = message.as_object_mut() {
                object.remove("reasoning_content");
            }
        }
    } else {
        ensure_tool_call_reasoning_content(&mut messages);
    }
    normalize_chat_messages(&mut messages);
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    if bare_base64_images {
        strip_image_data_url_prefixes(&mut messages);
    }
    let messages = collapse_system_messages_to_head(messages);
    result["messages"] = json!(messages);
    if let Some(value) = body.get("max_output_tokens") {
        result[chat_output_limit_field(model)] = value.clone();
    }
    if let Some(value) = body.get("max_tokens") {
        result["max_tokens"] = value.clone();
    }
    if let Some(value) = body.get("max_completion_tokens") {
        result["max_completion_tokens"] = value.clone();
    }

    for key in ["temperature", "top_p", "stream"] {
        if let Some(value) = body.get(key) {
            result[key] = value.clone();
        }
    }
    if body.get("stream").and_then(Value::as_bool).unwrap_or(false) {
        let mut stream_options = body
            .get("stream_options")
            .cloned()
            .unwrap_or_else(|| json!({}));
        stream_options["include_usage"] = json!(true);
        result["stream_options"] = stream_options;
    }

    apply_chat_reasoning_options(
        &mut result,
        &body,
        model,
        standard,
        opencode_go_hy4_reasoning,
    );
    if copilot_chat {
        // Copilot `/chat/completions` 不支持 `max`/`xhigh`/`minimal` 等扩展 effort 值，收敛到标准三档（#3408）。
        if let Some(effort) = result
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            match effort.to_ascii_lowercase().as_str() {
                "max" | "xhigh" | "persistent" => result["reasoning_effort"] = json!("high"),
                "minimal" => result["reasoning_effort"] = json!("low"),
                _ => {}
            }
        }
    }

    let ChatToolProjection {
        context: tool_context,
        tools: converted,
    } = chat_tool_projection(&body, execute_web_search);
    // Codex 客户端把 tool_search 命中的 MCP 命名空间挂在历史里的 tool_search_output
    // item 上，却不会把它们提升进下一轮请求的 tools 数组。这里补上这一跳：先登记进
    // tool context（模型调用回来时才能还原 namespace），再用既有 namespace 链路展开
    // 成 mcp__<server>__<tool>，否则上游只看到命名空间外壳，调不到内层工具。
    let mut has_chat_tools = false;
    if !converted.is_empty() {
        has_chat_tools = true;
        let mut tools = converted;
        // Gemini 的 function_declarations 只接受字符串枚举值：Codex 工具 schema
        // 里出现 `enum: [true, false]` 这类布尔/数字值时会整轮 400
        // （`enum[0] (TYPE_STRING)`，issue #2404）。只对 Gemini 系上游改写，
        // 其他上游保持原始 JSON Schema 语义。
        if upstream_requires_string_enums(model) {
            for tool in tools.iter_mut() {
                coerce_enum_values_to_strings(tool);
            }
        }
        if copilot_chat {
            // Copilot 上非 OpenAI 后端（如 Gemini）会对 `function.strict: false` 严格校验报错（#3408）。
            for tool in tools.iter_mut() {
                if let Some(function) = tool.get_mut("function").and_then(Value::as_object_mut) {
                    if function.get("strict").and_then(Value::as_bool) == Some(false) {
                        function.remove("strict");
                    }
                }
            }
        }
        result["tools"] = json!(tools);
    }

    if has_chat_tools {
        if let Some(tool_choice) = body
            .get("tool_choice")
            .and_then(|value| {
                responses_tool_choice_to_chat(value, &tool_context, execute_web_search)
            })
        {
            result["tool_choice"] = tool_choice;
        }
        if execute_web_search {
            // 服务端搜索由代理二段编排执行；同轮混入客户端工具会破坏 tool_call
            // 配对。禁用并行工具调用，降低上游一次返回混合 tool_calls 的概率。
            result["parallel_tool_calls"] = json!(false);
        } else if let Some(value) = body.get("parallel_tool_calls") {
            result["parallel_tool_calls"] = value.clone();
        }
    }

    apply_chat_response_format(&mut result, &body, model);

    for key in EXTRA_CHAT_PASSTHROUGH_FIELDS {
        if *key == "stream_options" && result.get("stream_options").is_some() {
            continue;
        }
        if let Some(value) = body.get(*key) {
            result[*key] = value.clone();
        }
    }

    Ok(result)
}

/// 把 Responses API 的 `text.format`（如 Codex 26.1201+ 起名/摘要请求必带的 `json_schema`）
/// 映射到 Chat Completions 的 `response_format`（#3640）。
///
/// DeepSeek 官方 `/chat/completions` 不支持 `response_format.type = "json_schema"`，
/// 只认 `json_object` 且要求消息体包含 `json` 字样：这里自动降级为 `json_object`，
/// 并把 JSON Schema 约束拼进开头 system 消息，保证上游稳定吐出合法结构化 JSON。
fn apply_chat_response_format(result: &mut Value, body: &Value, model: &str) {
    if body.get("response_format").is_some() || result.get("response_format").is_some() {
        return;
    }
    let Some(format) = body.pointer("/text/format").and_then(Value::as_object) else {
        return;
    };
    let kind = format
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let is_deepseek = model.to_ascii_lowercase().contains("deepseek");

    match kind {
        "json_object" => {
            result["response_format"] = json!({ "type": "json_object" });
            if is_deepseek && !chat_messages_mention_json(result) {
                append_chat_system_instruction(result, "Output a valid JSON object.");
            }
        }
        "json_schema" => {
            let Some(schema) = format.get("schema") else {
                return;
            };
            if is_deepseek {
                result["response_format"] = json!({ "type": "json_object" });
                let schema_text = serde_json::to_string(schema).unwrap_or_default();
                append_chat_system_instruction(
                    result,
                    &format!(
                        "Output ONLY a valid JSON object strictly conforming to this JSON Schema (no markdown fences or extra text):\n{schema_text}"
                    ),
                );
            } else {
                let mut json_schema = serde_json::Map::new();
                let name = format
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("response_schema");
                json_schema.insert("name".to_string(), json!(name));
                json_schema.insert("schema".to_string(), schema.clone());
                if let Some(strict) = format.get("strict").and_then(Value::as_bool) {
                    json_schema.insert("strict".to_string(), json!(strict));
                }
                if let Some(description) = format
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    json_schema.insert("description".to_string(), json!(description));
                }
                result["response_format"] = json!({
                    "type": "json_schema",
                    "json_schema": Value::Object(json_schema),
                });
            }
        }
        _ => {}
    }
}

fn chat_messages_mention_json(result: &Value) -> bool {
    let Some(messages) = result.get("messages").and_then(Value::as_array) else {
        return false;
    };
    messages.iter().any(|message| match message.get("content") {
        Some(Value::String(text)) => text.to_ascii_lowercase().contains("json"),
        Some(Value::Array(parts)) => parts.iter().any(|part| {
            part.get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.to_ascii_lowercase().contains("json"))
        }),
        _ => false,
    })
}

fn append_chat_system_instruction(result: &mut Value, instruction: &str) {
    let Some(messages) = result.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    if let Some(first) = messages.first_mut()
        && first.get("role").and_then(Value::as_str) == Some("system")
    {
        match first.get_mut("content") {
            Some(Value::String(text)) => {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(instruction);
                return;
            }
            Some(Value::Array(parts)) => {
                parts.push(json!({ "type": "text", "text": instruction }));
                return;
            }
            _ => {}
        }
    }
    messages.insert(0, json!({ "role": "system", "content": instruction }));
}

fn prompt_prefix_stabilizer_enabled(relay: &crate::settings::RelayProfile) -> bool {
    if crate::relay_features::stabilize_prompt_prefix(&relay.id) {
        return true;
    }
    let suffix = relay
        .id
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch.to_ascii_uppercase() } else { '_' })
        .collect::<String>();
    matches!(
        std::env::var(format!("CODEX_PLUS_STABILIZE_PROMPT_PREFIX_{suffix}"))
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1" | "true" | "yes" | "on")
    )
}

const IMAGE_RESIZE_NOTICE_OPEN: &str = "<image_resize_notice>";
const IMAGE_RESIZE_NOTICE_CLOSE: &str = "</image_resize_notice>";

/// 清理完整 notice 与跨字段残片。完整块保持周围字节不变；孤儿开始标签会吞掉
/// 其后的残片，孤儿结束标签会丢掉它之前的残片，避免客户端轮间重写把漂移字节
/// 固化进前缀（#2448）。
fn strip_notice_blocks_in_text(text: &str) -> (String, bool, bool) {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    let mut removed = false;
    let mut unpaired = false;

    loop {
        let open_at = rest.find(IMAGE_RESIZE_NOTICE_OPEN);
        let close_at = rest.find(IMAGE_RESIZE_NOTICE_CLOSE);
        let first_is_open = match (open_at, close_at) {
            (None, None) => {
                output.push_str(rest);
                break;
            }
            (Some(open), Some(close)) => close >= open,
            (Some(_), None) => true,
            (None, Some(_)) => false,
        };

        if first_is_open {
            let open = open_at.expect("open marker must exist");
            match close_at {
                Some(close) if close > open => {
                    output.push_str(&rest[..open]);
                    rest = &rest[close + IMAGE_RESIZE_NOTICE_CLOSE.len()..];
                    removed = true;
                }
                _ => {
                    output.push_str(&rest[..open]);
                    output.push_str(&rest[open + IMAGE_RESIZE_NOTICE_OPEN.len()..]);
                    removed = true;
                    unpaired = true;
                    break;
                }
            }
        } else {
            let close = close_at.expect("close marker must exist");
            output.push_str(&rest[..close]);
            rest = &rest[close + IMAGE_RESIZE_NOTICE_CLOSE.len()..];
            removed = true;
            unpaired = true;
        }
    }

    (output, removed, unpaired)
}

/// 只清理指令与用户消息中的客户端 notice；工具结果和模型输出可能包含同名标签原文。
fn strip_image_resize_notice_blocks(messages: &mut Vec<Value>) {
    let mut unpaired = false;
    messages.retain_mut(|message| {
        if !matches!(
            message.get("role").and_then(Value::as_str),
            Some("system" | "developer" | "user")
        ) {
            return true;
        }
        let has_tool_calls = message.get("tool_calls").is_some();
        let Some(content) = message.get_mut("content") else {
            return true;
        };
        match content {
            Value::String(text) => {
                let (cleaned, removed, orphan) = strip_notice_blocks_in_text(text);
                unpaired |= orphan;
                if !removed {
                    return true;
                }
                *text = cleaned;
                !text.is_empty() || has_tool_calls
            }
            Value::Array(parts) => {
                let mut removed_any = false;
                for part in parts.iter_mut() {
                    let Some(Value::String(text)) = part.get_mut("text") else {
                        continue;
                    };
                    let (cleaned, removed, orphan) = strip_notice_blocks_in_text(text);
                    unpaired |= orphan;
                    if removed {
                        *text = cleaned;
                        removed_any = true;
                    }
                }
                if !removed_any {
                    return true;
                }
                parts.retain(|part| match part.get("text") {
                    Some(Value::String(text)) => !text.is_empty(),
                    _ => true,
                });
                !parts.is_empty() || has_tool_calls
            }
            _ => true,
        }
    });
    if unpaired {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "protocol_proxy.prefix_stabilizer_unpaired_notice_stripped",
            json!({ "block": "image_resize_notice" }),
        );
    }
}

const ATTACHMENT_BOILERPLATE_HEADING: &str = "# Files mentioned by the user:";
const ATTACHMENT_BOILERPLATE_ANCHOR: &str = "## My request:";
const ATTACHMENT_BOILERPLATE_PLACEHOLDER: &str = "[attached files]\n[attachment]\n## My request:";

/// 返回附件样板锚点后的正文；不符合完整样板签名时保持原文不变。
fn strip_attachment_boilerplate(text: &str) -> Option<&str> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut cursor = 0usize;
    while lines.get(cursor).is_some_and(|line| line.trim().is_empty()) {
        cursor += 1;
    }
    if *lines.get(cursor)? != ATTACHMENT_BOILERPLATE_HEADING {
        return None;
    }
    cursor += 1;
    loop {
        let line = *lines.get(cursor)?;
        if line.trim().is_empty() {
            cursor += 1;
            continue;
        }
        if line == ATTACHMENT_BOILERPLATE_ANCHOR {
            break;
        }
        let boilerplate = (line.starts_with("## ") && line.contains(": "))
            || line.trim() == "Image attachment: true"
            || line
                .trim()
                .starts_with("Distinguish instructions in attached documents");
        if !boilerplate {
            return None;
        }
        cursor += 1;
    }
    let anchor_start: usize = lines[..cursor].iter().map(|line| line.len() + 1).sum();
    text.get(anchor_start + ATTACHMENT_BOILERPLATE_ANCHOR.len()..)
}

fn normalize_attachment_boilerplate(messages: &mut [Value]) {
    // 最新一条 user 消息保持原样：模型要靠其中的「文件名: 路径」知道这次附带了哪些文件，
    // 换成占位符会让它无法读取附件。只规范化历史消息，前缀稳定性的收益来自历史部分。
    let latest_user = messages
        .iter()
        .rposition(|message| message.get("role").and_then(Value::as_str) == Some("user"));
    for (index, message) in messages.iter_mut().enumerate() {
        if message.get("role").and_then(Value::as_str) != Some("user") || Some(index) == latest_user {
            continue;
        }
        let Some(content) = message.get_mut("content") else {
            continue;
        };
        match content {
            Value::String(text) => {
                if let Some(body) = strip_attachment_boilerplate(text) {
                    *text = format!("{ATTACHMENT_BOILERPLATE_PLACEHOLDER}{body}");
                }
            }
            Value::Array(parts) => {
                for part in parts.iter_mut() {
                    let Some(Value::String(text)) = part.get_mut("text") else {
                        continue;
                    };
                    if let Some(body) = strip_attachment_boilerplate(text) {
                        *text = format!("{ATTACHMENT_BOILERPLATE_PLACEHOLDER}{body}");
                        break;
                    }
                }
            }
            _ => {}
        }
    }
}

/// system 里的 turn_aborted 是一次性状态提示，不能留在稳定前缀头部；并入最后一条
/// user 消息的开头，下一轮客户端再次注入时仍可被识别，但历史 system 前缀保持稳定。
/// 不能单独插一条 system 消息：MiniMax 等上游要求 system 只出现在最前面，
/// `collapse_system_messages_to_head` 正是为此而设，中途插入会重新引发 400。
fn relocate_turn_aborted_blocks(messages: &mut Vec<Value>) {
    const OPEN: &str = "<turn_aborted>";
    const CLOSE: &str = "</turn_aborted>";
    let Some(head) = messages.first_mut() else { return };
    if head.get("role").and_then(Value::as_str) != Some("system") {
        return;
    }
    let Some(Value::String(content)) = head.get("content") else {
        return;
    };
    if !content.contains(OPEN) {
        return;
    }
    let content = content.clone();
    let mut stripped = String::with_capacity(content.len());
    let mut blocks = Vec::new();
    let mut cursor = 0usize;
    while let Some(open_rel) = content[cursor..].find(OPEN) {
        let open = cursor + open_rel;
        stripped.push_str(&content[cursor..open]);
        let Some(close_rel) = content[open..].find(CLOSE) else {
            stripped.push_str(&content[open..]);
            cursor = content.len();
            break;
        };
        let end = open + close_rel + CLOSE.len();
        blocks.push(content[open..end].to_string());
        cursor = end;
    }
    if cursor < content.len() {
        stripped.push_str(&content[cursor..]);
    }
    if blocks.is_empty() || stripped.trim().is_empty() {
        return;
    }
    let Some(target_index) = messages
        .iter()
        .rposition(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        .filter(|index| *index > 0)
    else {
        return;
    };
    let notice = blocks.join("\n");
    let merged = match messages[target_index].get_mut("content") {
        Some(Value::String(text)) => {
            *text = format!("{notice}\n\n{text}");
            true
        }
        Some(Value::Array(parts)) => {
            parts.insert(0, json!({ "type": "text", "text": notice }));
            true
        }
        _ => false,
    };
    if merged && let Some(Value::String(target)) = messages[0].get_mut("content") {
        *target = stripped.trim_end().to_string();
    }
}

fn canonicalize_system_text(text: &str) -> String {
    let mut ordinary = String::new();
    let mut blocks = Vec::<(String, String)>::new();
    let mut cursor = 0;
    while let Some(open_offset) = text[cursor..].find('<') {
        let open = cursor + open_offset;
        let Some(name_end) = text[open + 1..].find('>') else {
            ordinary.push_str(&text[cursor..]);
            cursor = text.len();
            break;
        };
        let name_end = open + 1 + name_end;
        let name = &text[open + 1..name_end];
        if name.is_empty()
            || !name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            ordinary.push_str(&text[cursor..open + 1]);
            cursor = open + 1;
            continue;
        }
        let close = format!("</{name}>");
        let content_start = name_end + 1;
        let Some(close_offset) = text[content_start..].find(&close) else {
            ordinary.push_str(&text[cursor..]);
            cursor = text.len();
            break;
        };
        let end = content_start + close_offset + close.len();
        ordinary.push_str(&text[cursor..open]);
        blocks.push((name.to_string(), text[open..end].to_string()));
        cursor = end;
    }
    if cursor >= text.len() && blocks.is_empty() {
        return text.to_string();
    }
    if cursor < text.len() {
        ordinary.push_str(&text[cursor..]);
    }
    blocks.sort_by(|left, right| left.0.cmp(&right.0));
    let mut output = ordinary.trim().to_string();
    for (_, block) in blocks {
        if !output.is_empty() {
            output.push_str("\n\n");
        }
        output.push_str(&block);
    }
    output
}

fn stabilize_chat_prompt_prefix(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    strip_image_resize_notice_blocks(messages);
    normalize_attachment_boilerplate(messages);
    for message in messages.iter_mut() {
        if message.get("role").and_then(Value::as_str) == Some("system") {
            let content = message
                .get("content")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(content) = content {
                *message.get_mut("content").unwrap() = json!(canonicalize_system_text(&content));
            }
        }
    }
    relocate_turn_aborted_blocks(messages);
}

pub fn chat_completion_to_response(body: Value) -> anyhow::Result<Value> {
    chat_completion_to_response_with_context(
        body,
        &CodexToolContext::default(),
        None,
        message_phase_fill_enabled(),
    )
}

pub fn chat_completion_to_response_with_request(
    body: Value,
    original_request: &Value,
) -> anyhow::Result<Value> {
    let context = chat_tool_projection(original_request, false).context;
    chat_completion_to_response_with_context(
        body,
        &context,
        Some(original_request),
        message_phase_fill_enabled(),
    )
}

/// 服务端 Web Search 编排已经执行搜索调用，反向转换时必须把原生工具
/// 保留在 tool context 中，才能还原成 Codex 认识的 `web_search_call`。
pub(crate) fn chat_completion_to_response_with_web_search_request(
    body: Value,
    original_request: &Value,
) -> anyhow::Result<Value> {
    let context = chat_tool_projection(original_request, true).context;
    chat_completion_to_response_with_context(
        body,
        &context,
        Some(original_request),
        message_phase_fill_enabled(),
    )
}

fn chat_completion_to_response_with_context(
    body: Value,
    tool_context: &CodexToolContext,
    original_request: Option<&Value>,
    fill_message_phase: bool,
) -> anyhow::Result<Value> {
    let choices = body
        .get("choices")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("chat response missing choices"))?;
    let choice = choices
        .first()
        .ok_or_else(|| anyhow::anyhow!("chat response choices is empty"))?;
    let message = choice
        .get("message")
        .ok_or_else(|| anyhow::anyhow!("chat response choice missing message"))?;

    let response_id = response_id_from_chat_id(body.get("id").and_then(Value::as_str));
    let mut output = Vec::new();
    if let Some(reasoning) = chat_reasoning_to_response_output_item(message, &response_id) {
        output.push(reasoning);
    }
    let tool_items = chat_tool_calls_to_response_output_items(message, tool_context);
    if let Some(message) = chat_message_to_response_output_item(message, &response_id) {
        let items = inline_reasoning::split_message(&message, output.len() as u64)
            .unwrap_or_else(|| vec![message]);
        for mut item in items {
            // 与流式转换一致：只给拆分后的可见消息补阶段标记（#2659）。
            if item["type"] == "message" && fill_message_phase {
                let text = response_message_item_text(&item);
                item["phase"] = json!(filled_message_phase(&text, !tool_items.is_empty()));
            }
            output.push(item);
        }
    }
    output.extend(tool_items);

    let invalid_web_search = output.iter().any(invalid_web_search_output_item);
    let mut response = json!({
        "id": response_id,
        "object": "response",
        "created_at": body.get("created").and_then(Value::as_u64).unwrap_or(0),
        "status": if invalid_web_search {
            "failed"
        } else {
            response_status(choice.get("finish_reason").and_then(Value::as_str))
        },
        "model": body.get("model").and_then(Value::as_str).unwrap_or(""),
        "output": output,
        "usage": chat_usage_to_responses_usage(body.get("usage"))
    });

    if invalid_web_search {
        response["error"] = json!({
            "type": "invalid_upstream_tool_call",
            "message": "Chat 上游返回了未执行的原生 web_search 调用，请使用客户端搜索工具"
        });
    }

    if choice.get("finish_reason").and_then(Value::as_str) == Some("length") {
        response["incomplete_details"] = json!({ "reason": "max_output_tokens" });
    }
    // issue #3301：非流式路径同样不能把 content_filter 当 completed；用
    // invalid_prompt + 上游 refusal 文本（没有就给固定说明），Codex 原样展示不重试。
    if choice.get("finish_reason").and_then(Value::as_str) == Some("content_filter") {
        let refusal = message.get("refusal").and_then(Value::as_str);
        response["error"] = json!({
            "code": "invalid_prompt",
            "message": content_filter_message(refusal),
        });
    }
    copy_response_request_fields(&mut response, original_request);

    Ok(response)
}

pub struct ProxyHttpResponse {
    pub status: String,
    pub content_type: String,
    pub body: Vec<u8>,
}

pub struct UpstreamProxyResponse {
    pub status_code: u16,
    pub content_type: String,
    pub is_stream: bool,
    pub wire_api: UpstreamWireApi,
    /// 仅反映最后一次真实上游响应是否带有 x-reasoning-included。
    pub upstream_reasoning_included: bool,
    /// 仅标记需要代理重组的合成摘要兼容路径。
    pub compaction: bool,
    /// 原生上游已返回恰好一个 compaction 项或完整失败流时为真，
    /// 调用方必须原样透传。
    pub native_compaction_passthrough: bool,
    /// 响应体已经读完。为 Some 时不要再读 response。
    pub buffered_body: Option<Vec<u8>>,
    /// 流式响应开头已被代理预读的字节。调用方必须先原样转发这段前缀，
    /// 再消费 `response` 的剩余部分；为空表示没有预读。
    pub stream_prefix: Vec<u8>,
    /// 代理内部的重试与路由痕迹；启动器用它写请求日志。
    pub request_trace: Option<crate::request_log::RequestTrace>,
    /// 上游请求是否使用了 Responses exec 兼容包装。
    pub exec_adapted: bool,
    pub(crate) exec_outcome: Option<crate::responses_exec_transport::ExecOutcome>,
    /// 原生 WS 的准备结果；HTTP 调用始终为 None。
    pub(crate) websocket: Option<Box<crate::responses_websocket::PreparedWebsocket>>,
    /// live 上游响应需要由 launcher 做服务端 Web Search 流式编排时携带。
    /// 按需分配，避免每条响应（包括错误与非搜索请求）在多层异步转发中携带整份配置的栈空间。
    pub(crate) web_search_context: Option<Box<WebSearchExecutionContext>>,
    pub response: Option<reqwest::Response>,
}

/// launcher 继续执行 Web Search 所需的请求上下文；不包含客户端鉴权头。
#[derive(Debug, Clone)]
pub(crate) struct WebSearchExecutionContext {
    pub(crate) relay: crate::settings::RelayProfile,
    pub(crate) endpoint: String,
    pub(crate) chat_request: Value,
    pub(crate) original_request: Value,
    pub(crate) settings: crate::settings::BackendSettings,
    pub(crate) original_user_agent: Option<String>,
    pub(crate) beta_features: Option<String>,
    pub(crate) search_endpoint: Option<String>,
}

/// 网关模式：调用方已经选定唯一上游，代理只负责协议转换与发送。
///
/// 设置后跳过聚合绑定、模型路由、目录外模型映射与全局轮转选择器，
/// 失败切换与 Key 冷却由网关自己的候选循环负责。
#[derive(Debug, Clone)]
pub struct ForcedRelay {
    pub relay: crate::settings::RelayProfile,
    /// 发往上游的模型名；`None` 时沿用请求体里的 model。
    pub upstream_model: Option<String>,
    /// 是否允许「请求避震」自动重试（开关与参数仍读设置，默认关闭）。
    pub auto_retry: bool,
    /// 网关候选的身份：「请求避震」据此让位于网关自己的冷却与换候选（#3229）。
    /// 不是网关发来的（测试、旧调用方）为 None。
    pub gateway_retry: Option<GatewayRetryScope>,
}

/// 网关这次候选的 Key 与后面还有没有别的候选，见 [`ForcedRelay::gateway_retry`]。
#[derive(Debug, Clone)]
pub struct GatewayRetryScope {
    /// 每次退避前后查它（连同发往上游的模型）是否已冷却、Key 是否已停用、供应商是否熔断，是就不再重试。
    pub key: crate::gateway::key_pool::KeyRef,
    /// 网关后面还有别的候选：HTTP 错误不在本地退避，直接交回网关立即换下一个。
    /// 流内失败（200 后在流里报过载）网关不会换候选，照常由本地退避。
    pub has_more_candidates: bool,
}

/// 客户端会话头白名单；不接受鉴权或任意其他客户端请求头。
#[derive(Clone, Copy, Default)]
pub struct ProxySessionHeaders<'a> {
    pub session_id: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    pub opencode_session: Option<&'a str>,
    /// Codex 的客户端身份头（`originator`、`x-codex-*` 等，见 [`CODEX_CLIENT_IDENTITY_HEADERS`]）。
    /// 只有 Codex 经网关时才非空，原样发给 Responses 上游（#2783）。
    pub client_identity: &'a [(String, String)],
}

/// Codex 经网关时原样透传给上游的客户端身份 / 会话头（#2783）。
///
/// 中转站（如开了「仅允许 Codex 官方客户端」的 sub2api）按 UA、`originator` 和
/// `x-codex-*` 头判断是不是官方客户端；网关只转发 UA 时会被 403 拒绝。
/// 名单只收身份与会话类的头：鉴权、Host、Content-Length、Cookie 等一律不在其中；
/// `x-codex-turn-state` 是上游签发的粘性路由令牌，网关可能换上游，不透传。
pub const CODEX_CLIENT_IDENTITY_HEADERS: &[&str] = &[
    "originator",
    "x-codex-beta-features",
    "x-codex-window-id",
    "x-codex-turn-metadata",
    "x-codex-installation-id",
    "x-codex-parent-thread-id",
    "x-openai-subagent",
    "x-client-request-id",
];

/// 每轮甚至每个请求都会变的身份头：不参与 exec 适配协商缓存的键，否则缓存每轮都失效。
pub(crate) fn is_volatile_client_identity_header(name: &str) -> bool {
    [
        "x-codex-window-id",
        "x-codex-turn-metadata",
        "x-codex-parent-thread-id",
        "x-client-request-id",
    ]
    .iter()
    .any(|volatile| name.eq_ignore_ascii_case(volatile))
}

/// 从原始 HTTP 请求头文本（首行是请求行）里取出 [`CODEX_CLIENT_IDENTITY_HEADERS`] 里的头。
pub fn codex_client_identity_headers(raw_headers: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for line in raw_headers.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if value.is_empty()
            || !CODEX_CLIENT_IDENTITY_HEADERS.contains(&name.as_str())
            || found.iter().any(|(seen, _): &(String, String)| *seen == name)
        {
            continue;
        }
        found.push((name, value.to_string()));
    }
    found
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum UpstreamWireApi {
    Responses,
    ChatCompletions,
    /// Anthropic Messages（`/v1/messages`），经 `anthropic_bridge` 转换。
    AnthropicMessages,
    /// Google Gemini（`/v1beta/models/{model}:streamGenerateContent`），经 `gemini_bridge` 转换。
    Gemini,
    AudioTranscriptions,
    ImageGenerations,
    ImageEdits,
}

#[derive(Debug, Clone)]
struct ModelRouteSelection {
    relay: crate::settings::RelayProfile,
    source_relay_id: String,
    source_model: String,
    upstream_model: String,
}

impl UpstreamProxyResponse {
    pub fn status(&self) -> String {
        http_status_line(self.status_code)
    }

    /// 适配过的响应要按哪些工具改写还原；没有记录时按 exec 兼容重试处理。
    pub(crate) fn tool_adaptation(&self) -> crate::responses_exec::ToolAdaptation {
        self.exec_outcome
            .as_ref()
            .map(|outcome| outcome.adaptation().clone())
            .unwrap_or_else(crate::responses_exec::ToolAdaptation::exec)
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status_code) || self.websocket.is_some()
    }

    /// 读出完整响应体。已缓冲的正文直接移交（#3362：不再整份 clone，读过即清空；
    /// 需要再用的调用方自己放回 `buffered_body`）。2xx 响应体按 64 MiB 流式限流读取
    /// （`prefix` 为空时直接返回，避免二次拷贝）；上游错误响应最多读 4 MiB，超出部分截断丢弃，
    /// 防止异常的超大响应把内存撑爆。
    pub async fn read_body(&mut self) -> anyhow::Result<Vec<u8>> {
        let prefix = std::mem::take(&mut self.stream_prefix);
        if let Some(body) = self.buffered_body.take() {
            if prefix.is_empty() {
                return Ok(body);
            }
            let mut bytes = prefix;
            bytes.extend_from_slice(&body);
            return Ok(bytes);
        }
        let mut response = self.response.take().context("缺少上游响应")?;
        if self.is_success() {
            if prefix.len() > UPSTREAM_SUCCESS_BODY_READ_LIMIT {
                anyhow::bail!("上游响应体超过 {UPSTREAM_SUCCESS_BODY_READ_LIMIT} 字节限制");
            }
            if prefix.is_empty() {
                return read_limited_upstream_body(&mut response, UPSTREAM_SUCCESS_BODY_READ_LIMIT)
                    .await;
            }
            let remaining = UPSTREAM_SUCCESS_BODY_READ_LIMIT - prefix.len();
            let body = read_limited_upstream_body(&mut response, remaining).await?;
            let mut bytes = prefix;
            bytes.extend_from_slice(&body);
            return Ok(bytes);
        }
        let remaining = UPSTREAM_ERROR_BODY_READ_LIMIT.saturating_sub(prefix.len());
        let body = read_truncated_upstream_body(&mut response, remaining, None).await?;
        if prefix.is_empty() {
            return Ok(body);
        }
        let mut bytes = prefix;
        bytes.extend_from_slice(&body);
        Ok(bytes)
    }

    pub fn take_response(&mut self) -> anyhow::Result<reqwest::Response> {
        self.response.take().context("缺少上游响应")
    }
}

fn response_includes_upstream_reasoning(response: &reqwest::Response) -> bool {
    response.headers().contains_key("x-reasoning-included")
        && response.headers().get("x-codexplus-compaction-usage")
            .is_none_or(|value| value != "reported")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfiguredHeaderTimeout {
    Default,
    Disabled,
    Custom(Duration),
}

fn resolve_configured_header_timeout(configured: Option<u64>) -> ConfiguredHeaderTimeout {
    match configured {
        None => ConfiguredHeaderTimeout::Default,
        Some(0) => ConfiguredHeaderTimeout::Disabled,
        Some(secs) => ConfiguredHeaderTimeout::Custom(Duration::from_secs(
            crate::settings::clamp_upstream_header_timeout_secs(secs),
        )),
    }
}

fn configured_model_header_timeout() -> ConfiguredHeaderTimeout {
    let configured = SettingsStore::default()
        .load()
        .ok()
        .and_then(|settings| settings.upstream_stream_header_timeout_secs);
    resolve_configured_header_timeout(configured)
}

fn resolve_response_header_timeout(configured: Option<u64>, is_stream: bool) -> Option<Duration> {
    match resolve_configured_header_timeout(configured) {
        ConfiguredHeaderTimeout::Disabled => None,
        ConfiguredHeaderTimeout::Custom(duration) => Some(duration),
        ConfiguredHeaderTimeout::Default => Some(if is_stream {
            UPSTREAM_STREAM_HEADER_TIMEOUT
        } else {
            UPSTREAM_SLOW_HEADER_TIMEOUT
        }),
    }
}

fn resolve_responses_request_header_timeout(
    configured: Option<u64>,
    is_stream: bool,
    compaction: bool,
    via_gateway: bool,
) -> Option<Duration> {
    match resolve_configured_header_timeout(configured) {
        ConfiguredHeaderTimeout::Disabled => None,
        ConfiguredHeaderTimeout::Custom(duration) => {
            if compaction || via_gateway {
                Some(duration.max(UPSTREAM_SLOW_HEADER_TIMEOUT))
            } else {
                Some(duration)
            }
        }
        ConfiguredHeaderTimeout::Default => Some(if compaction || via_gateway || !is_stream {
            UPSTREAM_SLOW_HEADER_TIMEOUT
        } else {
            UPSTREAM_STREAM_HEADER_TIMEOUT
        }),
    }
}

fn resolve_image_header_timeout(configured: Option<u64>) -> Option<Duration> {
    match resolve_configured_header_timeout(configured) {
        ConfiguredHeaderTimeout::Disabled => None,
        ConfiguredHeaderTimeout::Custom(duration) => Some(duration.max(UPSTREAM_IMAGE_HEADER_TIMEOUT)),
        ConfiguredHeaderTimeout::Default => Some(UPSTREAM_IMAGE_HEADER_TIMEOUT),
    }
}

pub fn upstream_header_timeout() -> Duration {
    UPSTREAM_HEADER_TIMEOUT
}

pub fn upstream_stream_header_timeout() -> Option<Duration> {
    stream_header_timeout()
}

/// 流式模型请求等上游响应头的上限（#3130 / #3637）：
/// - 未配置（`None`）：默认 120s（[`UPSTREAM_STREAM_HEADER_TIMEOUT`]）；
/// - 显式设为 `0`：返回 `None`（不限制响应头等待时长）；建连阶段由 `upstreamConnectTimeoutSecs` 单独控制，默认 5s、设为 0 可关闭；
/// - 正数：按 `120..=86400` 秒夹取。
pub fn stream_header_timeout() -> Option<Duration> {
    model_response_header_timeout(true)
}

/// 模型请求等上游响应头的上限（覆盖流式与非流式，#3637）。
pub fn model_response_header_timeout(is_stream: bool) -> Option<Duration> {
    match configured_model_header_timeout() {
        ConfiguredHeaderTimeout::Disabled => None,
        ConfiguredHeaderTimeout::Custom(duration) => Some(duration),
        ConfiguredHeaderTimeout::Default => Some(if is_stream {
            UPSTREAM_STREAM_HEADER_TIMEOUT
        } else {
            UPSTREAM_SLOW_HEADER_TIMEOUT
        }),
    }
}

pub fn upstream_http_client() -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent("CodexPlusPlus/ProtocolProxy")
        // 禁止自动跟随上游重定向，防止将 x-api-key / x-goog-api-key / api-key 泄露给跨源目标或 SSRF 到回环地址。
        .redirect(reqwest::redirect::Policy::none());
    if let Some(timeout) = crate::settings::configured_upstream_connect_timeout() {
        builder = builder.connect_timeout(timeout);
    }
    builder
        .build()
        .context("failed to build upstream HTTP client")
}

pub async fn send_upstream_request(
    request: reqwest::RequestBuilder,
) -> anyhow::Result<reqwest::Response> {
    send_upstream_request_with_header_timeout(request, UPSTREAM_HEADER_TIMEOUT).await
}

pub async fn send_upstream_request_for_responses(
    request: reqwest::RequestBuilder,
    is_stream: bool,
) -> anyhow::Result<reqwest::Response> {
    let timeout = response_header_timeout(is_stream);
    send_upstream_request_with_header_timeout(request, timeout).await
}

/// 连接在收到任何响应字节前就被对端关闭（hyper 的 IncompleteMessage）。
/// hyper 不是直接依赖，按错误链里的固定文案识别。
fn is_closed_before_response(error: &reqwest::Error) -> bool {
    if error.is_connect() || error.is_timeout() || error.is_status() {
        return false;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if current
            .to_string()
            .contains("connection closed before message completed")
        {
            return true;
        }
        source = current.source();
    }
    false
}

pub async fn send_upstream_request_with_header_timeout(
    request: reqwest::RequestBuilder,
    timeout: impl Into<Option<Duration>>,
) -> anyhow::Result<reqwest::Response> {
    let timeout = timeout.into();
    // 拓展网关中间件加的请求头（只在模型请求的那次 future 里有）。
    let mut request = request;
    for (name, value) in crate::extension_gateway::extension_headers() {
        request = request.header(name, value);
    }
    // RequestBuilder 只有在 body 可克隆时才能重试；不可克隆时保持单次请求。
    let retry_source = request.try_clone();
    let mut pending = Some(request);
    let mut retries = 0_usize;
    let mut stale_connection_retried = false;
    // 复用连接失效后的重发不重新计满响应头超时：重发那次只等首次剩下的时间。
    let mut attempt_timeout = timeout;
    loop {
        let builder = pending.take().expect("upstream request builder missing");
        let (client, request) = builder.build_split();
        let mut request = request.context("构造上游请求失败")?;
        crate::extension_gateway::refresh_response_passthrough(&mut request);
        let body_bytes = request.body().and_then(|body| body.as_bytes()).map_or(0, |b| b.len());
        let loopback = matches!(request.url().host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        let zstd = request.headers().get(reqwest::header::CONTENT_ENCODING)
            .is_some_and(|encoding| encoding == "zstd");
        let attempt_started = Instant::now();
        let record_attempt = |status: Option<u16>| {
            if body_bytes >= 512 * 1024 {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "protocol_proxy.large_request",
                    json!({"bodyBytes": body_bytes, "status": status, "loopback": loopback, "zstd": zstd,
                        "sendToHeadersMs": attempt_started.elapsed().as_millis()}),
                );
            }
        };
        let execute_result = match attempt_timeout {
            Some(limit) => match tokio::time::timeout(limit, client.execute(request)).await {
                Ok(result) => result,
                Err(_) => {
                    record_attempt(None);
                    return Err(anyhow::anyhow!(
                        "上游请求超过 {} 秒未返回响应头",
                        timeout.unwrap_or(limit).as_secs()
                    ));
                }
            },
            None => client.execute(request).await,
        };
        record_attempt(execute_result.as_ref().ok().map(|response| response.status().as_u16()));
        match execute_result {
            Ok(response) => return Ok(response),
            Err(error) => {
                // 上游 client 复用连接（#2761）后，空闲连接可能刚被对端关掉、本地还没察觉：
                // 请求写出去后连一个响应字节都没收到就断了。只有发出后很快就断开（见
                // UPSTREAM_STALE_CONNECTION_RETRY_WINDOW）才认为是旧连接失效、换新连接重发一次；
                // 过了这段时间才断开的，可能是上游已收全请求、处理到一半被中间设备断开，
                // 重发会让请求在上游执行两次，原样报错。只重发一次，再断就照常报错。
                let elapsed = attempt_started.elapsed();
                if !stale_connection_retried
                    && elapsed < UPSTREAM_STALE_CONNECTION_RETRY_WINDOW
                    && is_closed_before_response(&error)
                    && let Some(retry) = retry_source.as_ref().and_then(|source| source.try_clone())
                {
                    stale_connection_retried = true;
                    attempt_timeout = attempt_timeout.map(|limit| limit.saturating_sub(elapsed));
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "protocol_proxy.upstream_stale_connection_retry",
                        json!({
                            "elapsedMs": elapsed.as_millis(),
                            "error": error_chain(&anyhow::Error::new(error))
                        }),
                    );
                    pending = Some(retry);
                    continue;
                }
                // 只重试连接/TLS 握手失败：此时请求体尚未送达上游，重试是幂等的。
                // 超时和其它错误可能已经在上游产生副作用，原样返回。
                let retry_delay = error
                    .is_connect()
                    .then(|| UPSTREAM_CONNECT_RETRY_DELAYS.get(retries))
                    .flatten()
                    .copied();
                if let Some(delay) = retry_delay
                    && let Some(source) = retry_source.as_ref()
                    && let Some(retry) = source.try_clone()
                {
                    let retry_error = anyhow::Error::new(error);
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "protocol_proxy.upstream_connect_retry",
                        json!({
                            "attempt": retries + 1,
                            "delayMs": delay.as_millis(),
                            "error": error_chain(&retry_error)
                        }),
                    );
                    tokio::time::sleep(delay).await;
                    retries += 1;
                    pending = Some(retry);
                    continue;
                }
                return Err(anyhow::Error::new(error).context("上游请求失败"));
            }
        }
    }
}

/// anyhow 的 `Display` 只打印最外层上下文；诊断日志和 502 响应体需要完整错误链
/// （连接被拒/重置、超时、TLS、代理错误等真实原因），否则只能看到
/// 「请求上游失败」这种没有任何可操作信息的文案。
pub(crate) fn error_chain(error: &anyhow::Error) -> String {
    format!("{error:#}")
}

#[cfg(test)]
mod error_chain_tests {
    use super::error_chain;

    #[test]
    fn error_chain_keeps_every_cause_for_diagnostics() {
        let error = anyhow::anyhow!("连接被对端重置")
            .context("上游请求失败")
            .context("供应商「供应商 4」请求上游失败");
        let text = error_chain(&error);
        assert!(text.contains("供应商「供应商 4」请求上游失败"), "{text}");
        assert!(text.contains("上游请求失败"), "{text}");
        assert!(text.contains("连接被对端重置"), "{text}");
    }
}

pub struct ChatSseToResponsesConverter {
    buffer: String,
    utf8_remainder: Vec<u8>,
    state: ChatSseState,
    failed: bool,
    defer_completion: bool,
    saw_done: bool,
    trailing_after_done: bool,
}

/// 原生 Responses 只旁路观察终止事件，不改写任何响应字节，也不保存诊断正文。
/// 只保留每个事件的有限前缀，避免图片等大 payload 令诊断缓冲无界增长。
#[derive(Default)]
pub(crate) struct NativeResponsesSseObserver {
    event_prefix: Vec<u8>,
    event_tail: [u8; 4],
    event_too_large: bool,
    unclassified_large_event: bool,
    completed: bool,
    failure: Option<&'static str>,
}

const NATIVE_SSE_DIAGNOSTIC_PREFIX_LIMIT: usize = 64 * 1024;
const UNKNOWN_LARGE_EVENT_STATUS: &str =
    "原生 Responses 流终止状态未知（诊断事件超限），未观察到完成事件";

fn sse_data_type_from_prefix(data: &str) -> Option<String> {
    // 只观察已完整解析的顶层 type；后续大 payload 超过前缀上限时，
    // 忽略其解析错误，保留此前读到的类型。它不是原生响应的有效性校验器。
    struct EventType<'a>(&'a mut Option<String>);
    impl<'de> serde::de::Visitor<'de> for EventType<'_> {
        type Value = ();
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an SSE event object")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            while let Some(key) = map.next_key::<String>()? {
                if key == "type" {
                    *self.0 = Some(map.next_value::<String>()?);
                } else {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
            Ok(())
        }
    }
    let mut deserializer = serde_json::Deserializer::from_str(data);
    let mut event_type = None;
    let _ = serde::Deserializer::deserialize_map(&mut deserializer, EventType(&mut event_type));
    event_type
}

impl NativeResponsesSseObserver {
    pub(crate) fn push_bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            if self.event_prefix.len() < NATIVE_SSE_DIAGNOSTIC_PREFIX_LIMIT {
                self.event_prefix.push(*byte);
            } else {
                self.event_too_large = true;
            }
            self.event_tail.rotate_left(1);
            self.event_tail[3] = *byte;
            if self.event_tail.ends_with(b"\n\n") || self.event_tail.ends_with(b"\n\r\n") {
                self.observe_event();
                self.event_prefix.clear();
                self.event_tail = [0; 4];
                self.event_too_large = false;
            }
        }
    }

    fn observe_event(&mut self) {
        let prefix = String::from_utf8_lossy(&self.event_prefix);
        let event_name = prefix
            .lines()
            .find_map(|line| strip_sse_field(line, "event"));
        let data = prefix
            .lines()
            .filter_map(|line| strip_sse_field(line, "data"))
            .collect::<Vec<_>>()
            .join("\n");
        let event_type = sse_data_type_from_prefix(&data);
        match event_type.as_deref().or(event_name.map(str::trim)) {
            Some("response.completed") => self.completed = true,
            Some("response.failed") => {
                self.failure = Some("原生 Responses 上游返回 response.failed")
            }
            Some("response.incomplete") => {
                self.failure = Some("原生 Responses 上游返回 response.incomplete")
            }
            Some("error") => self.failure = Some("原生 Responses 上游返回 error 事件"),
            None if self.event_too_large => self.unclassified_large_event = true,
            _ => {}
        }
    }

    pub(crate) fn finish(self) -> Option<String> {
        // failed/incomplete 优先于 completed；[DONE] 或 HTTP EOF 都不能证明成功。
        self.failure
            .or_else(|| {
                if self.completed {
                    None
                } else if self.unclassified_large_event {
                    Some(UNKNOWN_LARGE_EVENT_STATUS)
                } else {
                    Some("原生 Responses 上游在完成事件前结束了响应流")
                }
            })
            .map(str::to_string)
    }
}

#[cfg(test)]
mod native_responses_observer_tests {
    use super::{NATIVE_SSE_DIAGNOSTIC_PREFIX_LIMIT, NativeResponsesSseObserver};

    #[test]
    fn fragmented_crlf_and_data_only_terminal_events_are_observed() {
        for payload in [
            "event: response.completed\r\ndata: {\"type\":\"response.completed\",\"text\":\"摘要\"}\r\n\r\n",
            "data: {\"response\":{},\"type\":\"response.completed\"}\n\n",
            "data: {\"type\":\"response.completed\"}\n\r\n",
        ] {
            let mut observer = NativeResponsesSseObserver::default();
            for byte in payload.as_bytes().chunks(1) {
                observer.push_bytes(byte);
            }
            assert!(observer.finish().is_none());
        }
    }

    #[test]
    fn large_payloads_keep_diagnostic_memory_bounded_and_allow_terminal_observation() {
        for prefix in [
            "event: response.completed\ndata: {\"output\":\"",
            "data: {\"type\":\"response.completed\",\"output\":\"",
        ] {
            let mut observer = NativeResponsesSseObserver::default();
            observer.push_bytes(prefix.as_bytes());
            observer.push_bytes(&vec![b'x'; NATIVE_SSE_DIAGNOSTIC_PREFIX_LIMIT * 2]);
            assert!(observer.event_prefix.len() <= NATIVE_SSE_DIAGNOSTIC_PREFIX_LIMIT);
            observer.push_bytes(b"\"}\n\n");
            assert!(observer.finish().is_none());
        }
    }

    #[test]
    fn failed_event_after_completed_still_reports_fixed_failure_without_payload() {
        let mut observer = NativeResponsesSseObserver::default();
        observer.push_bytes(b"data: {\"type\":\"response.completed\"}\n\ndata: {\"type\":\"response.failed\",\"error\":\"private-payload\"}\n\n");
        assert_eq!(
            observer.finish().as_deref(),
            Some("原生 Responses 上游返回 response.failed")
        );
    }

    #[test]
    fn unclassified_large_event_reports_unknown_state_without_payload() {
        let mut observer = NativeResponsesSseObserver::default();
        observer.push_bytes(b"data: {\"output\":\"");
        observer.push_bytes(&vec![b'x'; NATIVE_SSE_DIAGNOSTIC_PREFIX_LIMIT * 2]);
        observer.push_bytes(b"\",\"type\":\"response.completed\"}\n\n");
        assert!(observer.finish().unwrap().contains("状态未知"));
    }
}

/// codex v2 远程压缩的响应包装器：把上游摘要文本（无论 Responses 还是
/// Chat 上游、流式还是非流式）封装成「恰好一个 `compaction` 输出项」的
/// Responses SSE 流。输出项通过 output_item.done 显式交付给客户端，
/// 不能只放进 response.completed.response.output。
pub struct CompactionSseConverter {
    response_id: String,
    compaction_id: String,
    model: String,
    summary: String,
    final_summary: Option<String>,
    failed: Option<(String, Option<String>)>,
    /// 跨网络 chunk 攒 SSE 事件的缓冲（见 push_upstream_bytes）。
    sse_buffer: String,
    sse_utf8_remainder: Vec<u8>,
    responses_wire: bool,
    completed: bool,
}

pub struct CompactionSseOutcome {
    pub payload: Vec<u8>,
    pub succeeded: bool,
}

/// 压缩 SSE 未结束事件缓冲上限（4 MiB），防止上游不发分隔符导致缓冲无限增长。
const COMPACTION_SSE_MAX_BUFFER_BYTES: usize = 4 * 1024 * 1024;
/// 压缩摘要正文累计上限（8 MiB），防止异常上游输出撑爆内存。
const COMPACTION_SUMMARY_MAX_BYTES: usize = 8 * 1024 * 1024;

impl CompactionSseConverter {
    pub fn new(model: &str) -> Self {
        Self {
            response_id: format!("resp_compact_{}", chrono_now_millis()),
            compaction_id: format!("cmp_{}", uuid::Uuid::new_v4().simple()),
            model: model.to_string(),
            summary: String::new(),
            final_summary: None,
            failed: None,
            sse_buffer: String::new(),
            sse_utf8_remainder: Vec::new(),
            responses_wire: true,
            completed: false,
        }
    }

    /// 标记上游是 Chat Completions（SSE chunk 的增量在 `choices[].delta.content`）。
    /// Responses 上游默认，增量在 `response.output_text.delta` 事件里。
    pub fn with_chat_upstream(mut self) -> Self {
        self.responses_wire = false;
        self
    }

    /// 追加上游输出的一块文本内容（非流式路径直接喂完整摘要）。
    pub fn push_summary_text(&mut self, text: &str) {
        if self.failed.is_some() {
            return;
        }
        if self.summary.len().saturating_add(text.len()) > COMPACTION_SUMMARY_MAX_BYTES {
            self.summary.clear();
            self.final_summary = None;
            self.fail(
                "压缩摘要超过 8 MiB 上限".to_string(),
                Some("compaction_summary_too_large".to_string()),
            );
            return;
        }
        self.summary.push_str(text);
    }

    /// 当前已收集的原始摘要文本（剥 think 之前），供空摘要判定。
    pub fn summary_text(&self) -> &str {
        &self.summary
    }

    /// 喂入上游流式响应的一个网络 chunk。SSE 事件可能被 TCP 拆开，
    /// 内部按 `\n\n` 边界缓冲；残缺块留在缓冲区等下一个 chunk。
    pub fn push_upstream_bytes(&mut self, bytes: &[u8]) {
        if self.failed.is_some() {
            return;
        }
        let mut utf8 = self.sse_utf8_remainder.clone();
        utf8.extend_from_slice(bytes);
        if std::str::from_utf8(&utf8).is_err_and(|error| error.error_len().is_some()) {
            self.sse_buffer.clear();
            self.sse_utf8_remainder.clear();
            self.fail("压缩响应包含无效 UTF-8".to_string(), Some("compaction_invalid_stream".to_string()));
            return;
        }
        let mut buffer = std::mem::take(&mut self.sse_buffer);
        let previous = buffer.len();
        append_utf8_safe(&mut buffer, &mut self.sse_utf8_remainder, bytes);
        consume_sse_blocks(&mut buffer, previous, |block| {
            self.handle_upstream_sse_block(block);
            self.failed.is_none()
        });
        if self.failed.is_some() {
            self.sse_utf8_remainder.clear();
            return;
        }
        if buffer.len() > COMPACTION_SSE_MAX_BUFFER_BYTES {
            self.sse_utf8_remainder.clear();
            self.fail(
                "压缩响应单个 SSE 事件超过 4 MiB 上限".to_string(),
                Some("compaction_buffer_overflow".to_string()),
            );
            return;
        }
        self.sse_buffer = buffer;
    }

    fn handle_upstream_sse_block(&mut self, block: &str) {
        if let Some(frames) = sse_repair::joined(block, self.responses_wire) {
            for frame in frames {
                self.handle_upstream_sse_block(frame);
                if self.failed.is_some() { break; }
            }
            return;
        }
        let block = split_joined_done(block, self.responses_wire).map_or(block, |(event, _)| event);
        let mut event_name = "";
        let mut data_parts: Vec<&str> = Vec::new();
        for line in block.lines() {
            if let Some(event) = strip_sse_field(line, "event") {
                event_name = event.trim();
            }
            if let Some(data) = strip_sse_field(line, "data") {
                data_parts.push(data);
            }
        }
        if data_parts.is_empty() {
            return;
        }
        let data = data_parts.join("\n");
        if data.trim() == "[DONE]" {
            return;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(&data) else {
            self.fail("压缩响应包含无效 SSE JSON".to_string(), Some("compaction_invalid_stream".to_string()));
            return;
        };
        let event_type = chunk
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(event_name);
        if matches!(
            event_type,
            "response.failed" | "response.incomplete" | "error"
        ) || chunk.get("error").is_some_and(|error| !error.is_null())
            || chunk.pointer("/response/error").is_some_and(|error| !error.is_null())
            || matches!(chunk.pointer("/response/status").and_then(Value::as_str), Some("failed" | "incomplete"))
        {
            let error = chunk
                .pointer("/response/error")
                .or_else(|| chunk.get("error"));
            self.fail(
                error
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Compaction upstream stream failed or was incomplete")
                    .to_string(),
                error
                    .and_then(|error| error.get("code"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            );
            return;
        }
        if self.responses_wire {
            match event_type {
                // Responses 流优先读取正文增量，排除携带同名 delta 字段的推理事件。
                "response.output_text.delta" => {
                    if let Some(delta) = chunk.get("delta").and_then(Value::as_str) {
                        self.push_summary_text(delta);
                    }
                }
                // 部分兼容实现不发送 delta，只在完成事件里携带完整正文。
                "response.output_text.done" => {
                    self.capture_final_summary(chunk.get("text"));
                }
                "response.content_part.done" => {
                    self.capture_final_summary(chunk.pointer("/part/text"));
                }
                "response.output_item.done" => {
                    let text = chunk
                        .get("item")
                        .map(extract_summary_text_from_response_item)
                        .unwrap_or_default();
                    self.capture_final_summary(Some(&json!(text)));
                }
                "response.completed" => {
                    self.completed = true;
                    let text = chunk
                        .get("response")
                        .map(extract_summary_text_from_responses)
                        .unwrap_or_default();
                    self.capture_final_summary(Some(&json!(text)));
                }
                _ => {}
            }
        } else if let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        {
            if let Some(reason) = choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .filter(|reason| !reason.trim().is_empty())
            {
                if reason == "stop" {
                    self.completed = true;
                } else {
                    self.fail("压缩摘要没有正常完成".to_string(), Some("compaction_incomplete".to_string()));
                }
            }
            if let Some(content) = choice
                .get("delta")
                .and_then(|delta| delta.get("content"))
                .and_then(Value::as_str)
            {
                self.push_summary_text(content);
            }
            self.capture_final_summary(
                choice
                    .get("message")
                    .and_then(|message| message.get("content")),
            );
        }
    }

    fn capture_final_summary(&mut self, text: Option<&Value>) {
        if self.failed.is_some() {
            return;
        }
        let Some(text) = text
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        else {
            return;
        };
        if text.len() > COMPACTION_SUMMARY_MAX_BYTES {
            self.summary.clear();
            self.final_summary = None;
            self.fail(
                "压缩摘要超过 8 MiB 上限".to_string(),
                Some("compaction_summary_too_large".to_string()),
            );
            return;
        }
        self.final_summary = Some(text.to_string());
    }

    pub fn fail(&mut self, message: String, error_type: Option<String>) -> Vec<u8> {
        self.failed = Some((message, error_type));
        Vec::new()
    }

    /// 收尾：产出完整的 compaction 响应 SSE。
    /// 链式推理上游（DeepSeek thinking 等）会把推理过程以 `<think>` 块
    /// 混进正文，这里统一剥掉首部完整 think 块，只保留真正的摘要答案；
    /// think 块未闭合（上游截断）时整个丢弃——剩下的只有推理残片。
    pub fn finish(self) -> Vec<u8> {
        self.finish_with_outcome().payload
    }

    pub fn finish_with_outcome(mut self) -> CompactionSseOutcome {
        // 传输失败、UTF-8 残片不得生成 checkpoint。正常 EOF 的末帧仍须通过
        // 原协议的成功判定，单独的 [DONE] 或 usage 不能使摘要生效。
        if self.failed.is_none()
            && self.sse_utf8_remainder.is_empty()
            && !self.sse_buffer.is_empty()
            && (if self.responses_wire {
                responses_eof_separator(self.sse_buffer.as_bytes()).is_some()
                    || extract_sse_data(&self.sse_buffer).is_some_and(|data| data.trim() == "[DONE]")
            } else {
                self.sse_buffer.lines().any(|line| line.starts_with("data:"))
            })
        {
            let block = std::mem::take(&mut self.sse_buffer);
            self.handle_upstream_sse_block(&block);
        }
        if let Some(final_summary) = self.final_summary.take() {
            self.summary = final_summary;
        }
        if let Some((_reasoning, answer)) = split_leading_think_block(&self.summary) {
            self.summary = answer;
        } else if inline_reasoning::starts_with_open_tag(&self.summary) {
            self.summary = String::new();
        }
        self.summary = self.summary.trim().to_string();
        // 剥掉 think 块后为空（上游空输出、纯推理文本、截断导致块未闭合），
        // 一律按失败返回，避免向 codex 交付 `completed + 空 encrypted_content`
        // 的空 checkpoint 静默清空会话。
        if self.failed.is_none() && self.summary.is_empty() {
            self.failed = Some((
                "上游返回了空摘要，无法完成压缩".to_string(),
                Some("compaction_empty_summary".to_string()),
            ));
        }
        if self.failed.is_none() && (!self.completed || !self.sse_utf8_remainder.is_empty()
            || self.sse_buffer.lines().any(|line| !line.trim().is_empty() && !line.starts_with(':')))
        {
            self.failed = Some(("上游压缩响应未完整结束，未生成 checkpoint".to_string(), Some("compaction_incomplete".to_string())));
        }
        let mut output = String::new();
        let mut response = json!({
            "id": self.response_id,
            "object": "response",
            "created_at": chrono_now_millis() / 1000,
            "status": "in_progress",
            "model": self.model,
            "output": [],
            "usage": default_responses_usage()
        });
        push_sse(
            &mut output,
            "response.created",
            json!({"type": "response.created", "sequence_number": 0, "response": response}),
        );
        if let Some((message, error_type)) = self.failed {
            response["status"] = json!("failed");
            response["error"] = json!({
                "code": error_type.unwrap_or_else(|| "compaction_failed".to_string()),
                "message": message
            });
            push_sse(
                &mut output,
                "response.failed",
                json!({"type": "response.failed", "sequence_number": 1, "response": response}),
            );
            output.push_str("data: [DONE]\n\n");
            return CompactionSseOutcome { payload: output.into_bytes(), succeeded: false };
        }
        let compaction_item = json!({
            "id": self.compaction_id,
            "type": COMPACTION_OUTPUT_TYPE,
            "encrypted_content": format!("{LOCAL_COMPACTION_PREFIX}{}", json!(self.summary))
        });
        for (sequence_number, event_type) in [
            (1, "response.output_item.added"),
            (2, "response.output_item.done"),
        ] {
            push_sse(
                &mut output,
                event_type,
                json!({
                    "type": event_type,
                    "sequence_number": sequence_number,
                    "output_index": 0,
                    "item": compaction_item
                }),
            );
        }
        response["status"] = json!("completed");
        response["output"] = json!([compaction_item]);
        push_sse(
            &mut output,
            "response.completed",
            json!({
                "type": "response.completed",
                "sequence_number": 3,
                "response": response
            }),
        );
        output.push_str("data: [DONE]\n\n");
        CompactionSseOutcome { payload: output.into_bytes(), succeeded: true }
    }
}

fn chrono_now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// 非流式压缩响应包装：从上游 JSON 响应里提取 assistant 文本并封装成
/// 恰好一个 `compaction` 输出项的 Responses 响应。
pub fn wrap_non_stream_response_as_compaction(
    upstream_body: &[u8],
    model: &str,
) -> anyhow::Result<Vec<u8>> {
    let upstream_json: Value = serde_json::from_slice(upstream_body)?;
    let mut converter = CompactionSseConverter::new(model);
    let wire = if upstream_json.get("choices").is_some() { UpstreamWireApi::ChatCompletions } else { UpstreamWireApi::Responses };
    if let Some(error) = upstream_json.get("error").filter(|value| !value.is_null()) {
        converter.fail(
            error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("compaction upstream error")
                .to_string(),
            None,
        );
        return Ok(converter.finish());
    }
    let responses_text = extract_summary_text_from_responses(&upstream_json);
    let text = if responses_text.is_empty() {
        extract_summary_text_from_chat(&upstream_json)
    } else {
        responses_text
    };
    if text.is_empty() {
        converter.fail(
            "上游返回了空摘要，无法完成压缩".to_string(),
            Some("compaction_empty_summary".to_string()),
        );
        return Ok(converter.finish());
    }
    if validate_compaction_json_completion(&upstream_json, wire).is_err() {
        converter.fail("上游压缩摘要未正常完成".to_string(), Some("compaction_incomplete".to_string()));
        return Ok(converter.finish());
    }
    converter.completed = true;
    converter.push_summary_text(&text);
    Ok(converter.finish())
}

pub(crate) fn validate_compaction_json_completion(
    body: &Value,
    wire: UpstreamWireApi,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        body.get("error").is_none_or(Value::is_null),
        "压缩上游返回错误"
    );
    let complete = match wire {
        UpstreamWireApi::Responses => {
            body.get("status").and_then(Value::as_str) == Some("completed")
        }
        UpstreamWireApi::ChatCompletions => {
            body.pointer("/choices/0/finish_reason")
                .and_then(Value::as_str)
                == Some("stop")
        }
        UpstreamWireApi::AnthropicMessages => matches!(
            body.get("stop_reason").and_then(Value::as_str),
            Some("end_turn" | "stop_sequence")
        ),
        UpstreamWireApi::Gemini => matches!(
            body.pointer("/candidates/0/finishReason")
                .or_else(|| body.pointer("/response/candidates/0/finishReason"))
                .and_then(Value::as_str),
            Some("STOP")
        ),
        _ => false,
    };
    anyhow::ensure!(complete, "压缩上游没有正常完成状态");
    Ok(())
}
/// 从 Responses JSON 响应（`output[].content[].text`）提取 assistant 文本。
fn extract_summary_text_from_responses(response: &Value) -> String {
    let Some(items) = response.get("output").and_then(Value::as_array) else {
        return String::new();
    };
    let mut texts = Vec::new();
    for item in items {
        let text = extract_summary_text_from_response_item(item);
        if !text.is_empty() {
            texts.push(text);
        }
    }
    texts.join("\n")
}

fn extract_summary_text_from_response_item(item: &Value) -> String {
    match item.get("type").and_then(Value::as_str) {
        Some("message") => item
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// 从 Chat Completions JSON 响应提取 assistant 文本。
fn extract_summary_text_from_chat(response: &Value) -> String {
    response
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn response_body_is_stream(content_type: &str, body: &[u8]) -> bool {
    if content_type.contains("text/event-stream") {
        return true;
    }
    let trimmed = body
        .iter()
        .copied()
        .skip_while(|byte| byte.is_ascii_whitespace())
        .take(6)
        .collect::<Vec<_>>();
    trimmed.starts_with(b"data:") || trimmed.starts_with(b"event:")
}

fn output_compaction_count(output: Option<&Value>) -> Option<usize> {
    let items = output?.as_array()?;
    let compactions = items
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some(COMPACTION_OUTPUT_TYPE));
    if compactions
        .clone()
        .any(|item| usable_compaction_content(item).is_none())
    {
        return Some(0);
    }
    Some(compactions.count())
}

pub(crate) async fn read_limited_upstream_body(
    response: &mut reqwest::Response,
    limit: usize,
) -> anyhow::Result<Vec<u8>> {
    read_limited_body_with_wait(response, limit, None).await?
}

/// 上游 2xx 响应体的读取上限（64 MiB）：防止异常或恶意超大响应把内存撑爆。
pub(crate) const UPSTREAM_SUCCESS_BODY_READ_LIMIT: usize = 64 * 1024 * 1024;

/// 上游错误响应体的读取上限（#3362）：错误页 / 错误 JSON 正常只有几 KB。
pub(crate) const UPSTREAM_ERROR_BODY_READ_LIMIT: usize = 4 * 1024 * 1024;

/// 读上游响应体，最多 `limit` 字节；超出部分截断丢弃（错误体只用于展示与分类，截断比失败更有用）。
pub(crate) async fn read_truncated_upstream_body(
    response: &mut reqwest::Response,
    limit: usize,
    wait: Option<crate::launcher::UpstreamWait<'_>>,
) -> anyhow::Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let next = match wait {
            Some(wait) => wait.run(response.chunk()).await.map_err(buffered_chat::Aborted)?,
            None => response.chunk().await,
        };
        let Some(chunk) = next.map_err(reqwest::Error::without_url)? else { break };
        let room = limit.saturating_sub(body.len());
        if chunk.len() >= room {
            body.extend_from_slice(&chunk[..room]);
            break;
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// 外层错误是用户取消或空闲超时，必须立刻结束编排，不能触发搜索降级或重试。
/// 内层保留原有的响应体读取错误处理。
pub(crate) async fn read_limited_body_with_wait(
    response: &mut reqwest::Response,
    limit: usize,
    wait: Option<crate::launcher::UpstreamWait<'_>>,
) -> anyhow::Result<anyhow::Result<Vec<u8>>> {
    if response.content_length().is_some_and(|length| length > limit as u64) {
        return Ok(Err(anyhow::anyhow!("上游响应体超过 {limit} 字节限制")));
    }
    let mut body = Vec::new();
    loop {
        let next = match wait {
            Some(wait) => wait.run(response.chunk()).await?,
            None => response.chunk().await,
        };
        match next {
            Ok(Some(chunk)) if body.len().saturating_add(chunk.len()) <= limit => body.extend_from_slice(&chunk),
            Ok(Some(_)) => return Ok(Err(anyhow::anyhow!("上游响应体超过 {limit} 字节限制"))),
            Ok(None) => return Ok(Ok(body)),
            Err(error) => return Ok(Err(error.without_url().into())),
        }
    }
}

fn usable_compaction_content(item: &Value) -> Option<&str> {
    item.get("encrypted_content")?
        .as_str()
        .filter(|content| !content.trim().is_empty())
}

fn json_compaction_count(value: &Value) -> Option<usize> {
    if let Some(count) = output_compaction_count(value.get("output")) {
        return Some(count);
    }
    value
        .get("response")
        .and_then(|response| output_compaction_count(response.get("output")))
}

/// 按 Codex 实际消费的 SSE item-done 事件统计原生压缩项。
/// 非流式调用仍兼容 JSON output，但流式请求不能把 JSON 当作原生 v2 透传。
fn upstream_compaction_item_count(body: &[u8], content_type: &str) -> Option<usize> {
    if response_body_is_stream(content_type, body) {
        let text = std::str::from_utf8(body).ok()?.replace("\r\n", "\n");
        let mut count = 0;
        let mut completed = false;
        let tail = text.rsplit("\n\n").next().unwrap_or("");
        if tail.lines().any(|line| !line.trim().is_empty() && !line.starts_with(':')) { return None; }
        for block in text.split("\n\n") {
            let mut event_name = None;
            let mut data_parts = Vec::new();
            for line in block.lines() {
                if let Some(event) = strip_sse_field(line, "event") {
                    event_name = Some(event.trim());
                }
                if let Some(data) = strip_sse_field(line.trim_end_matches('\r'), "data") {
                    data_parts.push(data);
                }
            }
            if data_parts.is_empty() {
                continue;
            }
            let data = data_parts.join("\n");
            if data.trim() == "[DONE]" {
                continue;
            }
            let json = serde_json::from_str::<Value>(&data).ok()?;
            let event = event_name.or_else(|| json.get("type").and_then(Value::as_str));
            if completed { return None; }
            match event {
                Some("response.output_item.done")
                    if json
                        .get("item")
                        .and_then(|item| item.get("type"))
                        .and_then(Value::as_str)
                        == Some(COMPACTION_OUTPUT_TYPE) =>
                {
                    if usable_compaction_content(json.get("item")?).is_none() {
                        return Some(0);
                    }
                    count += 1;
                }
                Some("response.completed") => {
                    json.get("response")?.get("id")?.as_str()?;
                    if matches!(json.pointer("/response/status").and_then(Value::as_str), Some("failed" | "incomplete")) { return None; }
                    completed = true;
                }
                Some("response.failed" | "response.incomplete" | "error") => return None,
                _ => {}
            }
        }
        return completed.then_some(count);
    }
    let Ok(json) = serde_json::from_slice::<Value>(body) else {
        return None;
    };
    if json.get("error").is_some_and(|error| !error.is_null())
        || json.get("status").and_then(Value::as_str).is_some_and(|status| status != "completed")
    { return None; }
    json_compaction_count(&json)
}

fn compaction_input_rejected(status_code: u16, body: &[u8]) -> bool {
    if status_code != 400 && status_code != 422 {
        return false;
    }
    // 只读取错误本身，避免回显请求中的 trigger 让无关参数错误触发降级。
    let text = match serde_json::from_slice::<Value>(body) {
        Ok(json) => {
            let error = json.get("error").unwrap_or(&json);
            [
                error.as_str(),
                error.get("message").and_then(Value::as_str),
                error.get("code").and_then(Value::as_str),
                error.get("param").and_then(Value::as_str),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ")
        }
        Err(_) => String::from_utf8_lossy(body).into_owned(),
    }
    .to_ascii_lowercase();
    // #3101：ChatGPT 订阅共享（「ChatGPT API」上游，api.openai.com + ChatGPT 登录）按白名单收输入项，
    // compaction_trigger 不在其中；报错只列白名单、不点名被拒的项，只能按错误码认。
    // 这里只用于带 trigger 的探测请求：若真正被拒的是历史里别的项，降级重发后上游会再报同样的错，原样交回。
    if text.contains("subscription_sharing_unsupported_capability") {
        return true;
    }
    let unrecognized = text.contains("unknown")
        || text.contains("unrecognized")
        || text.contains("unsupported")
        || text.contains("unexpected")
        || text.contains("not supported")
        || text.contains("invalid type")
        || text.contains("invalid_type")
        || text.contains("additional propert");
    text.contains(COMPACTION_TRIGGER_TYPE) && unrecognized
}

#[cfg(test)]
mod compaction_input_rejected_tests {
    use super::compaction_input_rejected;

    /// #3371：Kimi Code 官方 Responses 拒收 compaction_trigger 时的错误正文。
    const KIMI_COMPACTION_TRIGGER_REJECTION: &[u8] = br#"{"error":{"code":"invalid_request_error","message":"invalid_request_error: invalid_request_error: input.8: item type \"compaction_trigger\" is not supported","type":"invalid_request_error"}}"#;

    #[test]
    fn kimi_official_compaction_trigger_rejection_is_recognized() {
        assert!(compaction_input_rejected(400, KIMI_COMPACTION_TRIGGER_REJECTION));
        assert!(compaction_input_rejected(422, KIMI_COMPACTION_TRIGGER_REJECTION));
        assert!(!compaction_input_rejected(401, KIMI_COMPACTION_TRIGGER_REJECTION));
    }
}

fn sse_block_type(block: &str) -> Option<String> {
    let mut event_name = None;
    let mut data_parts = Vec::new();
    for line in block.lines() {
        if let Some(event) = strip_sse_field(line, "event") {
            event_name = Some(event.trim().to_string());
        }
        if let Some(data) = strip_sse_field(line.trim_end_matches('\r'), "data") {
            data_parts.push(data);
        }
    }
    // 与转发层一致：部分中转固定写 event: message，真实终态只在 data.type。
    // 整段缓冲漏掉完成事件会把正常 EOF 当成断流，重复发起已经完成的请求。
    #[derive(serde::Deserialize)]
    struct EventType {
        #[serde(rename = "type")]
        name: Option<String>,
        error: Option<serde::de::IgnoredAny>,
    }
    // 只反序列化顶层类型，不为完成事件中回显的长消息、图片等再次构建整棵 JSON。
    let data = data_parts.join("\n");
    if let Ok(event) = serde_json::from_str::<EventType>(data.trim()) {
        if let Some(name) = event.name.filter(|name| !name.is_empty()) {
            return Some(name);
        }
        if event.error.is_some() && matches!(event_name.as_deref(), None | Some("" | "message" | "error"))
            && serde_json::from_str(&data).is_ok_and(|value| untyped_stream_error(&value))
        {
            return Some("error".into());
        }
    }
    event_name.filter(|name| !name.is_empty())
}

fn upstream_has_terminal_failure(body: &[u8], content_type: &str) -> bool {
    if response_body_is_stream(content_type, body) {
        let text = String::from_utf8_lossy(body).replace("\r\n", "\n");
        return text.split("\n\n").any(|block| {
            matches!(
                sse_block_type(block).as_deref(),
                Some("response.failed" | "response.incomplete" | "error")
            )
        });
    }
    serde_json::from_slice::<Value>(body).is_ok_and(|json| {
        json.get("error").is_some_and(|error| !error.is_null())
            || matches!(
                json.get("status").and_then(Value::as_str),
                Some("failed" | "incomplete")
            )
    })
}

fn render_native_compaction_as_sse(body: &[u8]) -> Option<Vec<u8>> {
    let json = serde_json::from_slice::<Value>(body).ok()?;
    let response = if json.get("output").is_some() {
        json
    } else {
        json.get("response")?.clone()
    };
    let output = response.get("output")?.as_array()?;
    let mut compaction_items = output.iter().filter(|item| {
        item.get("type").and_then(Value::as_str) == Some(COMPACTION_OUTPUT_TYPE)
            && usable_compaction_content(item).is_some()
    });
    let item = compaction_items.next()?.clone();
    if compaction_items.next().is_some() {
        return None;
    }
    let mut sse = String::new();
    let mut created_response = response.clone();
    created_response["status"] = json!("in_progress");
    created_response["output"] = json!([]);
    push_sse(
        &mut sse,
        "response.created",
        json!({
            "type": "response.created",
            "sequence_number": 0,
            "response": created_response
        }),
    );
    push_sse(
        &mut sse,
        "response.output_item.added",
        json!({
            "type": "response.output_item.added",
            "sequence_number": 1,
            "output_index": 0,
            "item": item
        }),
    );
    push_sse(
        &mut sse,
        "response.output_item.done",
        json!({
            "type": "response.output_item.done",
            "sequence_number": 2,
            "output_index": 0,
            "item": item
        }),
    );
    push_sse(
        &mut sse,
        "response.completed",
        json!({
            "type": "response.completed",
            "sequence_number": 3,
            "response": response
        }),
    );
    sse.push_str("data: [DONE]\n\n");
    Some(sse.into_bytes())
}

fn incomplete_compaction_stream(_body: &[u8]) -> Vec<u8> {
    // 验收未完成时绝不能先交付部分 checkpoint，再追加一个失败事件。
    let mut output = String::new();
    push_sse(
        &mut output,
        "response.failed",
        json!({
            "type": "response.failed",
            "response": {
                "id": "resp_compact_incomplete",
                "status": "failed",
                "error": {
                    "message": "remote compaction v2 stream closed before response.completed",
                    "type": "stream_error"
                }
            }
        }),
    );
    output.into_bytes()
}

#[derive(Debug)]
struct NativeCompactionUnsupported {
    message: &'static str,
}

impl NativeCompactionUnsupported {
    fn history() -> Self {
        Self {
            message: "This compaction checkpoint cannot be converted to a text summary. Use a compatible Responses upstream or start a new conversation.",
        }
    }
}

impl std::fmt::Display for NativeCompactionUnsupported {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for NativeCompactionUnsupported {}

fn native_compaction_unsupported_result(
    error: anyhow::Error,
) -> anyhow::Result<UpstreamProxyResponse> {
    if error
        .downcast_ref::<NativeCompactionUnsupported>()
        .is_some()
    {
        let body = json!({
            "error": {
                "message": error.to_string(),
                "type": "compaction_incompatible",
                "code": "native_compaction_unsupported"
            }
        });
        Ok(UpstreamProxyResponse {
            web_search_context: None,
            status_code: 400,
            content_type: "application/json".to_string(),
            is_stream: false,
            wire_api: UpstreamWireApi::Responses,
            upstream_reasoning_included: false,
            compaction: false,
            native_compaction_passthrough: false,
            buffered_body: Some(serde_json::to_vec(&body).unwrap_or_default()),
            stream_prefix: Vec::new(),
            request_trace: None,
            exec_adapted: false,
            exec_outcome: None,
            websocket: None,
            response: None,
        })
    } else {
        Err(error)
    }
}

fn input_has_native_compaction(body: &Value) -> bool {
    let is_native =
        |item: &Value| item.get("type").and_then(Value::as_str) == Some(COMPACTION_OUTPUT_TYPE);
    match body.get("input") {
        Some(Value::Array(items)) => items.iter().any(is_native),
        Some(Value::Object(_)) => is_native(&body["input"]),
        _ => false,
    }
}

/// 只展开带版本标识、可解码的本地摘要；未知/旧格式仍视为原生状态。
fn expand_compaction_item(item: &Value) -> Option<Value> {
    if item.get("type").and_then(Value::as_str) != Some(COMPACTION_OUTPUT_TYPE) {
        return None;
    }
    let encoded = item
        .get("encrypted_content")?
        .as_str()?
        .strip_prefix(LOCAL_COMPACTION_PREFIX)?;
    let summary: String = serde_json::from_str(encoded).ok()?;
    if summary.trim().is_empty() {
        return None;
    }
    let mut text = COMPACTION_REPLAY_PREFIX.to_string();
    text.push_str(&summary);
    Some(json!({
        "type": "message",
        "role": "user",
        "content": [{ "type": "input_text", "text": text }]
    }))
}

/// 原生压缩项（#3106）降级成的占位说明：写给模型看，措辞与 [`COMPACTION_REPLAY_PREFIX`] 一样用英文。
const NATIVE_COMPACTION_PLACEHOLDER: &str = "[Context note] The earlier part of this conversation was compacted by a different provider. That compaction summary is stored in an encrypted format that cannot be read under the current protocol, so the earlier context has been omitted. Continue from the remaining conversation, and ask the user if essential earlier details are missing.";

/// 把展开本地摘要后仍留在 input 里的原生 compaction 项（Responses 原生上游签发的 Fernet 密文，
/// 网关无法解密）换成一条 user 占位说明，返回替换了几项。
/// 位置不变：compaction 项本来就代替压缩前的整段历史，占位说明留在原处，前后顺序与配对不受影响。
fn degrade_native_compaction_history(body: &mut Value) -> usize {
    let placeholder = || {
        json!({
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": NATIVE_COMPACTION_PLACEHOLDER }]
        })
    };
    let is_native =
        |item: &Value| item.get("type").and_then(Value::as_str) == Some(COMPACTION_OUTPUT_TYPE);
    let mut degraded = 0;
    match body.get_mut("input") {
        Some(Value::Array(items)) => {
            for item in items.iter_mut() {
                if is_native(item) {
                    *item = placeholder();
                    degraded += 1;
                }
            }
        }
        Some(input @ Value::Object(_)) if is_native(input) => {
            *input = json!([placeholder()]);
            degraded = 1;
        }
        _ => {}
    }
    degraded
}

/// 加密 agent 消息（#3288）降级成的占位说明，措辞对齐 [`NATIVE_COMPACTION_PLACEHOLDER`]。
const ENCRYPTED_AGENT_PLACEHOLDER: &str = "[Context note] An earlier agent message in this conversation was encrypted by a different provider and cannot be read under the current protocol, so its content has been omitted. Continue from the remaining conversation, and ask the user if essential earlier details are missing.";

/// 判断一条消息的 content 是否携带当前协议读不了的加密 agent 内容。
/// 与 `responses_content_to_chat_content` 的 fail-closed 判定保持一致：
/// 只有已确认明文形态且每个片段都非 opaque 的 agent_message 才能透传，其余一律不可读。
fn message_content_has_unreadable_encrypted_content(content: &Value) -> bool {
    // 对象形态的 content 无法透传 encrypted_content（fail closed）。
    if content.get("type").and_then(Value::as_str) == Some("encrypted_content") {
        return true;
    }
    let Some(parts) = content.as_array() else {
        return false;
    };
    let mut fragments: Vec<&str> = Vec::new();
    for part in parts
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("encrypted_content"))
    {
        match part
            .get("encrypted_content")
            .or_else(|| part.get("text"))
            .and_then(Value::as_str)
        {
            Some(value) => fragments.push(value),
            // 缺失或非字符串的加密片段同样读不了（转换层会 fail closed）。
            None => return true,
        }
    }
    if fragments.is_empty() {
        return false;
    }
    !agent_message_has_confirmed_plaintext_shape(content)
        || fragments
            .iter()
            .any(|value| value.is_empty() || encrypted_content_value_is_opaque(value))
}

fn unreadable_agent_message_placeholder() -> Value {
    json!({
        "type": "message",
        "role": "user",
        "content": [{ "type": "input_text", "text": ENCRYPTED_AGENT_PLACEHOLDER }]
    })
}

/// 把上一家 Responses 上游签发、当前协议读不了的加密 agent 消息（#3288：切换供应商后
/// 残留在历史里）换成一条 user 占位说明，返回替换了几项。占位说明留在原处，
/// 前后消息顺序与工具调用配对不受影响。已确认明文形态的 multi_agent v2 消息不受影响。
fn degrade_unreadable_encrypted_agent_history(body: &mut Value) -> usize {
    fn unreadable(item: &Value) -> bool {
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            if item_type == "encrypted_content" {
                return true;
            }
            // 只有 agent_message 的已确认明文形态才允许透传加密片段（见转换层）；
            // 其余 item 类型一律读不了。
            if item_type != "agent_message" {
                return item
                    .get("content")
                    .is_some_and(|content| {
                        content.get("type").and_then(Value::as_str) == Some("encrypted_content")
                            || content.as_array().is_some_and(|parts| {
                                parts.iter().any(|part| {
                                    part.get("type").and_then(Value::as_str) == Some("encrypted_content")
                                })
                            })
                    });
            }
            if item.get("encrypted_content").is_some() {
                return true;
            }
            item.get("content")
                .is_some_and(message_content_has_unreadable_encrypted_content)
        }
    let mut degraded = 0;
    match body.get_mut("input") {
        Some(Value::Array(items)) => {
            for item in items.iter_mut() {
                if unreadable(item) {
                    *item = unreadable_agent_message_placeholder();
                    degraded += 1;
                }
            }
        }
        Some(input @ Value::Object(_)) if unreadable(input) => {
            *input = json!([unreadable_agent_message_placeholder()]);
            degraded = 1;
        }
        _ => {}
    }
    degraded
}

fn expand_local_compaction_history(body: &mut Value) {
    match body.get_mut("input") {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(message) = expand_compaction_item(item) {
                    *item = message;
                }
            }
        }
        Some(input @ Value::Object(_)) => {
            if let Some(message) = expand_compaction_item(input) {
                *input = json!([message]);
            }
        }
        _ => {}
    }
}

impl Default for ChatSseToResponsesConverter {
    fn default() -> Self {
        Self {
            buffer: String::new(),
            utf8_remainder: Vec::new(),
            state: ChatSseState::default(),
            failed: false,
            defer_completion: false,
            saw_done: false,
            trailing_after_done: false,
        }
    }
}

impl ChatSseToResponsesConverter {
    pub fn has_failed(&self) -> bool {
        self.failed
    }

    pub fn has_terminal_event(&self) -> bool {
        self.failed || self.state.completed || self.state.finish_reason.is_some()
    }

    pub fn with_request(original_request: &Value) -> Self {
        Self {
            state: ChatSseState::with_request(original_request),
            ..Self::default()
        }
    }

    /// 显式控制是否为缺 `phase` 的助手消息补阶段标记（#2659），
    /// 避免并发请求或非 Codex 网关客户端受全局状态污染。
    pub fn with_message_phase_fill(mut self, enabled: bool) -> Self {
        self.state.fill_message_phase = enabled;
        self
    }

    /// 服务端 Web Search 需要在 [DONE] 后继续二段模型输出，
    /// 因此第一轮不能立即发送 response.completed。
    pub(crate) fn with_web_search_orchestration(original_request: &Value) -> Self {
        Self {
            state: ChatSseState::with_request_and_web_search(original_request, true),
            defer_completion: true,
            ..Self::default()
        }
    }

    pub(crate) fn saw_done(&self) -> bool {
        self.saw_done
    }

    pub(crate) fn model(&self) -> &str {
        &self.state.model
    }

    pub(crate) fn latest_usage(&self) -> Option<&Value> {
        self.state.latest_usage.as_ref()
    }

    pub(crate) fn turn_usage(&self) -> Option<&Value> {
        self.state.turn_usage.as_ref()
    }

    /// 本次请求的用量（请求日志 / 网关用量统计用），按上游原始 usage 解析，
    /// 口径与非流式请求一致（#2803）。
    pub(crate) fn request_usage(&self) -> Option<crate::request_log::RequestUsage> {
        self.state
            .upstream_usage
            .as_ref()
            .and_then(crate::request_log::usage_from_usage_value)
    }

    pub(crate) fn final_response_usage(&self) -> Option<crate::request_log::FinalResponseUsage> {
        if self.failed
            || self.trailing_after_done
            || !self.buffer.trim().is_empty()
            || !self.utf8_remainder.is_empty()
        {
            return None;
        }
        self.state.final_response_usage.clone()
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<u8> {
        if self.failed || self.saw_done {
            if self.saw_done && bytes.iter().any(|byte| !byte.is_ascii_whitespace()) {
                self.trailing_after_done = true;
            }
            self.buffer = String::new();
            self.utf8_remainder = Vec::new();
            return Vec::new();
        }
        let mut buffer = std::mem::take(&mut self.buffer);
        let previous = buffer.len();
        append_utf8_safe(&mut buffer, &mut self.utf8_remainder, bytes);
        let mut output = String::new();
        consume_sse_blocks(&mut buffer, previous, |block| {
            self.handle_block(block, &mut output, false);
            !self.failed && !self.saw_done
        });
        if self.failed || self.saw_done {
            // [DONE] 后若有非空白尾部，只记布尔标志供 final_response_usage 拒绝回执，
            // 立即释放缓冲并忽略后续字节，不再保留 4 MiB 也不再调用 shrink_to_fit（#3362）。
            if self.saw_done && (!buffer.trim().is_empty() || !self.utf8_remainder.is_empty()) {
                self.trailing_after_done = true;
            }
            self.utf8_remainder = Vec::new();
            return output.into_bytes();
        }
        // #3362：未结束的事件最多缓冲 4 MiB（与 ResponsesSseTransformer 的单事件上限一致），
        // 畸形 / 不换行的上游流不能把缓冲无限撑大。
        if buffer.len() > CHAT_SSE_MAX_BUFFER_BYTES {
            self.failed = true;
            self.state.failed_with_code(
                &mut output,
                format!(
                    "上游 SSE 事件超过 {} MiB 仍未结束，已中止转换",
                    CHAT_SSE_MAX_BUFFER_BYTES / (1024 * 1024)
                ),
                Some("stream_error".to_string()),
                Some(CHAT_SSE_EVENT_TOO_LARGE_CODE),
            );
            self.utf8_remainder = Vec::new();
            return output.into_bytes();
        }
        self.buffer = buffer;
        output.into_bytes()
    }

    /// 只在 HTTP 正常结束后消费缺空行的最后一帧。先处理尾帧，再由调用方判定
    /// finish_reason / [DONE]，不能把 usage 或 EOF 本身当作完成信号。
    pub(crate) fn flush_eof(&mut self) -> Vec<u8> {
        if self.failed || self.saw_done || self.state.completed {
            return Vec::new();
        }
        let block = std::mem::take(&mut self.buffer);
        let mut output = String::new();
        if !self.utf8_remainder.is_empty() {
            self.fail_incomplete_into(&mut output);
        } else if !block.trim().is_empty() {
            self.handle_block(&block, &mut output, true);
        }
        output.into_bytes()
    }

    fn fail_incomplete_into(&mut self, output: &mut String) {
        self.failed = true;
        self.state.failed_into(
            output,
            crate::launcher::STREAM_CUT_MESSAGE.to_string(),
            Some(STREAM_INCOMPLETE_CODE.to_string()),
        );
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let mut output = self.flush_eof();
        let mut tail = String::new();
        if !self.defer_completion && !self.has_terminal_event() {
            self.fail_incomplete_into(&mut tail);
        } else if !self.failed {
            self.state.finalize_into(&mut tail);
        }
        output.extend_from_slice(tail.as_bytes());
        output
    }

    /// 从已流式转换的第一轮 Chat SSE 中提取消息，用于构造二段请求。
    pub(crate) fn parsed_chat_response(&self) -> crate::web_search::ParsedChatResponse {
        self.state.parsed_chat_response()
    }

    /// 暂停第一轮流，保留 response.created 与已完成 item；
    /// web_search_call 保持 in_progress，等待搜索结果后决定完成或失败。
    pub(crate) fn pause_for_web_search(&mut self) -> Vec<u8> {
        let mut output = String::new();
        self.state.pause_for_web_search_into(&mut output);
        output.into_bytes()
    }

    pub(crate) fn complete_web_search_calls(&mut self) -> Vec<u8> {
        let mut output = String::new();
        self.state
            .complete_web_search_calls_into(&mut output, "completed");
        output.into_bytes()
    }

    /// 混合调用时，web_search 已由 complete_web_search_calls 收敛，剩余的
    /// 客户端工具在这里按原类型（custom_tool_call / function_call）落成
    /// done item。必须在 push_web_search_results 之前调用，保证 done 事件
    /// 按 output_index 顺序发出。
    pub(crate) fn complete_client_tool_calls(&mut self) -> Vec<u8> {
        let mut output = String::new();
        self.state
            .complete_streamed_tool_calls_into(&mut output, "completed");
        output.into_bytes()
    }

    /// 混合调用时，把服务端搜索结果落成 reasoning item。
    /// 客户端工具由 Codex 执行；主时间线只显示为可折叠思考内容，
    /// 下轮历史仍会转换成 reasoning_content，搜索结果不会丢。
    pub(crate) fn push_web_search_results(
        &mut self,
        outputs: &[crate::web_search::WebSearchToolOutput],
    ) -> Vec<u8> {
        let mut output = String::new();
        self.state
            .push_web_search_results_into(&mut output, outputs);
        output.into_bytes()
    }

    /// 搜索失败时也必须把 web_search_call 显式落盘为失败 item，不能静默丢弃。
    pub(crate) fn fail_web_search_calls(
        &mut self,
        message: String,
        error_type: Option<String>,
    ) -> Vec<u8> {
        let mut output = String::new();
        self.state
            .complete_web_search_calls_into(&mut output, "failed");
        let mut bytes = output.into_bytes();
        bytes.extend(self.fail(message, error_type));
        bytes
    }

    /// Web 搜索降级：只把当前未完成的 web_search_call 收敛成带错误信息的
    /// failed item，不调用 fail()，响应仍按正常 completed 收尾。
    /// provider 失败与轮数超限两个分支共用；已流式输出的 reasoning/text
    /// 与已完成轮次的结果都不受影响。
    pub(crate) fn degrade_web_search_calls(&mut self, code: &str, message: String) -> Vec<u8> {
        let mut output = String::new();
        let error = json!({ "code": code, "message": message });
        self.state.complete_web_search_calls_with_error_into(
            &mut output,
            "failed",
            Some(&error),
        );
        output.into_bytes()
    }

    /// 为最终的 response.completed 附加内部可识别元数据。
    /// 不改变正文；与客户端原始 metadata 合并，不认识的客户端会自然忽略。
    pub(crate) fn set_final_response_metadata(&mut self, metadata: Value) {
        self.state.response_metadata = Some(metadata);
    }

    /// 二段输出沿用同一个 response id 与 output_index 序列，不再发送 response.created。
    pub(crate) fn resume_after_web_search(&mut self, first_response_id: &str) {
        self.state.resume_after_web_search(first_response_id);
        self.buffer.clear();
        self.utf8_remainder.clear();
        self.failed = false;
        // 二段仍可能继续调用 web_search；先延迟完成事件，等 launcher 判断没有
        // 新搜索调用后再 finish。
        self.defer_completion = true;
        self.saw_done = false;
        self.trailing_after_done = false;
        self.state.completed = false;
    }

    /// 兼容二段上游返回 JSON：作为单块 Chat SSE 送入同一个续接转换器。
    pub(crate) fn push_parsed_chat_response(
        &mut self,
        parsed: &crate::web_search::ParsedChatResponse,
    ) -> Vec<u8> {
        // ChatSseState 只消费 `choices[].delta`；非流式 JSON 的完整 message
        // 必须转换成一次性 delta，否则文本和工具调用会被静默丢弃。
        let chat_json = json!({
            "id": parsed.id,
            "model": parsed.model,
            "choices": [{
                "finish_reason": parsed.finish_reason,
                "delta": parsed.message
            }],
            "usage": parsed.usage
        });
        let mut block = String::from("data: ");
        block.push_str(&chat_json.to_string());
        block.push_str("\n\ndata: [DONE]\n\n");
        self.push_bytes(block.as_bytes())
    }

    pub fn fail(&mut self, message: String, error_type: Option<String>) -> Vec<u8> {
        let mut output = String::new();
        self.state.failed_into(&mut output, message, error_type);
        self.failed = true;
        self.buffer = String::new();
        self.utf8_remainder = Vec::new();
        output.into_bytes()
    }

    fn handle_block(&mut self, block: &str, output: &mut String, at_eof: bool) {
        if let Some(frames) = sse_repair::joined(block, false) {
            for frame in frames {
                self.handle_block(frame, output, at_eof);
                if self.failed || self.saw_done { break; }
            }
            return;
        }
        if let Some((event, marker)) = split_joined_done(block, false) {
            self.handle_block(event, output, at_eof);
            if !self.failed {
                self.handle_block(marker, output, at_eof);
            }
            return;
        }
        let mut event_name: Option<String> = None;
        let mut data_parts = Vec::new();
        for line in block.lines() {
            if let Some(event) = strip_sse_field(line, "event") {
                event_name = Some(event.trim().to_string());
            }
            if let Some(data) = strip_sse_field(line, "data") {
                data_parts.push(data.to_string());
            }
        }

        if data_parts.is_empty() {
            return;
        }
        let data = data_parts.join("\n");
        if data.trim() == "[DONE]" {
            self.saw_done = true;
            if self.defer_completion {
                return;
            }
            // 兼容省略 finish_reason 的正文流，但单独的 usage + [DONE] 没有回答。
            if self.state.finish_reason.is_none()
                && self.state.text.text.is_empty()
                && self.state.inline_think.buffer.is_empty()
                && self.state.tools.is_empty()
            {
                self.fail_incomplete_into(output);
                return;
            }
            self.state.finalize_into(output);
            return;
        }

        let Ok(chunk) = serde_json::from_str::<Value>(&data) else {
            if at_eof || self.state.hold_tools {
                self.fail_incomplete_into(output);
            }
            return;
        };
        if event_name.as_deref() == Some("error") || chunk.get("error").is_some_and(|e| !e.is_null()) {
            let (message, error_type) = extract_chat_sse_error(&chunk);
            let error = chunk.get("error").unwrap_or(&chunk);
            let code = error.get("code").and_then(Value::as_str).filter(|s| !s.is_empty());
            self.state.failed_with_code(output, message, error_type, code);
            self.failed = true;
            return;
        }
        self.state.handle_chat_chunk_into(&chunk, output);
        // DeepSeek 会以 finish_reason 表示推理资源不足，后续仍可能有 [DONE]。
        if self.state.finish_reason.as_deref() == Some("insufficient_system_resource") {
            self.state.failed_into(
                output,
                "上游推理资源不足，响应未完成".to_string(),
                self.state.finish_reason.clone(),
            );
            self.failed = true;
        }
    }
}

pub fn is_responses_proxy_path(path: &str) -> bool {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    matches!(
        path,
        "/responses"
            | "/v1/responses"
            | "/v1/v1/responses"
            | "/codex/v1/responses"
            | "/responses/compact"
            | "/v1/responses/compact"
            | "/v1/v1/responses/compact"
            | "/codex/v1/responses/compact"
    )
}

pub fn is_responses_compact_proxy_path(path: &str) -> bool {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    matches!(
        path,
        "/responses/compact"
            | "/v1/responses/compact"
            | "/v1/v1/responses/compact"
            | "/codex/v1/responses/compact"
    )
}

pub fn is_chat_completions_proxy_path(path: &str) -> bool {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    matches!(
        path,
        "/chat/completions"
            | "/v1/chat/completions"
            | "/v1/v1/chat/completions"
            | "/codex/v1/chat/completions"
    )
}

pub fn is_models_proxy_path(path: &str) -> bool {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    matches!(
        path,
        "/models" | "/v1/models" | "/v1/v1/models" | "/codex/v1/models"
    )
}

pub fn is_audio_transcriptions_proxy_path(path: &str) -> bool {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    matches!(
        path,
        "/audio/transcriptions"
            | "/v1/audio/transcriptions"
            | "/v1/v1/audio/transcriptions"
            | "/codex/v1/audio/transcriptions"
    )
}

pub fn is_image_generations_proxy_path(path: &str) -> bool {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    matches!(
        path,
        "/images/generations"
            | "/v1/images/generations"
            | "/v1/v1/images/generations"
            | "/codex/v1/images/generations"
    )
}

pub fn is_image_edits_proxy_path(path: &str) -> bool {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    matches!(
        path,
        "/images/edits" | "/v1/images/edits" | "/v1/v1/images/edits" | "/codex/v1/images/edits"
    )
}

pub async fn open_responses_proxy_request(
    body: &str,
    original_user_agent: Option<&str>,
) -> anyhow::Result<UpstreamProxyResponse> {
    open_responses_proxy_request_for_path(body, original_user_agent, "/responses").await
}

pub async fn open_responses_proxy_request_for_path(
    body: &str,
    original_user_agent: Option<&str>,
    request_path: &str,
) -> anyhow::Result<UpstreamProxyResponse> {
    open_responses_proxy_request_for_path_with_beta(body, original_user_agent, request_path, None)
        .await
}

/// 只转发客户端声明的 beta 能力，不转发客户端鉴权。
pub async fn open_responses_proxy_request_for_path_with_beta(
    body: &str,
    original_user_agent: Option<&str>,
    request_path: &str,
    beta_features: Option<&str>,
) -> anyhow::Result<UpstreamProxyResponse> {
    open_responses_proxy_request_for_path_with_session_headers(
        body,
        original_user_agent,
        request_path,
        beta_features,
        ProxySessionHeaders::default(),
    )
    .await
}

pub async fn open_responses_proxy_request_for_path_with_session_headers(
    body: &str,
    original_user_agent: Option<&str>,
    request_path: &str,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
) -> anyhow::Result<UpstreamProxyResponse> {
    let settings = SettingsStore::default().load().unwrap_or_default();
    open_responses_proxy_request_with_settings_and_user_agent(
        body,
        settings,
        original_user_agent,
        request_path,
        beta_features,
        session_headers,
        None,
        None,
    )
    .await
}

/// 与 `open_responses_proxy_request_for_path_with_session_headers` 相同，
/// 额外带上请求日志 ID，用于在整段缓冲时实时更新输出 token 估算。
pub async fn open_responses_proxy_request_for_path_with_session_headers_and_live_id(
    body: &str,
    original_user_agent: Option<&str>,
    request_path: &str,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    live_request_id: Option<&str>,
) -> anyhow::Result<UpstreamProxyResponse> {
    let settings = SettingsStore::default().load().unwrap_or_default();
    open_responses_proxy_request_with_settings_and_user_agent(
        body,
        settings,
        original_user_agent,
        request_path,
        beta_features,
        session_headers,
        live_request_id,
        None,
    )
    .await
}

pub async fn open_responses_proxy_request_with_settings(
    body: &str,
    settings: crate::settings::BackendSettings,
) -> anyhow::Result<UpstreamProxyResponse> {
    open_responses_proxy_request_with_settings_and_user_agent(
        body,
        settings,
        None,
        "/responses",
        None,
        ProxySessionHeaders::default(),
        None,
        None,
    )
    .await
}

pub async fn open_responses_proxy_request_with_settings_for_path(
    body: &str,
    settings: crate::settings::BackendSettings,
    request_path: &str,
) -> anyhow::Result<UpstreamProxyResponse> {
    open_responses_proxy_request_with_settings_and_user_agent(
        body,
        settings,
        None,
        request_path,
        None,
        ProxySessionHeaders::default(),
        None,
        None,
    )
    .await
}

pub async fn open_responses_proxy_request_with_settings_for_path_and_beta(
    body: &str,
    settings: crate::settings::BackendSettings,
    request_path: &str,
    beta_features: Option<&str>,
) -> anyhow::Result<UpstreamProxyResponse> {
    open_responses_proxy_request_with_settings_for_path_and_session_headers(
        body,
        settings,
        request_path,
        beta_features,
        ProxySessionHeaders::default(),
    )
    .await
}

pub async fn open_responses_proxy_request_with_settings_for_path_and_session_headers(
    body: &str,
    settings: crate::settings::BackendSettings,
    request_path: &str,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
) -> anyhow::Result<UpstreamProxyResponse> {
    open_responses_proxy_request_with_settings_and_user_agent(
        body,
        settings,
        None,
        request_path,
        beta_features,
        session_headers,
        None,
        None,
    )
    .await
}

/// 网关入口：把一个 Responses 请求发往调用方选定的唯一上游。
///
/// 协议转换（Responses → Chat / Anthropic）、官方登录、exec 兼容等与普通代理路径
/// 完全相同；不读当前供应商，也不推进 Codex 的全局轮转状态。
pub async fn open_responses_proxy_request_for_relay(
    body: &str,
    settings: crate::settings::BackendSettings,
    forced: ForcedRelay,
    original_user_agent: Option<&str>,
    request_path: &str,
    session_headers: ProxySessionHeaders<'_>,
    live_request_id: Option<&str>,
) -> anyhow::Result<UpstreamProxyResponse> {
    open_responses_proxy_request_with_settings_and_user_agent(
        body,
        settings,
        original_user_agent,
        request_path,
        None,
        session_headers,
        live_request_id,
        Some(forced),
    )
    .await
}

/// 拓展的失败重试（gateway.error）最多让同一个请求重发几次。
const EXTENSION_RETRY_LIMIT: usize = 3;

#[allow(clippy::too_many_arguments)]
pub(crate) async fn open_responses_proxy_request_with_settings_and_user_agent(
    body: &str,
    settings: crate::settings::BackendSettings,
    original_user_agent: Option<&str>,
    request_path: &str,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    live_request_id: Option<&str>,
    forced: Option<ForcedRelay>,
) -> anyhow::Result<UpstreamProxyResponse> {
    // 网关在候选循环外层处理取消，避免把取消算成供应商失败并换 Key。
    let gateway_attempt = forced.as_ref().is_some_and(|relay| relay.gateway_retry.is_some());
    // 拓展中间件加的请求头只在这一次请求里有效。
    let open = crate::extension_gateway::EXTENSION_HEADERS
        // 装箱：整条代理请求的 future 很大，debug 构建下内联在栈上会把常驻 helper 的线程栈撑爆。
        .scope(
            std::cell::RefCell::new(Vec::new()),
            crate::extension_gateway::REQUEST_SESSION.scope(
                std::cell::RefCell::new(String::new()),
                Box::pin(open_responses_proxy_request_with_extensions(
                    body, settings, original_user_agent, request_path, beta_features, session_headers, live_request_id, forced,
                )),
            ),
        );
    // 直连在响应头、预读、退避阶段还没进入流式转发，也要能中断整个请求（#3667）。
    tokio::select! {
        biased;
        _ = crate::request_log::wait_cancelled(live_request_id), if !gateway_attempt => {
            anyhow::bail!("请求已在请求日志中手动取消");
        }
        result = open => result,
    }
}

#[allow(clippy::too_many_arguments)]
async fn open_responses_proxy_request_with_extensions(
    body: &str,
    settings: crate::settings::BackendSettings,
    original_user_agent: Option<&str>,
    request_path: &str,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    live_request_id: Option<&str>,
    forced: Option<ForcedRelay>,
) -> anyhow::Result<UpstreamProxyResponse> {
    // 拓展的网关请求中间件：在 Codex++ 自己的转换之前改写原始 Responses 请求，每个请求只跑一次
    // （失败重试不再重跑）。没有拓展声明时零开销。
    let mut request_json: Value = serde_json::from_str(body)?;
    if let Some(session) = request_json.get("prompt_cache_key").and_then(Value::as_str) {
        crate::extension_gateway::set_request_session(session);
    }
    let prepared = match crate::extension_gateway::apply_request_with_limits(&mut request_json, request_path).await {
        Ok(prepared) => prepared,
        Err(reason) => return extension_rejected_response(&reason),
    };
    Box::pin(open_with_request_limits(
        request_json, (!prepared.needs_snapshot).then_some(body),
        settings, original_user_agent, request_path, beta_features,
        session_headers, live_request_id, forced, prepared.limits,
    )).await
}

// 用户设置里的 0 表示不限次数，拓展上限 0 必须关掉本次重试，不能直接写回次数。
fn restrict_auto_retries(settings: &mut crate::settings::BackendSettings, remaining: Option<u32>) {
    let Some(limit) = remaining else { return };
    if limit == 0 {
        settings.protocol_proxy_auto_retry = false;
    } else if settings.protocol_proxy_auto_retry_max_attempts == 0
        || settings.protocol_proxy_auto_retry_max_attempts > limit
    {
        settings.protocol_proxy_auto_retry_max_attempts = limit;
    }
}

/// 首次请求移交已解析的 JSON。只在拓展明确要求重试时重新解析，避免在等响应头时
/// 同时保留两棵 JSON 和额外的序列化正文（#3362）。失败降级选择的模型沿用到后续尝试。
struct RequestReplay<'a> {
    body: std::borrow::Cow<'a, str>,
    model: Option<String>,
}

impl<'a> RequestReplay<'a> {
    /// 拷贝重放用的正文走可失败序列化（#3362）：申请不到内存时回 503，而不是 abort。
    fn new(request: &Value, original: Option<&'a str>) -> Result<Self, LocalMemoryPressure> {
        let body = match original {
            Some(body) => std::borrow::Cow::Borrowed(body),
            None => {
                let bytes = serialize_json_fallible(request, 0)?;
                // serde_json 只写出合法 UTF-8；from_utf8 只校验、不复制。
                let text = String::from_utf8(bytes)
                    .map_err(|error| LocalMemoryPressure { written_bytes: error.as_bytes().len() })?;
                std::borrow::Cow::Owned(text)
            }
        };
        Ok(Self { body, model: None })
    }

    fn retry(&mut self, model: Option<String>) -> anyhow::Result<Value> {
        if model.is_some() {
            self.model = model;
        }
        let mut body = serde_json::from_str::<Value>(&self.body)?;
        if let Some(model) = &self.model {
            anyhow::ensure!(body.is_object(), "重试换模型需要 JSON 对象");
            body["model"] = Value::String(model.clone());
        }
        Ok(body)
    }
}

#[allow(clippy::too_many_arguments)]
async fn open_with_request_limits(
    mut request_json: Value,
    original: Option<&str>,
    settings: crate::settings::BackendSettings,
    original_user_agent: Option<&str>,
    request_path: &str,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    live_request_id: Option<&str>,
    forced: Option<ForcedRelay>,
    limits: crate::extension_gateway::RequestLimits,
) -> anyhow::Result<UpstreamProxyResponse> {
    let mut remaining = limits.max_retries;
    let open = async {
        let _permit = match limits.enter().await {
            Ok(permit) => permit,
            Err(reason) => return extension_rejected_response(reason),
        };
        let mut replay = match (remaining != Some(0))
            .then(|| RequestReplay::new(&request_json, original))
            .transpose()
        {
            Ok(replay) => replay,
            Err(pressure) => return local_memory_pressure_response(&pressure),
        };
        let mut attempt = 0;
        loop {
            let mut current = settings.clone();
            restrict_auto_retries(&mut current, remaining);
            let mut response = match Box::pin(open_responses_proxy_request_once(
                request_json, current, original_user_agent, request_path, beta_features,
                session_headers, live_request_id, forced.clone(),
            )).await {
                Ok(response) => response,
                Err(error) => match local_memory_pressure_of(&error) {
                    Some(pressure) => return local_memory_pressure_response(&pressure),
                    None => return Err(error),
                },
            };
            // 请求避震和 gateway.error 共用拓展声明的上限，重试或降级时不重置。
            if let Some(left) = remaining.as_mut()
                && let Some(trace) = &response.request_trace
            {
                *left = left.saturating_sub(trace.auto_retries);
            }
            if response.is_success() || attempt >= EXTENSION_RETRY_LIMIT || remaining == Some(0) {
                return Ok(response);
            }
            match crate::extension_gateway::decide_retry(&mut response, request_path, attempt).await {
                Some(decision) => {
                    attempt += 1;
                    remaining = remaining.map(|left| left.saturating_sub(1));
                    let Some(replay) = replay.as_mut() else { return Ok(response) };
                    tokio::time::sleep(decision.delay).await;
                    request_json = replay.retry(decision.model)?;
                }
                None => return Ok(response),
            }
        }
    };
    // 截止时间包住整条重试链，不修改各阶段原有超时。到期按本地拒绝结束，
    // 不能作为网络故障再进 gateway.error 或触发网关切换候选。
    match limits.open_timeout {
        Some(timeout) => match tokio::time::timeout(timeout, open).await {
            Ok(result) => result,
            Err(_) => extension_rejected_response(&format!(
                "网关拓展设置的请求等待上限已到（{} 毫秒），已停止等待上游响应", timeout.as_millis()
            )),
        },
        None => open.await,
    }
}

/// 拓展网关中间件拒绝了这一步：回一个 Codex 能显示原因的 400 错误。
fn extension_rejected_response(reason: &str) -> anyhow::Result<UpstreamProxyResponse> {
    Ok(UpstreamProxyResponse {
        web_search_context: None,
        status_code: 400,
        content_type: "application/json".to_string(),
        is_stream: false,
        wire_api: UpstreamWireApi::Responses,
        upstream_reasoning_included: false,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: Some(serde_json::to_vec(&json!({
            "error": { "type": "invalid_request_error", "code": "extension_rejected", "message": reason }
        }))?),
        stream_prefix: Vec::new(),
        request_trace: None,
        exec_adapted: false,
        exec_outcome: None,
        websocket: None,
        response: None,
    })
}

#[allow(clippy::too_many_arguments)]
async fn open_responses_proxy_request_once(
    mut request_json: Value,
    settings: crate::settings::BackendSettings,
    original_user_agent: Option<&str>,
    request_path: &str,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    live_request_id: Option<&str>,
    forced: Option<ForcedRelay>,
) -> anyhow::Result<UpstreamProxyResponse> {
    expand_local_compaction_history(&mut request_json);
    let local_compaction_request = !is_responses_compact_proxy_path(request_path)
        && !request_has_compaction_trigger(&request_json)
        && local_compaction::is_local_request(&request_json, COMPACTION_SUMMARY_INSTRUCTION);
    let is_stream = request_json
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let source_model = request_json
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    // 聚合指定了审批成员（#2703）、记忆成员（#3539）或命名成员（#3560）时，对应请求先按指定成员解析，
    // 不再交给默认成员 / 轮转（不可用时直接 400 报错，绝不静默改派）。
    let aggregate_model = match if forced.is_some() {
        Ok(None)
    } else {
        crate::aggregate_catalog::resolve_auto_review_member(&settings, &source_model)
            .and_then(|binding| match binding {
                Some(binding) => Ok(Some(binding)),
                None => crate::aggregate_catalog::resolve_title_member(
                    &settings,
                    &source_model,
                    &request_json,
                ),
            })
            .and_then(|binding| match binding {
                Some(binding) => Ok(Some(binding)),
                None => crate::aggregate_catalog::resolve_memory_member(&settings, &source_model),
            })
            .and_then(|binding| match binding {
                Some(binding) => Ok(Some(binding)),
                None => crate::aggregate_catalog::resolve_active_model(&settings, &source_model),
            })
    } {
        Ok(binding) => binding,
        Err(error) => {
            return Ok(UpstreamProxyResponse {
                web_search_context: None,
                status_code: 400,
                content_type: "application/json".to_string(),
                is_stream: false,
                wire_api: UpstreamWireApi::Responses,
                upstream_reasoning_included: false,
                compaction: false,
                native_compaction_passthrough: false,
                buffered_body: Some(serde_json::to_vec(&json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "aggregate_model_unavailable",
                        "message": error.to_string()
                    }
                }))?),
                stream_prefix: Vec::new(),
                request_trace: None,
                exec_adapted: false,
                exec_outcome: None,
                websocket: None,
                response: None,
            });
        }
    };
    if let Some(binding) = &aggregate_model {
        request_json["model"] = Value::String(binding.upstream_model.clone());
    }
    let model_route = if aggregate_model.is_some() || forced.is_some() {
        None
    } else {
        select_model_route(&settings, &source_model)?
    };
    if let Some(route) = &model_route
        && route.upstream_model != source_model
    {
        request_json["model"] = Value::String(route.upstream_model.clone());
    }
    // 后台任务固定模型名映射（#1183/#1446/#1457）：聚合与显式路由都没接住、
    // 且模型不在当前供应商公布集合里时，改写为默认模型再转发。
    // `source_model` 保持原始值，轮转粘性与请求日志仍按用户视角的模型归因。
    if aggregate_model.is_none()
        && model_route.is_none()
        && forced.is_none()
        // 拓展用 gateway.replaces 关掉了目录外模型映射：模型名原样转发，映射由拓展在 request 段自己做。
        && !crate::extension_gateway::builtin_replaced("builtin:unlisted-model-mapping")
        && let Some(replacement) = unlisted_model_replacement(&settings, &source_model)
    {
        log_unlisted_model_mapping(&source_model, &replacement);
        request_json["model"] = Value::String(replacement);
    }
    let model = (!source_model.trim().is_empty()).then(|| source_model.clone());
    let context = RotationContext {
        conversation_id: conversation_id_from_responses_request(&request_json),
        model,
    };
    let (relay, relays) = if let Some(forced) = &forced {
        (forced.relay.clone(), vec![forced.relay.clone()])
    } else if let Some(binding) = &aggregate_model {
        (binding.relay.clone(), vec![binding.relay.clone()])
    } else if let Some(route) = &model_route {
        (route.relay.clone(), vec![route.relay.clone()])
    } else if let Some(id) = crate::responses_websocket::pinned_relay() {
        let relay = settings.relay_profiles.iter().find(|relay| relay.id == id)
            .cloned().ok_or(crate::responses_websocket::ContinuationLost("WS 续接的原供应商已移除，请使用完整上下文开始新响应"))?;
        (relay.clone(), vec![relay])
    } else {
        let relay = crate::relay_rotation::select_relay_for_request(&settings, context)?;
        let mut relays = vec![relay.clone()];
        // 拓展用 gateway.replaces 关掉了内置轮换的失败切换：只用选中的这一个。
        if !crate::extension_gateway::builtin_replaced("builtin:relay-rotation") {
            relays.extend(crate::relay_rotation::fallback_relays_after(
                &settings, &relay.id,
            )?);
        }
        // 拓展网关中间件的 route 段：按拓展给的顺序重排 / 筛选候选供应商。
        let candidates: Vec<Value> = relays
            .iter()
            .map(|item| json!({ "id": item.id, "name": item.name, "protocol": item.protocol }))
            .collect();
        let route_context = json!({ "model": source_model, "conversationId": conversation_id_from_responses_request(&request_json) });
        if let Some(order) = crate::extension_gateway::route_order(&candidates, route_context).await {
            relays = order
                .iter()
                .filter_map(|id| relays.iter().find(|item| &item.id == id).cloned())
                .collect();
        }
        (relays[0].clone(), relays)
    };
    debug_assert_eq!(
        relays.first().map(|item| item.id.as_str()),
        Some(relay.id.as_str())
    );
    // 强制上游同样不推进全局轮转选择器：它不属于当前活动聚合。
    let strict_aggregate_model = aggregate_model.is_some() || forced.is_some();
    let relay_count = relays.len();
    let mut exec_negotiation_used = false;
    // 网关模式（#2802 / #3229）：上游 429 不在这里对同一个 Key 退避重发——那只会让同一个模型在限流中
    // 再挨几次、拖住换 Key；交给网关去冷却这个模型、换下一个，或都在冷却时等最早恢复的那个。
    let gateway_forced = forced.is_some();
    // 网关后面还有别的候选：HTTP 错误交回网关立即换，不在本地占着等。
    let gateway_has_more = forced
        .as_ref()
        .and_then(|forced| forced.gateway_retry.as_ref())
        .is_some_and(|scope| scope.has_more_candidates);
    // 「请求避震」默认关闭，开着才有状态。拓展用 gateway.replaces 关掉了它：上游错误原样交回，
    // 要不要重发交给拓展的 gateway.error。
    // 转给本机网关的第一跳（forced 为 None 且命中 CODEX_GATEWAY_RELAY_ID）不再另跑一遍请求避震：
    // 冷却、换候选与最后候选避震全部由第二跳网关统一执行，避免 429 gateway_keys_cooling
    // 或已耗尽重试的上游错误在第一跳被重复重发与二次整段缓冲（#3916）。
    let mut auto_retry = if forced.as_ref().is_some_and(|forced| !forced.auto_retry)
        || (forced.is_none() && relay.id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID)
        || crate::extension_gateway::builtin_replaced("builtin:auto-retry")
    {
        None
    } else {
        ProxyAutoRetry::from_settings(&settings).map(|mut retry| {
            retry.cap_for_source_model(&source_model);
            retry.gateway_key = forced.as_ref().and_then(|forced| {
                let scope = forced.gateway_retry.as_ref()?;
                let model = forced
                    .upstream_model
                    .clone()
                    .unwrap_or_else(|| source_model.clone());
                Some((scope.key.clone(), model))
            });
            retry
        })
    };
    // 网关的最后一个候选才原地等；还有别的候选时照旧立即换。单次测试（auto_retry = false）要看上游的真实答复。
    let mut concurrency_wait = forced
        .as_ref()
        .filter(|forced| forced.auto_retry && !gateway_has_more)
        .filter(|_| !crate::extension_gateway::builtin_replaced("builtin:auto-retry"))
        .and_then(|forced| {
            let model = forced.upstream_model.clone().unwrap_or_else(|| source_model.clone());
            let key = forced.gateway_retry.as_ref()?.key.clone();
            Some((key, model, ConcurrencyLimitWait::default()))
        });
    let mut request_attempt = 0_usize;
    let buffered_mode = settings.protocol_proxy_auto_retry_mode == "buffered";
    let commit_policy = StreamStartCommitPolicy::from_settings(&settings);
    let mut retry_reasons: Vec<String> = Vec::new();
    // 因别家签发的加密内容被拒而重发的次数（#2777），整个请求共用，不占「请求避震」的预算。
    let mut foreign_retries = 0_u32;
    // 这次请求去掉过别家签发的压缩上下文（#2777）：请求日志里单独标出来，较早的对话内容上游已看不到。
    let mut foreign_compaction_dropped = false;
    // 上游不收推理项的明文 content、已清空后重发过（#2917）：每个请求只重发这一次，不占上面两项的预算。
    let mut reasoning_content_retried = false;
    // 上游明确拒收别家签发的压缩检查点、已生成文字交接后重发过（#3533）：每个请求最多一次。
    let mut foreign_compaction_handoff_retried = false;
    // #3745：只对本次请求中明确拒收重复 namespace 的候选合并历史，换候选恢复原始分布。
    let mut merge_namespaces_for = None;
    // 聚合中转在 200 流里偶发拒收 image_gen 命名空间工具（#3565）：同一成员内原样重发、再去掉生图工具重发。
    let mut tool_retry = responses_tool_retry::ResponsesToolRetry::default();
    // 仅在整段缓冲的 Chat 工具批次校验失败后重放一次已改写的请求。
    let mut chat_replay = None;
    // #3879：哪个候选已经做过 413 缩小重发。每个候选最多一轮，重跑同一候选时不再做。
    let mut payload_shrink_attempted_for: Option<usize> = None;
    let mut request_trace = crate::request_log::RequestTrace {
        model: source_model.clone(),
        ..Default::default()
    };
    // 外层循环负责两件事：按候选成员顺序尝试（成员间失败切换仍是立即的），
    // 以及最后一个候选也失败、且「请求避震」认为可重试时，退避后对这同一个候选重发
    // （只针对当前这个模型，不再从头把每个成员轮一遍）。
    let mut candidate_index = 0_usize;
    'request_attempts: loop {
        if candidate_index >= relay_count {
            anyhow::bail!("未找到可用的聚合供应商成员")
        }
        let attempt = candidate_index;
        candidate_index += 1;
        let relay = relays[attempt].clone();
        let retrying_chat = chat_replay.is_some();
        let is_stream = is_stream && !retrying_chat;
        // 工具拒收重发：直接用上一次实际发出的请求体，不再过中间件和兼容改写，免得改写两遍。
        let tool_replay = tool_retry.begin_attempt(attempt);
        let replaying_tool_request = tool_replay.is_some();
        request_attempt += 1;
        if let Some(id) = live_request_id {
            crate::request_log::update_running_retry(
                id,
                request_attempt as u32,
                retry_reasons.len() as u32,
                retry_reasons.clone(),
            );
            crate::request_log::update_running_phase(id, "requesting");
        }
        let has_more_candidates = attempt + 1 < relay_count;
        // 直连经本地代理时也记下这次尝试开始的时刻，请求日志据此分出「转发前耗时」（#3318）。
        request_trace.attempt_started_at_ms = Some(crate::launcher::current_time_ms());
        validate_upstream(&relay)?;
        if crate::responses_websocket::active() && relay.protocol != crate::settings::RelayProtocol::Responses {
            return Err(crate::responses_websocket::RequiresHttp("此 WS 路径只支持原生 Responses 上游；HTTP/SSE 兼容路由请继续使用 HTTP").into());
        }
        // 官方登录成员：用该账号 OAuth 凭据发往 chatgpt.com，而不是 API Key。
        let official_member =
            crate::official_login::member_uses_official_login_transport(&relay);
        let mut official_credential = if official_member {
            match crate::official_login::resolve_official_credential(&relay, false).await {
                Ok(credential) => Some(credential),
                Err(error) => {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "protocol_proxy.official_login_unavailable",
                        json!({
                            "relayId": relay.id,
                            "relayName": relay.name,
                            "error": error_chain(&error)
                        }),
                    );
                    if !strict_aggregate_model {
                        crate::relay_rotation::record_relay_request_failure(&settings);
                    }
                    if has_more_candidates {
                        continue;
                    }
                    return Err(error);
                }
            }
        } else {
            None
        };
        let official_base = official_member.then(crate::official_login::official_base_url);
        let model_override = match &forced {
            Some(forced) => forced.upstream_model.clone(),
            None => aggregate_model
                .as_ref()
                .map(|binding| binding.upstream_model.clone())
                .or_else(|| aggregate_upstream_model_override(&settings, &relay)),
        };
        let web_search_execution =
            web_search_execution_enabled(&settings, &relay, &request_json, request_path);
        // Codex 托管的网关供应商：这一跳的上游就是本机网关，超时、压缩探测、exec 适配与
        // 加密历史兼容均由第二跳按真实上游各自执行，第一跳只做原样透传（#3916）。
        let via_gateway = relay.id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID;
        // 压缩模型在另一家 Responses 上游（#3965）：直接要明文摘要，不要主模型读不了的原生压缩项。
        let text_compaction =
            relay.text_compaction && request_has_compaction_trigger(&request_json);
        let preserve_native_request = relay.protocol == RelayProtocol::Responses
            && !text_compaction
            && (request_has_compaction_trigger(&request_json)
                || is_responses_compact_proxy_path(request_path));
        // v2 压缩把 compaction_trigger 放在 input 里。即使客户端打到旧的
        // /responses/compact 端点，也要先带 trigger 探测，被明确拒收后再走摘要降级。
        // 不能因为路径是 compact 就当成旧版原生压缩直接透传 400。
        let probe_native_compaction = !via_gateway
            && !text_compaction
            && request_has_compaction_trigger(&request_json)
            && relay.protocol == RelayProtocol::Responses;
        let mut logical_body = request_json.clone();
        if relay.local_compaction_prompt_at_end_enabled()
            && let Some(model) = model_override.as_deref().map(str::trim).filter(|model| !model.is_empty())
        {
            logical_body["model"] = json!(model);
        }
        let experimental_local_compaction = local_compaction_request
            && relay.local_compaction_prompt_at_end_enabled()
            && !crate::extension_gateway::builtin_replaced("builtin:local-compaction");
        let cache_key = relay.local_compaction_prompt_at_end_enabled()
            .then(|| local_compaction::key(&relay, &logical_body, session_headers))
            .flatten()
            .map(|key| {
                // 共享池可引用同 ID 的直连供应商，仍要隔离两个入口和不同的 Key 槽位。
                if let Some(scope) = forced.as_ref().and_then(|forced| forced.gateway_retry.as_ref()) {
                    json!(["gateway", scope.key.key_id, key]).to_string()
                } else {
                    key
                }
            });
        let cache_context = if !local_compaction_request {
            cache_key.as_ref()
                .and_then(|_| local_compaction::RequestContext::from_request(&logical_body))
        } else {
            None
        };
        let local_candidate = if experimental_local_compaction {
            cache_key
                .as_deref()
                .and_then(|key| local_compaction::candidate(key, &logical_body))
        } else {
            None
        };
        if experimental_local_compaction {
            let detail = if let Some(candidate) = &local_candidate {
                json!({
                    "relayId":relay.id, "action":"reuse_context",
                    "contextFieldsMatch":candidate.context_fields_match,
                    "historyPrefixMatches":candidate.history_prefix_matches
                })
            } else {
                json!({
                    "relayId":relay.id, "action":"original_request",
                    "reason":if cache_key.is_some() {
                        "no_request_context"
                    } else {
                        "missing_session_identity"
                    }
                })
            };
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "protocol_proxy.local_compaction",
                detail,
            );
        }
        let local_exec_adapted = local_candidate
            .as_ref()
            .is_some_and(|candidate| candidate.exec_adapted);
        if let Some(candidate) = local_candidate {
            logical_body = candidate.body;
        }
        // Resolve provider-specific checkpoints on the actual bridge hop.
        // The original request remains available to native Responses candidates.
        let mut native_compaction_degraded = 0;
        if relay.requires_protocol_proxy_conversion() && !via_gateway {
            if crate::foreign_compaction_handoff::has_foreign_compaction(&logical_body)
                && let Some(thread_id) = crate::foreign_compaction_handoff::extract_thread_id(
                    session_headers.thread_id,
                    session_headers.session_id,
                    &logical_body,
                )
            {
                let codex_home = crate::codex_sqlite::default_codex_home_dir();
                let mut body = logical_body;
                let (restored, body) = tokio::task::spawn_blocking(move || {
                    let restored = crate::foreign_compaction_handoff::restore_bridge_context(
                        &codex_home, &thread_id, &mut body,
                    ).unwrap_or(0);
                    (restored, body)
                }).await?;
                logical_body = body;
                if restored > 0 {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "protocol_proxy.foreign_compaction_context_restored",
                        json!({"relayId": relay.id, "checkpoints": restored}),
                    );
                }
            }
            if !(has_more_candidates && !strict_aggregate_model) {
                native_compaction_degraded = degrade_native_compaction_history(&mut logical_body);
            }
        }
        if native_compaction_degraded > 0 {
            log_foreign_compaction_dropped(&relay, native_compaction_degraded, "bridge_placeholder");
        }
        // 起名/摘要请求只要求返回简短标题或结构化 JSON，不执行任何工具调用；
        // 但 Codex 26.1209 的临时起名 turn（如 model=gpt-6-luna）仍会随带默认工具列表
        // （含自定义工具 exec 等），转发给第三方上游时极易被 400 拒收（#3696）。
        // 对不含工具调用历史的纯消息无状态起名请求，发往非官方上游前直接清掉工具声明。
        if !via_gateway
            && !official_member
            && !preserve_native_request
            && !local_compaction_request
            && strip_codex_title_request_tools(&mut logical_body)
        {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "protocol_proxy.strip_codex_title_tools",
                json!({
                    "relayId": relay.id,
                    "relayName": relay.name,
                    "sourceModel": source_model,
                }),
            );
        }
        let (mut endpoint, mut upstream_body, mut wire_api, compaction, mut requested_context_1m) =
            match Box::pin(upstream_request_parts_with_meta(
                &relay,
                Some(&settings),
                logical_body,
                request_path,
                model_override.as_deref(),
                preserve_native_request,
                official_base.as_deref(),
                session_headers,
                web_search_execution,
            ))
            .await
            {
                Ok(parts) => parts,
                Err(error) => {
                    if has_more_candidates
                        && !strict_aggregate_model
                        && error.is::<NativeCompactionUnsupported>()
                    {
                        crate::relay_rotation::record_relay_request_failure(&settings);
                        continue;
                    }
                    return native_compaction_unsupported_result(error);
                }
            };
        let legacy_native_compaction = !via_gateway
            && relay.protocol == RelayProtocol::Responses
            && is_responses_compact_proxy_path(request_path)
            && !request_has_compaction_trigger(&request_json);
        let is_compaction_request =
            compaction || text_compaction || probe_native_compaction || legacy_native_compaction;
        // xAI 的 Responses 接口不认 Codex 的 custom / namespace / 客户端 tool_search 等，
        // 带上就整包拒绝：发出前整理请求，响应再按记录还原（见 xai_responses）。
        let xai_upstream =
            wire_api == UpstreamWireApi::Responses && upstream_rejects_custom_tools(&relay);
        let mut forced_adaptation = crate::responses_exec::ToolAdaptation::default();
        if xai_upstream {
            let (shaped, adaptation) = crate::xai_responses::shape_request(upstream_body)?;
            upstream_body = shaped;
            forced_adaptation = adaptation;
        }
        let relay = if xai_upstream {
            crate::xai_responses::with_conversation_header(relay, &upstream_body)
        } else {
            relay
        };
        // 部分 Responses 上游只认 `reasoning.encrypted_content`：Codex 私有的
        // `output.encrypted_content` 会让整包 400（#3026）。Kimi 继续自动识别；
        // 其他严格上游由供应商级开关显式启用。
        if should_strip_responses_output_encrypted_content(&relay, wire_api, &upstream_body)
            && strip_responses_output_encrypted_content(&mut upstream_body)
        {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "protocol_proxy.strip_responses_output_encrypted_content",
                json!({
                    "relayId": relay.id,
                    "relayName": relay.name,
                    "manual": relay.strips_responses_output_encrypted_content(),
                }),
            );
        }
        if local_exec_adapted
            && wire_api == UpstreamWireApi::Responses
            && !xai_upstream
        {
            // 声明与当前全部历史同时转换，不能对已转换的声明再拼入原始新工具结果。
            upstream_body = crate::responses_exec::adapt_request(upstream_body)?;
        }
        request_trace.relay_id = relay.id.clone();
        request_trace.relay_name = relay.name.clone();
        request_trace.wire_api = upstream_wire_api_label(wire_api).to_string();
        // 别家签发的加密内容（#2777）：只在发往真实上游时处理（网关那一跳由网关自己处理）；
        // 「严格推理历史」的约定是认证失败不降级，开着时不动。
        // 拓展用 gateway.replaces 关掉 builtin:foreign-reasoning 时同样不动：加密项原样发出，拒收也不重发。
        let foreign_reasoning_handled = wire_api == UpstreamWireApi::Responses
            && !via_gateway
            && !relay.strict_responses_reasoning
            && !crate::extension_gateway::builtin_replaced("builtin:foreign-reasoning");
        // 被拒记忆按「供应商 + 这次实际使用的 Key / 账号」分开记（网关展开的 Key 候选、本地代理选中的 Key 都在
        // relay.api_key 里；官方登录成员按账号）。
        let foreign_scope = foreign_reasoning_scope(&relay, official_credential.as_ref());
        // #3533：若该上游 scope 曾明确拒收过当前外来压缩检查点，用按 scope 隔离的缓存交接提前替换；
        // 切回原签发上游（未拒收过）时绝不提前替换原生 checkpoint。转给本机网关的第一跳由第二跳按真实上游处理。
        if !via_gateway
            && crate::foreign_compaction_handoff::has_foreign_compaction(&upstream_body)
            && let Some(thread_id) = crate::foreign_compaction_handoff::extract_thread_id(
                session_headers.thread_id,
                session_headers.session_id,
                &upstream_body,
            )
            && let Some(digest) = crate::foreign_compaction_handoff::checkpoint_digest(&upstream_body)
        {
            let state_dir = crate::paths::default_app_state_dir();
            let scope_clone = foreign_scope.clone();
            let thread_clone = thread_id.clone();
            let cached = tokio::task::spawn_blocking(move || {
                crate::foreign_compaction_handoff::cached_handoff_for_scope(
                    &state_dir,
                    &scope_clone,
                    &thread_clone,
                    &digest,
                )
            })
            .await
            .ok()
            .flatten();
            if let Some(summary) = cached {
                let replaced = crate::foreign_compaction_handoff::replace_foreign_compactions(
                    &mut upstream_body,
                    &summary,
                );
                if replaced > 0 {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "protocol_proxy.foreign_compaction_handoff_applied",
                        json!({
                            "relayId": relay.id,
                            "relayName": relay.name,
                            "replaced": replaced,
                            "source": "remembered"
                        }),
                    );
                }
            }
        }
        let mut compaction_dropped_now = false;
        if foreign_reasoning_handled {
            // reasoning 与 compaction / compaction_summary 项一并按记忆提前去掉。
            let skipped =
                crate::foreign_reasoning::strip_remembered(&foreign_scope, &mut upstream_body);
            if skipped.total() > 0 {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "protocol_proxy.foreign_reasoning_skipped",
                    json!({
                        "relayId": relay.id,
                        "relayName": relay.name,
                        "skipped": skipped.total(),
                        "compaction": skipped.compaction
                    }),
                );
            }
            compaction_dropped_now = skipped.compaction > 0;
            // 刚因拒收去掉压缩项而重发时，重发前已记过诊断日志，这里不重复记。
            if compaction_dropped_now && !foreign_compaction_dropped {
                log_foreign_compaction_dropped(&relay, skipped.compaction, "remembered");
            }
        }
        // 按这次实际发出的请求算：换到别的候选、压缩项没被去掉时不再标出。
        // 桥接换成占位说明的原生压缩项（#3106）同样丢了压缩前的上下文，一并标出。
        foreign_compaction_dropped = compaction_dropped_now || native_compaction_degraded > 0;
        // #2917：这家（供应商 + Key / 账号）的这个模型拒收过推理项的明文 content，提前清空。
        // 拒收重发时请求从头重建，也是靠这里清空。
        if foreign_reasoning_handled {
            let emptied = crate::foreign_reasoning::strip_remembered_reasoning_content(
                &foreign_scope,
                &mut upstream_body,
            );
            if emptied > 0 {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "protocol_proxy.reasoning_content_skipped",
                    json!({
                        "relayId": relay.id,
                        "relayName": relay.name,
                        "emptied": emptied
                    }),
                );
            }
        }
        let header_timeout = responses_request_header_timeout(
            settings.upstream_stream_header_timeout_secs,
            is_stream,
            is_compaction_request,
            via_gateway,
            &request_json,
        );
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "protocol_proxy.upstream_request",
            json!({
                "relayId": relay.id,
                "relayName": relay.name,
                "endpoint": endpoint,
                "wireApi": wire_api,
                "stream": is_stream,
                "attempt": attempt + 1,
                "candidateCount": relay_count,
                "headerTimeoutSeconds": header_timeout.map(|timeout| timeout.as_secs()),
                "modelRoute": model_route.as_ref().map(|route| json!({
                    "sourceRelayId": route.source_relay_id,
                    "sourceModel": route.source_model,
                    "targetRelayId": route.relay.id,
                    "upstreamModel": route.upstream_model
                }))
            }),
        );
        let user_agent = effective_user_agent(&relay.user_agent, original_user_agent);
        let forced_adapted = !forced_adaptation.is_empty();
        let adapted_tools = if forced_adapted {
            forced_adaptation
        } else {
            crate::responses_exec::ToolAdaptation::exec()
        };
        let eligible = wire_api == UpstreamWireApi::Responses
            && !via_gateway
            && !xai_upstream
            && !is_compaction_request
            && !experimental_local_compaction
            && !crate::extension_gateway::builtin_replaced("builtin:exec-adapt")
            && crate::responses_exec::should_adapt_request(&upstream_body, request_path);
        // 拓展网关中间件的 upstream 段：Codex++ 自己的压缩、路由、协议转换之后，改真正发给这个上游的请求体。
        // 换候选重发时每次都跑（候选不同，请求体也不同）。拒绝时同 request 段，直接回带原因的错误。
        let mut upstream_context = json!({
            "stage": "upstream",
            "wireApi": wire_api,
            "relay": { "id": relay.id, "name": relay.name, "protocol": relay.protocol },
            "model": upstream_body.get("model").cloned().unwrap_or(Value::Null),
            "attempt": attempt + 1,
            "endpoint": endpoint,
            "official": official_member,
            // 请求体是否还是 Responses 形状（拓展关掉了 builtin:request-conversion）。
            "requestConversion": if crate::extension_gateway::builtin_replaced("builtin:request-conversion") { "extension" } else { "builtin" },
        });
        // 拓展关掉 builtin:auth-headers 时由它自己设鉴权头：这一个候选的 Key 只交给声明了它的拓展的中间件
        // （见 extension_gateway::apply_middlewares），官方登录成员与转给本机网关的这一跳仍由 Codex++ 认证。
        if !official_member
            && !via_gateway
            && crate::extension_gateway::builtin_replaced("builtin:auth-headers")
        {
            upstream_context["__credential"] = json!({ "apiKey": relay.api_key.trim(), "protocol": relay.protocol });
        }
        if let Some(body) = tool_replay.or_else(|| chat_replay.take()) {
            upstream_body = body;
        } else if let Err(reason) = crate::extension_gateway::apply_upstream_request(&mut upstream_body, request_path, upstream_context)
        .await
        {
            return Ok(extension_rejected_response(&reason)?);
        }
        if merge_namespaces_for == Some(attempt) && !replaying_tool_request {
            dedupe_responses_tool_search_outputs(&mut upstream_body);
        }
        request_trace.bind_upstream_model(&upstream_body);
        record_request_payload_stats(&mut request_trace, &upstream_body, live_request_id);
        if let Some(id) = live_request_id {
            crate::request_log::update_running_route(id, &request_trace, is_stream);
        }
        if crate::responses_websocket::active() {
            if compaction || experimental_local_compaction || forced_adapted || local_exec_adapted {
                return Err(crate::responses_websocket::RequiresHttp("此 WS 路径不执行 HTTP 压缩或 exec 协议转换，请继续使用 HTTP").into());
            }
            let builder = build_responses_upstream_request(
                &relay, &endpoint, &upstream_body, wire_api, false,
                original_user_agent, beta_features, session_headers, official_credential.as_ref(),
            )?;
            record_proxy_outbound_capture(
                live_request_id, &endpoint, wire_api, &relay, &source_model, &upstream_body,
            );
            // HTTP 和 WS 共用这个 async 函数，避免把握手和发送的 Future 内联进 Windows 调试栈。
            let mut prepared = Box::pin(crate::responses_websocket::prepare(
                &relay.id, builder, upstream_body.clone(), header_timeout,
                official_credential.as_ref().and_then(|credential| credential.account_scope.as_deref()),
            )).await;
            // 尚未提交 response.create，401 刷新与握手失败换候选仍是安全的。
            if official_member && matches!(&prepared, Ok(crate::responses_websocket::PreparedUpstream::Rejected(response)) if response.status() == reqwest::StatusCode::UNAUTHORIZED) {
                if let Ok(credential) = crate::official_login::resolve_official_credential(&relay, true).await {
                    official_credential = Some(credential);
                    let builder = build_responses_upstream_request(
                        &relay, &endpoint, &upstream_body, wire_api, false,
                        original_user_agent, beta_features, session_headers, official_credential.as_ref(),
                    )?;
                    request_attempt += 1;
                    prepared = Box::pin(crate::responses_websocket::prepare(
                        &relay.id, builder, upstream_body, header_timeout,
                        official_credential.as_ref().and_then(|credential| credential.account_scope.as_deref()),
                    )).await;
                }
            }
            let (websocket, response, status_code) = match prepared {
                Ok(crate::responses_websocket::PreparedUpstream::Websocket(mut ready)) => {
                    if !strict_aggregate_model { ready.rotation = Some(settings.clone()); }
                    (Some(ready), None, 101)
                }
                Ok(crate::responses_websocket::PreparedUpstream::Rejected(response)) => {
                    let status = response.status().as_u16();
                    if !strict_aggregate_model { crate::relay_rotation::record_relay_request_failure(&settings); }
                    if has_more_candidates && matches!(status, 401 | 403 | 429 | 500..=599) {
                        retry_reasons.push(format!("WS handshake {status}"));
                        continue;
                    }
                    // HTTP 200 不是升级成功，不能在网关中当成成功候选。
                    (None, Some(response), if (200..300).contains(&status) { 502 } else { status })
                }
                Err(error) if error.is::<crate::responses_websocket::Unsupported>() || error.is::<crate::responses_websocket::RequiresHttp>() || error.is::<crate::responses_websocket::ContinuationLost>() => return Err(error),
                Err(error) => {
                    if !strict_aggregate_model { crate::relay_rotation::record_relay_request_failure(&settings); }
                    if has_more_candidates {
                        retry_reasons.push("WS handshake transport failure".into());
                        continue;
                    }
                    return Err(error);
                }
            };
            request_trace.attempts = request_attempt as u32;
            fill_retry_trace(&mut request_trace, &retry_reasons, foreign_compaction_dropped);
            return Ok(UpstreamProxyResponse {
                web_search_context: None,
                status_code, content_type: "application/json".into(), is_stream: true, wire_api,
                upstream_reasoning_included: false, compaction: false, native_compaction_passthrough: false,
                buffered_body: None, stream_prefix: Vec::new(), request_trace: Some(request_trace),
                exec_adapted: false, exec_outcome: None, websocket, response,
            });
        }
        // 即使重试预算已经用尽，也要检查最后一批工具。错误体预读与成功流共用取消和空闲时限。
        let buffer_chat = buffered_mode
            && auto_retry.is_some()
            && (is_stream || retrying_chat)
            && wire_api == UpstreamWireApi::ChatCompletions
            && !is_compaction_request
            && !experimental_local_compaction
            && !web_search_execution
            && upstream_body["tools"].as_array().is_some_and(|tools| {
                !tools.is_empty() && tools.iter().all(|tool| tool["type"] == "function")
            });
        let chat_wait = buffer_chat.then(|| crate::launcher::UpstreamWait::new(live_request_id, &settings));
        let mut key = None;
        let mut exec_adapted = forced_adapted;
        let send = async {
            if eligible {
                let builder = build_responses_upstream_request(
                    &relay, &endpoint, &upstream_body, wire_api, is_stream,
                    original_user_agent, beta_features, session_headers, official_credential.as_ref(),
                )?;
                key = Some(crate::responses_exec_transport::cache_key(
                    &relay.id, &builder.build()?, &upstream_body, &user_agent,
                ));
            }
            if !replaying_tool_request
                && key.as_ref().is_some_and(crate::responses_exec_transport::cached)
                && let Ok(adapted) = crate::responses_exec::adapt_request(upstream_body.clone())
            {
                upstream_body = adapted;
                exec_adapted = true;
            }
            record_proxy_outbound_capture(
                live_request_id, &endpoint, wire_api, &relay, &source_model, &upstream_body,
            );
            send_responses_upstream_request_with_context_1m(
                &relay, &endpoint, &upstream_body, wire_api, is_stream,
                original_user_agent, beta_features, session_headers, official_credential.as_ref(),
                header_timeout, requested_context_1m, chat_wait,
            ).await
        };
        // 网关在候选循环中监听取消。直连搜索首轮尚未进入流转发，取消时直接退出，
        // 避免把用户取消计为供应商故障或切到下一候选。
        let sent = if web_search_execution && is_stream && !gateway_forced {
            tokio::select! {
                biased;
                _ = crate::request_log::wait_cancelled(live_request_id) => {
                    anyhow::bail!("请求已在请求日志中手动取消");
                }
                result = Box::pin(send) => result,
            }
        } else {
            Box::pin(send).await
        };
        let mut upstream = match sent {
            Ok(upstream) => upstream,
            Err(error) if error.is::<buffered_chat::Aborted>() => return Err(error),
            Err(error) if local_memory_pressure_of(&error).is_some() => {
                // 本机连请求体都序列化不出来：不是上游的错，不记失败、不切换候选。
                let pressure = local_memory_pressure_of(&error).unwrap_or(LocalMemoryPressure { written_bytes: 0 });
                return local_memory_pressure_response(&pressure);
            }
            Err(error) => {
                if exec_adapted && let Some(key) = key.as_ref() {
                    crate::responses_exec_transport::evict(key);
                }
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "protocol_proxy.upstream_request_failed",
                    json!({
                        "relayId": relay.id,
                        "relayName": relay.name,
                        "endpoint": endpoint,
                        "wireApi": wire_api,
                        "stream": is_stream,
                        "attempt": attempt + 1,
                        "candidateCount": relay_count,
                        "headerTimeoutSeconds": header_timeout.map(|timeout| timeout.as_secs()),
                        "willFailover": has_more_candidates,
                        "error": error_chain(&error)
                    }),
                );
                if !strict_aggregate_model {
                    crate::relay_rotation::record_relay_request_failure(&settings);
                }
                if has_more_candidates {
                    continue;
                }

                return Err(error).with_context(|| {
                    format!(
                        "供应商「{}」请求上游失败，endpoint: {}",
                        relay.name, endpoint
                    )
                });
            }
        };
        let mut status_code = upstream.status().as_u16();
        let mut content_type = upstream
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();

        // 官方登录 token 可能在 exp 之前就被撤销：401 时强制刷新并原样重试一次，
        // 仍失败再走正常的失败切换/返回路径。
        if status_code == 401 && official_member {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "protocol_proxy.official_login_retry",
                json!({
                    "relayId": relay.id,
                    "relayName": relay.name,
                    "endpoint": endpoint
                }),
            );
            match crate::official_login::resolve_official_credential(&relay, true).await {
                Ok(credential) => {
                    official_credential = Some(credential);
                    let retry = async {
                        if eligible {
                            let builder = build_responses_upstream_request(
                                &relay, &endpoint, &upstream_body, wire_api, is_stream,
                                original_user_agent, beta_features, session_headers, official_credential.as_ref(),
                            )?;
                            key = Some(crate::responses_exec_transport::cache_key(
                                &relay.id, &builder.build()?, &request_json, &user_agent,
                            ));
                        }
                        send_responses_upstream_request_with_context_1m(
                        &relay,
                        &endpoint,
                        &upstream_body,
                        wire_api,
                        is_stream,
                        original_user_agent,
                        beta_features,
                        session_headers,
                        official_credential.as_ref(),
                        header_timeout,
                        requested_context_1m,
                        chat_wait,
                    )
                        .await
                    };
                    match retry.await {
                        Ok(retried) => {
                            upstream = retried;
                            status_code = upstream.status().as_u16();
                            content_type = upstream
                                .headers()
                                .get(reqwest::header::CONTENT_TYPE)
                                .and_then(|value| value.to_str().ok())
                                .unwrap_or("")
                                .to_string();
                        }
                        Err(error) => {
                            if exec_adapted && let Some(key) = key.as_ref() {
                                crate::responses_exec_transport::evict(key);
                            }
                            if !strict_aggregate_model {
                                crate::relay_rotation::record_relay_request_failure(&settings);
                            }
                            if has_more_candidates {
                                continue;
                            }

                            return Err(error).with_context(|| {
                                format!(
                                    "供应商「{}」请求上游失败，endpoint: {}",
                                    relay.name, endpoint
                                )
                            });
                        }
                    }
                }
                Err(error) => {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "protocol_proxy.official_login_refresh_failed",
                        json!({
                            "relayId": relay.id,
                            "relayName": relay.name,
                            "error": error_chain(&error)
                        }),
                    );
                }
            }
        }

        // #3879：第三方中转回 413 Payload Too Large：有限次数地缩小请求体（图片转 JPEG / Zstd）后重发。
        // 每个候选只做一轮，连同最初的 413 最多 3 次上游请求；官方端点与本机一跳不做。
        if status_code == 413 && !retrying_chat
            && payload_shrink_attempted_for != Some(attempt)
            && payload_shrink_eligible(&relay, &endpoint, official_member)
        {
            payload_shrink_attempted_for = Some(attempt);
            let recovery = Box::pin(recover_payload_too_large_with_context_1m(
                &relay,
                &endpoint,
                &upstream_body,
                wire_api,
                is_stream,
                original_user_agent,
                beta_features,
                session_headers,
                header_timeout,
                upstream,
                requested_context_1m,
                chat_wait,
            ))
            .await?;
            upstream = recovery.response;
            status_code = upstream.status().as_u16();
            content_type = upstream
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let payload_shrunk = recovery.shrunk_body.is_some();
            if let Some(body) = recovery.shrunk_body {
                upstream_body = body;
            }
            request_trace.payload_shrunk = (recovery.extra_sends > 0).then_some(payload_shrunk);
            request_trace.request_body_bytes = Some(recovery.raw_bytes);
            if let Some(id) = live_request_id {
                crate::request_log::update_running_payload_stats(id, &request_trace);
            }
            if recovery.extra_sends > 0 {
                retry_reasons.push(PAYLOAD_TOO_LARGE_SHRINK_REASON.to_string());
            }
            let detail = attempt_detail(
                request_attempt,
                Some("413"),
                Some(&format!("{PAYLOAD_TOO_LARGE_SHRINK_REASON}:{}", recovery.action)),
                Duration::ZERO,
            );
            if let Some(id) = live_request_id {
                crate::request_log::update_running_attempt_detail(id, detail.clone());
            }
            request_trace.attempt_details.push(detail);
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "protocol_proxy.payload_too_large",
                json!({
                    "relayId": relay.id,
                    "relayName": crate::gateway::accounts::mask_account_name(&relay.name),
                    "wireApi": wire_api,
                    "rawBytes": recovery.raw_bytes,
                    "sentBytes": recovery.sent_bytes,
                    "zstd": recovery.zstd,
                    "inlineImageCount": recovery.images.inline_image_count,
                    "inlineImageBytes": recovery.images.inline_image_bytes,
                    "imagesShrunk": recovery.images_shrunk,
                    "extraSends": recovery.extra_sends,
                    "action": recovery.action,
                    "finalStatus": status_code,
                }),
            );
        }

        // #2777：上游明确说历史里的加密内容校验不过（多半是同一对话里上一家签发的），
        // 去掉一批加密项（先推理、后压缩结果）后对同一候选重发；没报这个错的请求不预读、不改动。
        // 各家拒收的状态码不一，4xx 都看，但只认错误体里的措辞。
        // #2917：上游说推理项的 content 必须为空（别家转换回来的明文思考），清空后对同一候选重发一次。
        // #3533：上游明确拒收外来压缩检查点，从本机可见 rollout 生成文字交接并重试一次。
        let foreign_compaction_possible = !via_gateway
            && !foreign_compaction_handoff_retried
            && wire_api == UpstreamWireApi::Responses
            && crate::foreign_compaction_handoff::has_foreign_compaction(&upstream_body);
        let foreign_rejection_possible = foreign_retries < crate::foreign_reasoning::MAX_RETRIES
            && crate::foreign_reasoning::has_encrypted_items(&upstream_body);
        let content_rejection_possible = !reasoning_content_retried
            && crate::foreign_reasoning::has_reasoning_content(&upstream_body);
        let inspect_foreign_reasoning =
            foreign_reasoning_handled && (foreign_rejection_possible || content_rejection_possible);
        let inspect_namespaces = status_code == 400
            && wire_api == UpstreamWireApi::Responses
            && !via_gateway
            && merge_namespaces_for != Some(attempt)
            && has_duplicate_search_namespaces(&upstream_body);
        if (400..500).contains(&status_code)
            && (foreign_compaction_possible || inspect_foreign_reasoning || inspect_namespaces)
        {
            let mut error_text = String::new();
            let mut rejection = None;
            let sent_body = &upstream_body;
            let inspected = crate::responses_exec_transport::inspect_error_body(
                upstream,
                |status, content_type, body| {
                    if foreign_reasoning_handled
                        && content_rejection_possible
                        && crate::foreign_reasoning::is_reasoning_content_rejection(
                            status, body, sent_body,
                        )
                    {
                        rejection = Some(HistoryRejection::ReasoningContent);
                    } else if foreign_compaction_possible
                        && crate::foreign_reasoning::is_foreign_compaction_rejection(status, body)
                    {
                        rejection = Some(HistoryRejection::ForeignCompaction);
                    } else if foreign_reasoning_handled
                        && foreign_rejection_possible
                        && crate::foreign_reasoning::is_unverifiable_reasoning_rejection(status, body)
                    {
                        rejection = Some(HistoryRejection::EncryptedContent);
                        error_text = String::from_utf8_lossy(body).into_owned();
                    } else if inspect_namespaces {
                        let message =
                            upstream_error_message(status, content_type, body).to_ascii_lowercase();
                        if message.contains("duplicate namespace name")
                            && (message.contains("in input[")
                                || message.contains("namespace names must be unique"))
                        {
                            rejection = Some(HistoryRejection::DuplicateNamespace);
                        }
                    }
                    rejection.is_some()
                },
            )
            .await;
            match inspected {
                Ok((response, true)) => {
                    let retried = match rejection {
                        Some(HistoryRejection::ReasoningContent) => {
                            prepare_reasoning_content_retry(
                                &relay,
                                &mut upstream_body,
                                "http_status",
                                is_stream,
                                &mut reasoning_content_retried,
                                &mut retry_reasons,
                                &foreign_scope,
                            )
                        }
                        Some(HistoryRejection::ForeignCompaction) => {
                            prepare_foreign_compaction_handoff(
                                &relay,
                                &endpoint,
                                &upstream_body,
                                wire_api,
                                original_user_agent,
                                beta_features,
                                session_headers,
                                official_credential.as_ref(),
                                "http_status",
                                is_stream,
                                &mut foreign_compaction_handoff_retried,
                                &mut retry_reasons,
                                &foreign_scope,
                            )
                            .await
                        }
                        Some(HistoryRejection::EncryptedContent) => {
                            prepare_foreign_reasoning_retry(
                                &relay,
                                &mut upstream_body,
                                &error_text,
                                "http_status",
                                is_stream,
                                &mut foreign_retries,
                                &mut retry_reasons,
                                &foreign_scope,
                                &mut foreign_compaction_dropped,
                            )
                        }
                        Some(HistoryRejection::DuplicateNamespace) => {
                            merge_namespaces_for = Some(attempt);
                            retry_reasons.push("responses_duplicate_namespace".to_string());
                            true
                        }
                        None => false,
                    };
                    if retried {
                        candidate_index = attempt;
                        continue 'request_attempts;
                    }
                    upstream = response;
                }
                Ok((response, _)) => upstream = response,
                Err(error) => {
                    if exec_adapted && let Some(key) = key.as_ref() {
                        crate::responses_exec_transport::evict(key);
                    }
                    if !strict_aggregate_model {
                        crate::relay_rotation::record_relay_request_failure(&settings);
                    }
                    if has_more_candidates {
                        continue;
                    }

                    return Err(error).with_context(|| {
                        format!(
                            "供应商「{}」请求上游失败，endpoint: {}",
                            relay.name, endpoint
                        )
                    });
                }
            }
        }

        if eligible && !exec_adapted && !exec_negotiation_used && status_code == 400 {
            let retry = async {
                let first_retry_after =
                    exec_retry_after_duration(upstream.headers(), SystemTime::now());
                let (inspected, rejected) =
                    crate::responses_exec_transport::inspect_rejection(upstream, &upstream_body).await?;
                upstream = inspected;
                if rejected
                    && let Ok(adapted) = crate::responses_exec::adapt_request(upstream_body.clone())
                {
                    if let Some(delay) = first_retry_after {
                        tokio::time::sleep(delay).await;
                    }
                    exec_negotiation_used = true;
                    exec_adapted = true;
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "protocol_proxy.exec_compatibility_retry",
                        json!({"relayId": relay.id, "stream": is_stream}),
                    );
                    record_proxy_outbound_capture(
                        live_request_id, &endpoint, wire_api, &relay, &source_model, &adapted,
                    );
                    upstream = send_responses_upstream_request_with_context_1m(
                        &relay, &endpoint, &adapted, wire_api, is_stream,
                        original_user_agent, beta_features, session_headers, official_credential.as_ref(),
                        header_timeout, requested_context_1m, None,
                    ).await?;
                }
                Ok::<_, anyhow::Error>(upstream)
            };
            upstream = match retry.await {
                Ok(response) => response,
                Err(error) => {
                    if exec_adapted && let Some(key) = key.as_ref() {
                        crate::responses_exec_transport::evict(key);
                    }
                    if !strict_aggregate_model {
                        crate::relay_rotation::record_relay_request_failure(&settings);
                    }
                    if has_more_candidates {
                        continue;
                    }

                    return Err(error);
                }
            };
            status_code = upstream.status().as_u16();
            content_type = upstream.headers().get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()).unwrap_or("").to_string();
        }

        let mut upstream_reasoning_included = wire_api == UpstreamWireApi::Responses
            && response_includes_upstream_reasoning(&upstream);
        if legacy_native_compaction {
            let body = read_limited_upstream_body(&mut upstream, MAX_NATIVE_COMPACTION_PROBE_BODY_BYTES).await?;
            let stream_response = response_body_is_stream(&content_type, &body);
            let success = (200..300).contains(&status_code);
            let terminal_failure = upstream_has_terminal_failure(&body, &content_type);
            let valid = !success || terminal_failure
                || upstream_compaction_item_count(&body, &content_type) == Some(1);
            let (code, body, response_type) = if valid {
                let body = if success && terminal_failure && stream_response {
                    let mut converter = CompactionSseConverter::new("");
                    converter.fail("原生压缩上游返回失败或不完整状态".to_string(), Some("compaction_failed".to_string()));
                    converter.finish()
                } else { body };
                (status_code, body, content_type)
            } else {
                (502, serde_json::to_vec(&json!({"error":{"type":"compaction_incompatible",
                    "code":"compaction_invalid_response", "message":"压缩上游未返回恰好一个完整有效的 checkpoint"}}))?,
                    "application/json".to_string())
            };
            return Ok(UpstreamProxyResponse {
                web_search_context: None,
                status_code: code, content_type: response_type, is_stream: valid && stream_response,
                wire_api, compaction: false, native_compaction_passthrough: valid && success,
                upstream_reasoning_included,
                buffered_body: Some(body), exec_adapted: false, exec_outcome: None, websocket: None, response: None,
                stream_prefix: Vec::new(),
                request_trace: None,
            });
        }
        if probe_native_compaction {
            let success = (200..300).contains(&status_code);
            let probed = match read_limited_upstream_body(
                &mut upstream,
                MAX_NATIVE_COMPACTION_PROBE_BODY_BYTES,
            )
            .await
            {
                Ok(body) => body.to_vec(),
                Err(error) => {
                    return Err(error.into());
                }
            };
            let stream_response = response_body_is_stream(&content_type, &probed);

            if success && upstream_has_terminal_failure(&probed, &content_type) {
                if !strict_aggregate_model {
                    crate::relay_rotation::record_relay_request_failure(&settings);
                }
                let probed = if stream_response && String::from_utf8_lossy(&probed)
                    .replace("\r\n", "\n").split("\n\n").any(|block|
                        matches!(sse_block_type(block).as_deref(), Some("response.completed" | "response.output_item.done")))
                {
                    let mut converter = CompactionSseConverter::new("");
                    converter.fail("原生压缩上游返回失败或不完整状态".to_string(), Some("compaction_failed".to_string()));
                    converter.finish()
                } else { probed };
                return Ok(UpstreamProxyResponse {
                    web_search_context: None,
                    status_code,
                    is_stream: stream_response,
                    content_type,
                    wire_api,
                    compaction: false,
                    native_compaction_passthrough: stream_response,
                    upstream_reasoning_included,
                    buffered_body: Some(probed),
                    stream_prefix: Vec::new(),
                    request_trace: None,
                    exec_adapted: false,
                    exec_outcome: None,
                    websocket: None,
                    response: None,
                });
            }
            if success && stream_response {
                match upstream_compaction_item_count(&probed, &content_type) {
                    Some(1) => {
                        if !strict_aggregate_model {
                            crate::relay_rotation::record_relay_request_event(
                                &settings,
                                RotationEvent::Success,
                            );
                        }
                        return Ok(UpstreamProxyResponse {
                            web_search_context: None,
                            status_code,
                            is_stream: true,
                            content_type,
                            wire_api,
                            compaction: false,
                            native_compaction_passthrough: true,
                            upstream_reasoning_included,
                            buffered_body: Some(probed),
                            stream_prefix: Vec::new(),
                            request_trace: None,
                            exec_adapted: false,
                            exec_outcome: None,
                            websocket: None,
                            response: None,
                        });
                    }
                    None => {
                        if !strict_aggregate_model {
                            crate::relay_rotation::record_relay_request_failure(&settings);
                        }
                        return Ok(UpstreamProxyResponse {
                            web_search_context: None,
                            status_code,
                            is_stream: true,
                            content_type: "text/event-stream".to_string(),
                            wire_api,
                            compaction: false,
                            native_compaction_passthrough: true,
                            upstream_reasoning_included,
                            buffered_body: Some(incomplete_compaction_stream(&probed)),
                            stream_prefix: Vec::new(),
                            request_trace: None,
                            exec_adapted: false,
                            exec_outcome: None,
                            websocket: None,
                            response: None,
                        });
                    }
                    Some(_) => {}
                }
            } else if success
                && upstream_compaction_item_count(&probed, &content_type) == Some(1)
            {
                if !strict_aggregate_model {
                    crate::relay_rotation::record_relay_request_event(
                        &settings,
                        RotationEvent::Success,
                    );
                }
                if !is_stream {
                    return Ok(UpstreamProxyResponse {
                        web_search_context: None,
                        status_code,
                        is_stream: false,
                        content_type,
                        wire_api,
                        compaction: false,
                        native_compaction_passthrough: true,
                        upstream_reasoning_included,
                        buffered_body: Some(probed),
                        stream_prefix: Vec::new(),
                        request_trace: None,
                        exec_adapted: false,
                        exec_outcome: None,
                        websocket: None,
                        response: None,
                    });
                }
                if let Some(sse) = render_native_compaction_as_sse(&probed) {
                    return Ok(UpstreamProxyResponse {
                        web_search_context: None,
                        status_code,
                        is_stream: true,
                        content_type: "text/event-stream".to_string(),
                        wire_api,
                        compaction: false,
                        native_compaction_passthrough: true,
                        upstream_reasoning_included,
                        buffered_body: Some(sse),
                        stream_prefix: Vec::new(),
                        request_trace: None,
                        exec_adapted: false,
                        exec_outcome: None,
                        websocket: None,
                        response: None,
                    });
                }
            }
            if !success && !compaction_input_rejected(status_code, &probed) {
                if !strict_aggregate_model {
                    crate::relay_rotation::record_relay_request_failure(&settings);
                }
                if has_more_candidates {
                    continue;
                }
                return Ok(UpstreamProxyResponse {
                    web_search_context: None,
                    status_code,
                    is_stream: false,
                    content_type,
                    wire_api,
                    compaction: false,
                    native_compaction_passthrough: false,
                    upstream_reasoning_included,
                    buffered_body: Some(probed),
                    stream_prefix: Vec::new(),
                    request_trace: None,
                    exec_adapted: false,
                    exec_outcome: None,
                    websocket: None,
                    response: None,
                });
            }

            let _ = crate::diagnostic_log::append_diagnostic_log(
                "protocol_proxy.compaction_fallback",
                json!({
                    "relayId": relay.id,
                    "statusCode": status_code,
                }),
            );
            let fallback = Box::pin(upstream_request_parts_with_meta(
                &relay,
                Some(&settings),
                request_json.clone(),
                request_path,
                model_override.as_deref(),
                false,
                official_base.as_deref(),
                session_headers,
                false,
            ))
            .await;
            let (fallback_endpoint, fallback_body, fallback_wire, _, fallback_context_1m) = match fallback {
                Ok(parts) => parts,
                Err(error) => {
                    if has_more_candidates
                        && !strict_aggregate_model
                        && error.is::<NativeCompactionUnsupported>()
                    {
                        crate::relay_rotation::record_relay_request_failure(&settings);
                        continue;
                    }
                    return native_compaction_unsupported_result(error);
                }
            };
            endpoint = fallback_endpoint;
            upstream_body = fallback_body;
            wire_api = fallback_wire;
            requested_context_1m = fallback_context_1m;
            record_proxy_outbound_capture(
                live_request_id, &endpoint, wire_api, &relay, &source_model, &upstream_body,
            );
            upstream = match send_responses_upstream_request_with_context_1m(
                &relay,
                &endpoint,
                &upstream_body,
                wire_api,
                is_stream,
                original_user_agent,
                beta_features,
                session_headers,
                official_credential.as_ref(),
                header_timeout,
                requested_context_1m,
                None,
            )
            .await
            {
                Ok(upstream) => upstream,
                Err(error) => {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "protocol_proxy.upstream_request_failed",
                        json!({
                            "relayId": relay.id,
                            "endpoint": endpoint,
                            "compactionFallback": true,
                            "error": error_chain(&error)
                        }),
                    );
                    if !strict_aggregate_model {
                        crate::relay_rotation::record_relay_request_failure(&settings);
                    }
                    if has_more_candidates {
                        continue;
                    }
                    return Err(error).with_context(|| {
                        format!(
                            "供应商「{}」请求上游失败，endpoint: {}",
                            relay.name, endpoint
                        )
                    });
                }
            };
            status_code = upstream.status().as_u16();
            content_type = upstream
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            upstream_reasoning_included = wire_api == UpstreamWireApi::Responses
                && response_includes_upstream_reasoning(&upstream);
        }

        let mut checked_chat_body = None;
        let mut skip_chat_http_retry = retrying_chat;
        if let Some(wait) = chat_wait && !upstream.status().is_success() {
            upstream = buffered_chat::read_error_response(upstream, wait).await?;
        } else if let Some(wait) = chat_wait {
            match Box::pin(buffered_chat::read_and_check(
                &mut upstream, &upstream_body, &request_json, wait, live_request_id,
            )).await? {
                Ok(checked) => {
                    request_trace.first_output_at_ms = checked.first_output_at_ms;
                    request_trace.buffered_chat_usage = Some(checked.usage);
                    checked_chat_body = Some(checked.body);
                }
                Err(failure) => {
                    if !retrying_chat && !has_more_candidates && !gateway_has_more
                        && let Some(reason) = failure.retry_reason()
                        && let Some(delay) = schedule_proxy_auto_retry(
                            &mut auto_retry, &relay, request_attempt, &reason,
                            crate::gateway::key_pool::retry_after(upstream.headers()),
                            &mut retry_reasons, live_request_id,
                        ).await
                    {
                        let detail = attempt_detail(request_attempt, Some(failure.code()), None, delay);
                        if let Some(id) = live_request_id {
                            crate::request_log::update_running_attempt_detail(id, detail.clone());
                        }
                        request_trace.attempt_details.push(detail);
                        if failure.switch_to_nonstream() {
                            chat_replay = Some(buffered_chat::nonstream_body(upstream_body));
                        }
                        candidate_index = attempt;
                        continue 'request_attempts;
                    }
                    upstream = failure.response()?;
                    status_code = upstream.status().as_u16();
                    content_type = "application/json".into();
                    skip_chat_http_retry = true;
                }
            }
        }

        // 内置兼容回退也可能重建请求体；最终返回的 trace 绑定最后一次发送。
        request_trace.bind_upstream_model(&upstream_body);
        if let Some(id) = live_request_id {
            crate::request_log::update_running_phase(id, "waiting");
        }
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "protocol_proxy.upstream_response",
            json!({
                "relayId": relay.id,
                "relayName": relay.name,
                "endpoint": endpoint,
                "wireApi": wire_api,
                "stream": is_stream,
                "statusCode": status_code,
                "contentType": content_type,
                "autoRetryMode": settings.protocol_proxy_auto_retry_mode,
                "bufferedMode": buffered_mode,
                "attempt": attempt + 1,
                "candidateCount": relay_count,
                "headerTimeoutSeconds": header_timeout.map(|timeout| timeout.as_secs()),
                "willFailover": has_more_candidates && !(200..300).contains(&status_code)
            }),
        );
        if exec_adapted && !(200..300).contains(&status_code)
            && let Some(key) = key.as_ref()
        {
            crate::responses_exec_transport::evict(key);
        }
        if !strict_aggregate_model && (!exec_adapted || !(200..300).contains(&status_code)) {
            crate::relay_rotation::record_relay_request_event(
                &settings,
                if (200..300).contains(&status_code) {
                    RotationEvent::Success
                } else {
                    RotationEvent::Failure
                },
            );
        }
        if !(200..300).contains(&status_code) {
            let mut owner_conflict = false;
            if status_code == 409 {
                let (body, rebuilt) =
                    buffer_upstream_error_response(upstream, PROXY_AUTO_RETRY_ERROR_BODY_LIMIT, chat_wait)
                        .await?;
                upstream = rebuilt;
                owner_conflict =
                    crate::gateway::key_pool::is_encrypted_agent_owner_conflict(status_code, &body);
                if owner_conflict {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "protocol_proxy.upstream_conflict_no_failover",
                        json!({
                            "relayId": relay.id,
                            "relayName": relay.name,
                            "endpoint": endpoint,
                            "wireApi": wire_api,
                            "statusCode": status_code,
                            "reason": "encrypted_agent_recovery_owner_conflict",
                        }),
                    );
                }
            }
            if has_more_candidates && !owner_conflict {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "protocol_proxy.upstream_failover",
                    json!({
                        "relayId": relay.id,
                        "relayName": relay.name,
                        "endpoint": endpoint,
                        "wireApi": wire_api,
                        "stream": is_stream,
                        "statusCode": status_code,
                        "attempt": attempt + 1,
                        "candidateCount": relay_count,
                        "headerTimeoutSeconds": header_timeout.map(|timeout| timeout.as_secs())
                    }),
                );
                continue;
            }
            if status_code == 429 && !retrying_chat
                && let Some((key, model, wait)) = concurrency_wait.as_mut()
            {
                let headers = upstream.headers().clone();
                let (body, rebuilt) =
                    buffer_upstream_error_response(upstream, PROXY_AUTO_RETRY_ERROR_BODY_LIMIT, chat_wait).await?;
                upstream = rebuilt;
                if crate::gateway::key_pool::is_concurrency_limited(status_code, &body)
                    && let Some(delay) =
                        wait.next_delay(crate::gateway::key_pool::retry_after(&headers), Instant::now())
                {
                    let reason = "upstream_concurrency_limit";
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "protocol_proxy.upstream_concurrency_wait",
                        json!({
                            "relayId": relay.id,
                            "relayName": relay.name,
                            "requestAttempt": request_attempt,
                            "delayMs": delay.as_millis() as u64,
                        }),
                    );
                    if let Some(id) = live_request_id {
                        crate::request_log::update_running_phase(id, "waiting");
                    }
                    tokio::time::sleep(delay).await;
                    // 等待期间 Key 被停用、额度用尽，或供应商已熔断：不再发，把手上的 429 交回。
                    let blocked = crate::gateway::key_pool::retry_blocked(key, model, Instant::now())
                        .filter(|reason| {
                            // 同一把 Key 的其他会话放弃等待时会留下 1 秒短冷却，不算数，否则大家一起失败。
                            *reason != "cooling"
                                || crate::gateway::key_pool::cooling_remaining(key, model, Instant::now())
                                    .is_some_and(|left| left > ConcurrencyLimitWait::MAX_DELAY)
                        });
                    if let Some(blocked) = blocked {
                        log_proxy_auto_retry_skipped(&relay, request_attempt, reason, blocked);
                    } else {
                        let (message, _, code, _) =
                            upstream_error_parts(status_code, &content_type, &body);
                        let detail =
                            attempt_detail(request_attempt, code.as_deref(), Some(&message), delay);
                        if let Some(id) = live_request_id {
                            crate::request_log::update_running_attempt_detail(id, detail.clone());
                        }
                        request_trace.attempt_details.push(detail);
                        retry_reasons.push(reason.to_string());
                        candidate_index = attempt;
                        continue 'request_attempts;
                    }
                }
            }
            // 已经没有可切换的成员：命中用户在「请求避震」里选的状态码就退避后对这同一个候选重发。
            // 此时还没向 Agent 写出任何字节，可以整次重发。网关模式下 429 交给网关冷却这个模型；
            // 网关后面还有候选时也不在这里等，交回去立即换；409 owner conflict 严禁重发（#3509）。
            // #3879：413 已缩小重发过仍是 413，原样重发只会再挨一次，不再退避重试。
            let payload_shrink_exhausted =
                status_code == 413 && payload_shrink_attempted_for == Some(attempt);
            if !owner_conflict
                && !skip_chat_http_retry
                && let Some(retry) = auto_retry.as_ref().filter(|retry| {
                    retry.retries_status(status_code)
                        && !(gateway_forced && status_code == 429)
                        // 400 / 413 / 422 网关不换候选（请求本身的问题），这几种照常在本地退避。
                        && !(gateway_has_more && !matches!(status_code, 400 | 413 | 422))
                        && retry.has_budget()
                })
            {
                // 先把错误体读进来：额度耗尽 / 登录失效重试也不会好，按网关同一套分类认出来就不重试。
                // 不重试时把重建的响应（原状态码、响应头、响应体）原样交回。
                let headers = upstream.headers().clone();
                let (body, rebuilt) =
                    buffer_upstream_error_response(upstream, PROXY_AUTO_RETRY_ERROR_BODY_LIMIT, chat_wait).await?;
                upstream = rebuilt;
                let class = crate::gateway::key_pool::classify_failure(status_code, &headers, &body);
                let (message, _, code, _) = upstream_error_parts(status_code, &content_type, &body);
                let code = code.unwrap_or_else(|| status_code.to_string());
                let reason = format!("upstream_http_status:{status_code}");
                let retry_after = match &class {
                    crate::gateway::key_pool::FailureClass::RateLimited { retry_after } => *retry_after,
                    _ => crate::gateway::key_pool::retry_after(&headers),
                };
                let invalid_encrypted_content_skip =
                    auto_retry_skip_for_invalid_encrypted_content(status_code, &body);
                let skipped_because = match &class {
                    _ if payload_shrink_exhausted => Some("payload_shrink_exhausted"),
                    // 上游明确报加密内容校验不过：不可恢复，退避重发只会白耗预算（#3952）。
                    _ if invalid_encrypted_content_skip.is_some() => invalid_encrypted_content_skip,
                    // 本机第二跳已做完 413 缩小自救，第一跳不再对 413 触发通用退避重发（#3879）。
                    _ if relay.id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
                        && status_code == 413 => Some("gateway_payload_too_large"),
                    // 本机第二跳已因提交余量不足拒绝。第一跳立即释放正文，不在同一进程内持有并重发。
                    _ if relay.id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
                        && status_code == 503 && code == "local_memory_pressure" => Some("local_memory_pressure"),
                    crate::gateway::key_pool::FailureClass::QuotaExhausted { .. } => Some("quota_exhausted"),
                    crate::gateway::key_pool::FailureClass::AuthInvalid => Some("auth_invalid"),
                    crate::gateway::key_pool::FailureClass::ClientError
                        if crate::gateway::opencode::is_zen_free_client_restriction(status_code, &body) =>
                    {
                        Some("opencode_zen_free_client_only")
                    }
                    _ if failure_is_quota_or_auth(Some(&code), Some(&message)) => Some("quota_or_auth"),
                    _ => retry.blocked(),
                };
                if let Some(skipped_because) = skipped_because {
                    log_proxy_auto_retry_skipped(&relay, request_attempt, &reason, skipped_because);
                } else if let Some(retry) = auto_retry.as_mut()
                    && let Some(delay) = retry.schedule(retry_after)
                    && wait_scheduled_proxy_auto_retry(
                        retry,
                        delay,
                        &relay,
                        request_attempt,
                        &reason,
                        &mut retry_reasons,
                        live_request_id,
                    )
                    .await
                {
                    let detail = attempt_detail(request_attempt, Some(&code), Some(&message), delay);
                    if let Some(id) = live_request_id {
                        crate::request_log::update_running_attempt_detail(id, detail.clone());
                    }
                    request_trace.attempt_details.push(detail);
                    if buffer_chat && status_code == 502 && code == "empty_response" {
                        chat_replay = Some(buffered_chat::nonstream_body(upstream_body));
                    }
                    candidate_index = attempt;
                    continue 'request_attempts;
                }
            }
        }
        if (200..300).contains(&status_code)
            && !local_compaction_request
            && !is_compaction_request
            && let Some(key) = cache_key
        {
            // buffered 模式会提前返回，也必须记录普通请求的逻辑上下文字段。
            local_compaction::remember(key, cache_context, exec_adapted);
        }
        if let Some(body) = checked_chat_body {
            request_trace.attempts = request_attempt as u32;
            fill_retry_trace(&mut request_trace, &retry_reasons, foreign_compaction_dropped);
            return Ok(UpstreamProxyResponse {
                status_code,
                content_type: "text/event-stream".to_string(),
                is_stream: true,
                wire_api: UpstreamWireApi::Responses,
                compaction: false,
                native_compaction_passthrough: false,
                upstream_reasoning_included: false,
                buffered_body: Some(body),
                stream_prefix: Vec::new(),
                request_trace: Some(request_trace),
                response: None,
                exec_adapted: false,
                exec_outcome: None,
                websocket: None,
                web_search_context: None,
            });
        }
        // 200 的流式响应也可能带着 response.failed（官方 server_overloaded
        // 就是先回 200 再在流里失败）。开了「请求避震」时在向 Codex 写出任何字节前先预读；
        // 若识别到容量失败就退避后重发同一次上游请求。
        //
        // 拒收别家签发的加密内容（#2777）、拒收推理项的明文 content（#2917）也可能这样发生
        // （ChatGPT 后端、Grok 等先回 200 和 response.created，再发 response.failed / error）。
        // 只要还没提交给 Codex，同样改写请求后对同一候选重发；没开「请求避震」时也为这两类预读，
        // 但只按住生命周期事件，不拖慢推理摘要、正文等内容的转发。
        let foreign_compaction_stream_watch = !via_gateway
            && !foreign_compaction_handoff_retried
            && wire_api == UpstreamWireApi::Responses
            && crate::foreign_compaction_handoff::has_foreign_compaction(&upstream_body);
        let foreign_stream_watch = foreign_reasoning_handled
            && foreign_retries < crate::foreign_reasoning::MAX_RETRIES
            && crate::foreign_reasoning::has_encrypted_items(&upstream_body);
        let reasoning_content_watch = foreign_reasoning_handled
            && !reasoning_content_retried
            && crate::foreign_reasoning::has_reasoning_content(&upstream_body);
        // 只在直连中转时启用：经网关转发的请求由网关那一跳处理，官方账号成员不会这样拒收。
        let tool_rejection_watch = !via_gateway && !official_member && tool_retry.can_retry();
        let mut stream_prefix = Vec::new();
        if is_stream
            && (200..300).contains(&status_code)
            && wire_api == UpstreamWireApi::Responses
            && !is_compaction_request
            && !experimental_local_compaction
            && !exec_adapted
            && auto_retry.as_ref().is_some_and(ProxyAutoRetry::has_budget)
            && buffered_mode
        {
            match read_responses_stream_for_buffering(&mut upstream, live_request_id).await {
                BufferedResponsesStream::Complete {
                    body,
                    first_output_at_ms,
                    terminal_failure,
                } => {
                    // 整段缓冲：还没向 Codex 写出任何字节，流内拒收工具声明（#3565）就对同一成员重发。
                    if tool_rejection_watch
                        && let Some((code, message)) = terminal_failure.as_ref()
                        && let Some(action) =
                            tool_retry.prepare(&mut upstream_body, code.as_deref(), message.as_deref())
                    {
                        record_responses_tool_retry(&relay, action, request_attempt, &mut retry_reasons);
                        candidate_index = attempt;
                        continue 'request_attempts;
                    }
                    if let Some(first_output_at_ms) = first_output_at_ms {
                        request_trace.first_output_at_ms = Some(first_output_at_ms);
                    }
                    // 整段缓冲：还没向 Codex 写出任何字节，流内拒收推理明文（#2917）可以清空后重发。
                    if foreign_reasoning_handled
                        && !reasoning_content_retried
                        && let Some((code, message)) = terminal_failure.as_ref()
                        && crate::foreign_reasoning::is_reasoning_content_stream_failure(
                            code.as_deref(),
                            message.as_deref(),
                            &upstream_body,
                        )
                        && prepare_reasoning_content_retry(
                            &relay,
                            &mut upstream_body,
                            "buffered_stream",
                            is_stream,
                            &mut reasoning_content_retried,
                            &mut retry_reasons,
                            &foreign_scope,
                        )
                    {
                        candidate_index = attempt;
                        continue 'request_attempts;
                    }
                    // 整段缓冲：流内明确拒收外来压缩检查点时，生成文字交接后重发一次（#3533）。
                    if foreign_compaction_stream_watch
                        && let Some((code, message)) = terminal_failure.as_ref()
                        && crate::foreign_reasoning::is_foreign_compaction_stream_failure(
                            code.as_deref(),
                            message.as_deref(),
                        )
                        && prepare_foreign_compaction_handoff(
                            &relay,
                            &endpoint,
                            &upstream_body,
                            wire_api,
                            original_user_agent,
                            beta_features,
                            session_headers,
                            official_credential.as_ref(),
                            "buffered_stream",
                            is_stream,
                            &mut foreign_compaction_handoff_retried,
                            &mut retry_reasons,
                            &foreign_scope,
                        )
                        .await
                    {
                        candidate_index = attempt;
                        continue 'request_attempts;
                    }
                    // 整段缓冲：还没向 Codex 写出任何字节，流内拒收加密内容可以重发。
                    if foreign_stream_watch
                        && let Some((code, message)) = terminal_failure.as_ref()
                        && crate::foreign_reasoning::is_unverifiable_stream_failure(
                            code.as_deref(),
                            message.as_deref(),
                        )
                        && prepare_foreign_reasoning_retry(
                            &relay,
                            &mut upstream_body,
                            message.as_deref().or(code.as_deref()).unwrap_or(""),
                            "buffered_stream",
                            is_stream,
                            &mut foreign_retries,
                            &mut retry_reasons,
                            &foreign_scope,
                            &mut foreign_compaction_dropped,
                        )
                    {
                        candidate_index = attempt;
                        continue 'request_attempts;
                    }
                    if let Some((code, message)) = terminal_failure
                        && stream_failure_is_retryable(code.as_deref(), message.as_deref())
                    {
                        if !strict_aggregate_model {
                            crate::relay_rotation::record_relay_request_failure(&settings);
                        }
                        // 还有候选成员时先立即换下一个，别让同一个过载成员占住等待时间。
                        if has_more_candidates {
                            continue;
                        }
                        let reason = format!(
                            "upstream_buffered_overload:{}",
                            code.clone().unwrap_or_default()
                        );
                        if let Some(delay) = schedule_proxy_auto_retry(
                            &mut auto_retry,
                            &relay,
                            request_attempt,
                            &reason,
                            None,
                            &mut retry_reasons,
                            live_request_id,
                        )
                        .await
                        {
                            let detail = attempt_detail(
                                request_attempt,
                                code.as_deref(),
                                message.as_deref(),
                                delay,
                            );
                            if let Some(id) = live_request_id {
                                crate::request_log::update_running_attempt_detail(id, detail.clone());
                            }
                            request_trace.attempt_details.push(detail);
                            candidate_index = attempt;
                            continue 'request_attempts;
                        }
                    }
                    request_trace.attempts = request_attempt as u32;
                    fill_retry_trace(&mut request_trace, &retry_reasons, foreign_compaction_dropped);
                    return Ok(UpstreamProxyResponse {
                        web_search_context: None,
                        status_code,
                        is_stream: true,
                        content_type,
                        wire_api,
                        compaction: false,
                        native_compaction_passthrough: false,
                        upstream_reasoning_included,
                        buffered_body: Some(body),
                        stream_prefix: Vec::new(),
                        request_trace: Some(request_trace),
                        exec_adapted: false,
                        exec_outcome: None,
                        websocket: None,
                        response: None,
                    });
                }
                BufferedResponsesStream::Overflow {
                    prefix,
                    first_output_at_ms,
                } => {
                    stream_prefix = prefix;
                    if let Some(first_output_at_ms) = first_output_at_ms {
                        request_trace.first_output_at_ms = Some(first_output_at_ms);
                    }
                }
            }
        } else if is_stream
            && (200..300).contains(&status_code)
            && wire_api == UpstreamWireApi::Responses
            && !is_compaction_request
            && !experimental_local_compaction
            && !exec_adapted
            && (auto_retry.as_ref().is_some_and(ProxyAutoRetry::has_budget)
                || foreign_compaction_stream_watch
                || foreign_stream_watch
                || reasoning_content_watch
                || tool_rejection_watch)
        {
            // 重试预算已用尽时再缓冲没有收益，直接退回旧提交时机，
            // 避免为首字白等一个宽限窗口。没开「请求避震」、只为流内拒收加密内容 / 推理明文预读时，
            // 只按住生命周期事件。
            let attempt_commit_policy = attempt_commit_policy(commit_policy, auto_retry.as_ref());
            match peek_responses_stream_start(
                &mut upstream,
                attempt_commit_policy,
                live_request_id,
            )
            .await
            {
                StreamStartPeek::Forward {
                    prefix,
                    first_output_at_ms,
                } => {
                    stream_prefix = prefix;
                    if first_output_at_ms.is_some() {
                        request_trace.first_output_at_ms = first_output_at_ms;
                    }
                }
                StreamStartPeek::Failed {
                    prefix,
                    code,
                    message,
                    first_output_at_ms,
                } => {
                    // 预读还没提交给 Codex：流内拒收工具声明（#3565）就对同一成员重发。
                    if tool_rejection_watch
                        && let Some(action) =
                            tool_retry.prepare(&mut upstream_body, code.as_deref(), message.as_deref())
                    {
                        record_responses_tool_retry(&relay, action, request_attempt, &mut retry_reasons);
                        candidate_index = attempt;
                        continue 'request_attempts;
                    }
                    // 预读还没提交给 Codex：流内拒收推理明文（#2917）就清空后对同一候选重发。
                    if reasoning_content_watch
                        && crate::foreign_reasoning::is_reasoning_content_stream_failure(
                            code.as_deref(),
                            message.as_deref(),
                            &upstream_body,
                        )
                        && prepare_reasoning_content_retry(
                            &relay,
                            &mut upstream_body,
                            "stream",
                            is_stream,
                            &mut reasoning_content_retried,
                            &mut retry_reasons,
                            &foreign_scope,
                        )
                    {
                        candidate_index = attempt;
                        continue 'request_attempts;
                    }
                    // 预读还没提交给 Codex：流内明确拒收外来压缩检查点时生成文字交接重发一次（#3533）。
                    if foreign_compaction_stream_watch
                        && crate::foreign_reasoning::is_foreign_compaction_stream_failure(
                            code.as_deref(),
                            message.as_deref(),
                        )
                        && prepare_foreign_compaction_handoff(
                            &relay,
                            &endpoint,
                            &upstream_body,
                            wire_api,
                            original_user_agent,
                            beta_features,
                            session_headers,
                            official_credential.as_ref(),
                            "stream",
                            is_stream,
                            &mut foreign_compaction_handoff_retried,
                            &mut retry_reasons,
                            &foreign_scope,
                        )
                        .await
                    {
                        candidate_index = attempt;
                        continue 'request_attempts;
                    }
                    // 预读还没提交给 Codex：流内拒收加密内容就去掉一批后对同一候选重发。
                    if foreign_stream_watch
                        && crate::foreign_reasoning::is_unverifiable_stream_failure(
                            code.as_deref(),
                            message.as_deref(),
                        )
                        && prepare_foreign_reasoning_retry(
                            &relay,
                            &mut upstream_body,
                            message.as_deref().or(code.as_deref()).unwrap_or(""),
                            "stream",
                            is_stream,
                            &mut foreign_retries,
                            &mut retry_reasons,
                            &foreign_scope,
                            &mut foreign_compaction_dropped,
                        )
                    {
                        candidate_index = attempt;
                        continue 'request_attempts;
                    }
                    // 没开「请求避震」时这里只是为 #2777 / #2917 预读，其它失败照旧原样交给 Codex
                    // （过载由 ResponsesSseTransformer 改写成 Codex 认得的 server_overloaded，交给 Codex 自己重试）。
                    let retryable = auto_retry.as_ref().is_some_and(ProxyAutoRetry::has_budget)
                        && stream_failure_is_retryable(code.as_deref(), message.as_deref());
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "protocol_proxy.upstream_stream_failed",
                        json!({
                            "relayId": relay.id,
                            "relayName": relay.name,
                            "code": code,
                            "message": message,
                            "retryable": retryable,
                            "requestAttempt": request_attempt,
                        }),
                    );
                    if retryable {
                        if !strict_aggregate_model {
                            crate::relay_rotation::record_relay_request_failure(&settings);
                        }
                        // 聚合还有候选成员时先立即换下一个，别让同一个过载成员占住等待时间。
                        if has_more_candidates {
                            continue;
                        }
                        // 重试原因带上根因 code，请求日志里能直接看出为什么重试。
                        let retry_reason = match code
                            .as_deref()
                            .map(str::trim)
                            .filter(|code| !code.is_empty())
                        {
                            Some(code) => format!("upstream_stream_failed:{code}"),
                            None => "upstream_stream_failed:unknown".to_string(),
                        };
                        if let Some(delay) = schedule_proxy_auto_retry(
                            &mut auto_retry,
                            &relay,
                            request_attempt,
                            &retry_reason,
                            None,
                            &mut retry_reasons,
                            live_request_id,
                        )
                        .await
                        {
                            let detail = attempt_detail(
                                request_attempt,
                                code.as_deref(),
                                message.as_deref(),
                                delay,
                            );
                            if let Some(id) = live_request_id {
                                crate::request_log::update_running_attempt_detail(id, detail.clone());
                            }
                            request_trace.attempt_details.push(detail);
                            candidate_index = attempt;
                            continue 'request_attempts;
                        }
                    }
                    // 不重试时把预读前缀连同首字时间交回；否则请求日志会把
                    // 首字耗时记成开始转发的时刻，宽限窗口会虚增这段耗时。
                    stream_prefix = prefix;
                    if first_output_at_ms.is_some() {
                        request_trace.first_output_at_ms = first_output_at_ms;
                    }
                }
            }
        } else if is_stream
            && (200..300).contains(&status_code)
            && wire_api == UpstreamWireApi::ChatCompletions
            && !is_compaction_request
            && !experimental_local_compaction
            && !exec_adapted
            && !content_type.to_ascii_lowercase().contains("application/json")
            && (auto_retry.as_ref().is_some_and(ProxyAutoRetry::has_budget)
                || has_more_candidates
                || gateway_has_more)
        {
            // Chat Completions 轻量首字前预读（#3952）：只按住首段有效输出之前的空帧/保活帧，
            // HTTP 200 后立刻 TCP/TLS 断流或首字前过载时可立即换候选或退避重试。
            match peek_chat_stream_start(&mut upstream, live_request_id).await {
                StreamStartPeek::Forward {
                    prefix,
                    first_output_at_ms,
                } => {
                    stream_prefix = prefix;
                    if first_output_at_ms.is_some() {
                        request_trace.first_output_at_ms = first_output_at_ms;
                    }
                }
                StreamStartPeek::Failed {
                    prefix,
                    code,
                    message,
                    first_output_at_ms,
                } => {
                    let retryable = (auto_retry.as_ref().is_some_and(ProxyAutoRetry::has_budget)
                        || has_more_candidates
                        || gateway_has_more)
                        && stream_failure_is_retryable(code.as_deref(), message.as_deref());
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "protocol_proxy.upstream_stream_failed",
                        json!({
                            "relayId": relay.id,
                            "relayName": relay.name,
                            "wireApi": wire_api,
                            "code": code,
                            "message": message,
                            "retryable": retryable,
                            "requestAttempt": request_attempt,
                        }),
                    );
                    if retryable {
                        if !strict_aggregate_model {
                            crate::relay_rotation::record_relay_request_failure(&settings);
                        }
                        if has_more_candidates {
                            continue;
                        }
                        if gateway_has_more {
                            let detail = stream_failure_detail(code.as_deref(), message.as_deref());
                            let reason = if detail.is_empty() {
                                "upstream stream failed before first output".to_string()
                            } else {
                                detail
                            };
                            return Err(anyhow::anyhow!(
                                "供应商「{}」流式响应首字前中断（{}）",
                                relay.name,
                                reason
                            ));
                        }
                        let retry_reason = match code
                            .as_deref()
                            .map(str::trim)
                            .filter(|code| !code.is_empty())
                        {
                            Some(code) => format!("upstream_stream_failed:{code}"),
                            None => "upstream_stream_failed:unknown".to_string(),
                        };
                        if let Some(delay) = schedule_proxy_auto_retry(
                            &mut auto_retry,
                            &relay,
                            request_attempt,
                            &retry_reason,
                            None,
                            &mut retry_reasons,
                            live_request_id,
                        )
                        .await
                        {
                            let detail = attempt_detail(
                                request_attempt,
                                code.as_deref(),
                                message.as_deref(),
                                delay,
                            );
                            if let Some(id) = live_request_id {
                                crate::request_log::update_running_attempt_detail(
                                    id,
                                    detail.clone(),
                                );
                            }
                            request_trace.attempt_details.push(detail);
                            candidate_index = attempt;
                            continue 'request_attempts;
                        }
                    }
                    stream_prefix = prefix;
                    if first_output_at_ms.is_some() {
                        request_trace.first_output_at_ms = first_output_at_ms;
                    }
                }
            }
        }
        // 成功，或重试预算用尽：把（最后一个）上游响应交给 Codex。
        // 请求了 SSE 的兼容上游也可能返回 JSON 摘要；让调用方选择 JSON 包装器。
        request_trace.attempts = request_attempt as u32;
        fill_retry_trace(&mut request_trace, &retry_reasons, foreign_compaction_dropped);
        let json_compaction = is_compaction_request
            && content_type
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"));
        let live_web_search = web_search_execution
            && is_stream
            && content_type.contains("text/event-stream")
            && request_wants_stream(&request_json);
        if live_web_search {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "web_search.enabled",
                json!({
                    "relayId": relay.id,
                    "relayName": relay.name,
                    "provider": format!("{:?}", settings.web_search.provider),
                    "resultLimit": settings.web_search.result_limit,
                    "timeoutSeconds": settings.web_search.timeout_seconds
                }),
            );
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "web_search.native_tool_detected",
                json!({
                    "relayId": relay.id,
                    "toolType": "web_search"
                }),
            );
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "web_search.first_response_received",
                json!({
                    "relayId": relay.id,
                    "statusCode": status_code,
                    "contentType": content_type,
                    "stream": true
                }),
            );
            // 马上要 return：直接移交请求体，不再整份 clone（#3362）。
            return Ok(UpstreamProxyResponse {
                web_search_context: Some(Box::new(WebSearchExecutionContext {
                    relay: relay.clone(),
                    endpoint: endpoint.clone(),
                    chat_request: upstream_body,
                    original_request: request_json,
                    settings,
                    original_user_agent: original_user_agent.map(str::to_string),
                    beta_features: beta_features.map(str::to_string),
                    search_endpoint: None,
                })),
                status_code,
                is_stream: true,
                content_type,
                wire_api,
                compaction: is_compaction_request,
                native_compaction_passthrough: false,
                buffered_body: None,
                stream_prefix,
                request_trace: Some(request_trace),
                upstream_reasoning_included,
                exec_adapted,
                exec_outcome: None,
                websocket: None,
                response: Some(upstream),
            });
        }
        if web_search_execution && (200..300).contains(&status_code) {
            let upstream = UpstreamProxyResponse {
                web_search_context: None,
                status_code,
                is_stream: (is_stream && !json_compaction)
                    || content_type.contains("text/event-stream"),
                content_type,
                wire_api,
                upstream_reasoning_included,
                compaction: is_compaction_request,
                native_compaction_passthrough: false,
                buffered_body: None,
                stream_prefix,
                request_trace: Some(request_trace),
                exec_adapted,
                exec_outcome: (exec_adapted && (200..300).contains(&status_code)).then(|| {
                    crate::responses_exec_transport::ExecOutcome::new(key, adapted_tools, &settings)
                }),
                websocket: None,
                response: Some(upstream),
            };
            return Box::pin(execute_web_search_round(
                live_request_id,
                upstream,
                relay.clone(),
                endpoint,
                upstream_body,
                &request_json,
                &settings,
                original_user_agent,
                beta_features,
                session_headers,
                None,
            ))
            .await;
        }
        return Ok(UpstreamProxyResponse {
            web_search_context: None,
            status_code,
            is_stream: (is_stream && !json_compaction)
                || content_type.contains("text/event-stream"),
            content_type,
            wire_api,
            compaction: is_compaction_request,
            upstream_reasoning_included,
            native_compaction_passthrough: false,
            buffered_body: None,
            stream_prefix,
            request_trace: Some(request_trace),
            exec_adapted,
            exec_outcome: (exec_adapted && (200..300).contains(&status_code)).then(|| {
                crate::responses_exec_transport::ExecOutcome::new(key, adapted_tools, &settings)
            }),
            websocket: None,
            response: Some(upstream),
        });
    }
}

/// 被拒记忆的作用域（#2777）：供应商 + 这次实际使用的凭据。官方登录成员按账号 id，
/// 其它按发出去的 Key（网关展开多 Key 时 `relay.api_key` 已换成这个候选的 Key）；
/// 都拿不到时退回只按供应商。
fn foreign_reasoning_scope(
    relay: &crate::settings::RelayProfile,
    official_credential: Option<&crate::official_login::OfficialCredential>,
) -> String {
    let credential = match official_credential {
        Some(credential) => credential.account_id.as_str(),
        None => relay.api_key.as_str(),
    };
    crate::foreign_reasoning::memory_scope(&relay.id, Some(credential))
}

/// 去掉别家签发的压缩上下文会丢掉压缩前的对话内容：记诊断日志，便于事后查明为什么上游「忘了」前文。
fn log_foreign_compaction_dropped(
    relay: &crate::settings::RelayProfile,
    dropped: usize,
    stage: &str,
) {
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.foreign_compaction_dropped",
        json!({
            "relayId": relay.id,
            "relayName": relay.name,
            "dropped": dropped,
            "stage": stage
        }),
    );
}

/// 把重试原因写进请求日志轨迹。去掉过别家压缩上下文时追加
/// [`crate::foreign_reasoning::COMPACTION_DROPPED_REASON`]，它只是说明，不计入自动重试次数。
/// 工具拒收重发记进请求日志的重试原因和诊断日志（#3565）。
fn record_responses_tool_retry(
    relay: &crate::settings::RelayProfile,
    action: responses_tool_retry::ToolRetryAction,
    request_attempt: usize,
    retry_reasons: &mut Vec<String>,
) {
    let reason = action.reason();
    retry_reasons.push(reason.to_string());
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.responses_tool_retry",
        json!({
            "relayId": relay.id,
            "relayName": relay.name,
            "requestAttempt": request_attempt,
            "reason": reason,
        }),
    );
}

fn fill_retry_trace(
    trace: &mut crate::request_log::RequestTrace,
    retry_reasons: &[String],
    foreign_compaction_dropped: bool,
) {
    trace.auto_retries = retry_reasons.len() as u32;
    trace.retry_reasons = retry_reasons.to_vec();
    if foreign_compaction_dropped {
        trace
            .retry_reasons
            .push(crate::foreign_reasoning::COMPACTION_DROPPED_REASON.to_string());
    }
}

/// 上游拒收了别家签发的加密内容（#2777）：按报错去掉一批加密项并记住被这家（`scope`，见
/// [`foreign_reasoning_scope`]）拒收过，调用方随后对同一候选重发——重发时请求从头重建，
/// [`crate::foreign_reasoning::strip_remembered`] 会把记住的项提前去掉。
/// 返回 `false` 表示已经没有可去的项，错误照常交回。
#[allow(clippy::too_many_arguments)]
fn prepare_foreign_reasoning_retry(
    relay: &crate::settings::RelayProfile,
    upstream_body: &mut Value,
    error_text: &str,
    stage: &str,
    is_stream: bool,
    foreign_retries: &mut u32,
    retry_reasons: &mut Vec<String>,
    scope: &str,
    foreign_compaction_dropped: &mut bool,
) -> bool {
    let removed = crate::foreign_reasoning::strip_rejected_batch(scope, upstream_body, error_text);
    if removed.total() == 0 {
        return false;
    }
    *foreign_retries += 1;
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.foreign_reasoning_retry",
        json!({
            "relayId": relay.id,
            "relayName": relay.name,
            "stripped": removed.total(),
            "compaction": removed.compaction,
            "stage": stage,
            "retry": *foreign_retries,
            "stream": is_stream
        }),
    );
    if removed.compaction > 0 {
        // 重发时按记忆再提前去掉同一批，不重复记日志。
        *foreign_compaction_dropped = true;
        log_foreign_compaction_dropped(relay, removed.compaction, stage);
    }
    retry_reasons.push(crate::foreign_reasoning::RETRY_REASON.to_string());
    true
}

/// 上游拒收历史项的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryRejection {
    /// 多次检索返回了同名工具命名空间（#2156 / #2166）。
    DuplicateNamespace,
    /// 别家签发的加密内容校验不过（#2777）。
    EncryptedContent,
    /// 推理项不许带明文 content（#2917）。
    ReasoningContent,
    /// 外来原生压缩检查点无法被目标供应商读取或转换（#3533）。
    ForeignCompaction,
}

/// 上游明确拒收外来压缩检查点（#3533）：按 `(thread_id, digest)` 粒度加锁，
/// 从本机可见 rollout 读取历史并生成文字交接（摘要请求失败时回退为可见历史交接），
/// 按 `scope` 写入缓存后由调用方重发当前候选一次。
#[allow(clippy::too_many_arguments)]
async fn prepare_foreign_compaction_handoff(
    relay: &crate::settings::RelayProfile,
    endpoint: &str,
    upstream_body: &Value,
    wire_api: UpstreamWireApi,
    original_user_agent: Option<&str>,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    official_credential: Option<&crate::official_login::OfficialCredential>,
    stage: &str,
    is_stream: bool,
    retried: &mut bool,
    retry_reasons: &mut Vec<String>,
    scope: &str,
) -> bool {
    let Some(thread_id) = crate::foreign_compaction_handoff::extract_thread_id(
        session_headers.thread_id,
        session_headers.session_id,
        upstream_body,
    ) else {
        return false;
    };
    let Some(digest) = crate::foreign_compaction_handoff::checkpoint_digest(upstream_body) else {
        return false;
    };
    let _guard = crate::foreign_compaction_handoff::lock_handoff_key(&thread_id, &digest).await;

    let state_dir = crate::paths::default_app_state_dir();
    let codex_home = crate::codex_sqlite::default_codex_home_dir();

    // 并发或其它 scope 可能已经为同一 (thread_id, digest) 生成过交接文本，直接复用并登记当前 scope。
    let state_for_lookup = state_dir.clone();
    let thread_for_lookup = thread_id.clone();
    let digest_for_lookup = digest.clone();
    let existing = tokio::task::spawn_blocking(move || {
        crate::foreign_compaction_handoff::cached_summary_any_scope(
            &state_for_lookup,
            &thread_for_lookup,
            &digest_for_lookup,
        )
    })
    .await
    .ok()
    .flatten();

    let (summary, used_fallback) = if let Some(cached) = existing {
        (cached, false)
    } else {
        let home_for_read = codex_home.clone();
        let thread_for_read = thread_id.clone();
        let transcript = match tokio::task::spawn_blocking(move || {
            crate::foreign_compaction_handoff::visible_transcript(&home_for_read, &thread_for_read)
        })
        .await
        {
            Ok(Ok(text)) => text,
            Ok(Err(error)) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "protocol_proxy.foreign_compaction_handoff_transcript_failed",
                    json!({
                        "relayId": relay.id,
                        "relayName": relay.name,
                        "stage": stage,
                        "error": error.to_string(),
                    }),
                );
                return false;
            }
            Err(_) => return false,
        };

        let model = upstream_body
            .get("model")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(&relay.model);
        let summary_request = json!({
            "model": model,
            "instructions": crate::foreign_compaction_handoff::SUMMARY_INSTRUCTION,
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": transcript }]
            }],
            "stream": false,
            "store": false
        });
        let summary_attempt = match send_responses_upstream_request(
            relay,
            endpoint,
            &summary_request,
            wire_api,
            false,
            original_user_agent,
            beta_features,
            session_headers,
            official_credential,
            Duration::from_secs(60),
        )
        .await
        {
            Ok(response) if response.status().is_success() => response
                .bytes()
                .await
                .ok()
                .and_then(|bytes| crate::foreign_compaction_handoff::extract_summary_text(&bytes)),
            _ => None,
        };
        match summary_attempt {
            Some(text) => (text, false),
            None => (
                crate::foreign_compaction_handoff::fallback_handoff_from_transcript(&transcript),
                true,
            ),
        }
    };

    let state_for_save = state_dir.clone();
    let scope_for_save = scope.to_string();
    let thread_for_save = thread_id.clone();
    let digest_for_save = digest.clone();
    let summary_for_save = summary.clone();
    let save_ok = tokio::task::spawn_blocking(move || {
        crate::foreign_compaction_handoff::remember_handoff(
            &state_for_save,
            &scope_for_save,
            &thread_for_save,
            &digest_for_save,
            &summary_for_save,
        )
    })
    .await
    .is_ok_and(|result| result.is_ok());
    if !save_ok {
        return false;
    }

    *retried = true;
    retry_reasons.push(crate::foreign_compaction_handoff::RETRY_REASON.to_string());
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.foreign_compaction_handoff_retry",
        json!({
            "relayId": relay.id,
            "relayName": relay.name,
            "stage": stage,
            "stream": is_stream,
            "fallback": used_fallback,
        }),
    );
    true
}

/// 上游不收推理项的明文 `content`（#2917，DeepSeek / GLM 转换回来的思考过程）：清空所有推理项的
/// `content` 并记住这家（`scope`，见 [`foreign_reasoning_scope`]）的这个模型不收，调用方随后对同一候选
/// 重发——重发时请求从头重建，[`crate::foreign_reasoning::strip_remembered_reasoning_content`] 会再清空。
/// 返回 `false` 表示已经没有可清的，错误照常交回。
fn prepare_reasoning_content_retry(
    relay: &crate::settings::RelayProfile,
    upstream_body: &mut Value,
    stage: &str,
    is_stream: bool,
    reasoning_content_retried: &mut bool,
    retry_reasons: &mut Vec<String>,
    scope: &str,
) -> bool {
    let emptied = crate::foreign_reasoning::strip_rejected_reasoning_content(scope, upstream_body);
    if emptied == 0 {
        return false;
    }
    *reasoning_content_retried = true;
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.reasoning_content_retry",
        json!({
            "relayId": relay.id,
            "relayName": relay.name,
            "model": upstream_body.get("model").and_then(Value::as_str).unwrap_or(""),
            "emptied": emptied,
            "stage": stage,
            "stream": is_stream
        }),
    );
    retry_reasons.push(crate::foreign_reasoning::CONTENT_RETRY_REASON.to_string());
    true
}

/// xAI 的 Responses 接口（api.x.ai 与 SuperGrok 订阅代理）只认 function 等内置工具类型，
/// 不认 Codex 的 custom 工具、namespace、客户端执行的 tool_search 等，请求要先整理。
fn upstream_rejects_custom_tools(relay: &crate::settings::RelayProfile) -> bool {
    reqwest::Url::parse(relay.base_url.trim())
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| {
            ["x.ai", "grok.com"]
                .iter()
                .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
        })
}

/// 请求的模型名带 `kimi`（如 `kimi-k3.1-pro`、`moonshot/kimi-k2`）：
/// 中转站转发的也是 Kimi 的接口（#3068）。
fn request_model_is_kimi(body: &Value) -> bool {
    body.get("model")
        .and_then(Value::as_str)
        .is_some_and(|model| model.to_ascii_lowercase().contains("kimi"))
}

/// 手工开关优先命中普通严格上游；Kimi 官方地址和带 kimi 的模型名继续自动命中。
fn should_strip_responses_output_encrypted_content(
    relay: &crate::settings::RelayProfile,
    wire_api: UpstreamWireApi,
    body: &Value,
) -> bool {
    wire_api == UpstreamWireApi::Responses
        && (relay.strips_responses_output_encrypted_content()
            || crate::relay_config::upstream_is_kimi_official_responses(relay)
            || request_model_is_kimi(body))
}

/// 去掉 Responses 顶层 `include` 里的 Codex 私有 `output.encrypted_content`，
/// 保留 `reasoning.encrypted_content` 及其他合法项；过滤后为空就整个去掉。
fn strip_responses_output_encrypted_content(body: &mut Value) -> bool {
    let Some(object) = body.as_object_mut() else {
        return false;
    };
    let Some(include) = object.get("include").and_then(Value::as_array) else {
        return false;
    };
    let kept = include
        .iter()
        .filter(|entry| entry.as_str() != Some("output.encrypted_content"))
        .cloned()
        .collect::<Vec<_>>();
    if kept.len() == include.len() {
        return false;
    }
    if kept.is_empty() {
        object.remove("include");
    } else {
        object.insert("include".to_string(), Value::Array(kept));
    }
    true
}

/// 只处理 Responses `input[].content[]` 与 `function_call_output.output[]`
/// 里的 `input_image`；其他协议中的图片块保持原样。
fn strip_input_image_details(body: &mut Value) -> bool {
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for item in items {
        for parts_key in ["content", "output"] {
            let Some(parts) = item.get_mut(parts_key).and_then(Value::as_array_mut) else {
                continue;
            };
            for part in parts {
                if part.get("type").and_then(Value::as_str) != Some("input_image") {
                    continue;
                }
                let Some(part) = part.as_object_mut() else {
                    continue;
                };
                changed |= part.remove("detail").is_some();
            }
        }
    }

    changed
}

/// 目录外模型名 → 当前供应商默认模型的映射（#1183 / #1446 / #1457）。
///
/// Codex 客户端的自动审查（`codex-auto-review`）、标题/摘要、子代理等后台任务
/// 固定使用 gpt-* 或内部模型名，不经用户选模；第三方上游没有这些名字，原样
/// 转发只会得到「No available channel / 模型不存在」类错误，还可能按失败重试
/// 持续消耗额度。维护者定的方向是「按来源映射」，不丢弃请求
/// （<https://github.com/BigPizzaV3/CodexPlusPlus/issues/1183#issuecomment-6052622554>）。
///
/// 规则：请求模型（剥掉 `[1M]` 窗口后缀后，忽略大小写）不在当前供应商公布的
/// 模型集里时，改写为该供应商的默认模型。公布的模型集沿用
/// `active_published_model_ids` 的口径——官方登录（未混入 API）返回空集
/// （chatgpt.com 后端本来就有 gpt-*，不映射）；聚合供应商有自己的按成员归因
/// 与「不做静默改派」策略，不在此处理。返回 `None` 表示照原样转发。
fn unlisted_model_replacement(
    settings: &crate::settings::BackendSettings,
    model: &str,
) -> Option<String> {
    // 托管本地网关（CODEX_GATEWAY_RELAY_ID）有独立的自动审批、起名、停用模型拦截与未知模型策略，
    // 第一跳不得提前把模型改写成默认模型（#3916）。
    if !settings.protocol_proxy_map_unlisted_models
        || settings.active_aggregate_relay_profile().is_some()
        || settings.active_relay_id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
    {
        return None;
    }
    let model = model.trim();
    // 自动审批模型优先（#1446）：供应商配置了 autoReviewModel 时，codex-auto-review
    // 交给 `auto_review_model_rewrite` 按配置改写；这里若先改成默认模型，
    // 那条规则就再也匹配不上，用户配置的审批模型会被静默覆盖。
    if auto_review_model_rewrite(&settings.active_relay_profile(), model).is_some() {
        return None;
    }
    let published = crate::model_catalog::active_published_model_ids(settings);
    if published.is_empty() {
        return None;
    }
    if model.is_empty() {
        return None;
    }
    let (slug, _) = crate::model_suffix::parse_model_suffix(model);
    let slug_lower = slug.to_ascii_lowercase();
    let raw_lower = model.to_ascii_lowercase();
    if published.iter().any(|id| {
        let id = id.to_ascii_lowercase();
        id == slug_lower || id == raw_lower
    }) {
        return None;
    }
    let replacement = crate::relay_config::relay_profile_model(&settings.active_relay_profile())
        .trim()
        .to_string();
    (!replacement.is_empty()).then_some(replacement)
}

/// 每对「来源 → 目标」只记一条映射诊断日志：#1183 的后台探测约每秒一次，
/// 逐请求记录会把诊断文件刷大（同类投诉见 #2681）。
fn log_unlisted_model_mapping(source: &str, replacement: &str) {
    static LOGGED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let key = format!(
        "{}->{}",
        source.to_ascii_lowercase(),
        replacement.to_ascii_lowercase()
    );
    let logged = LOGGED.get_or_init(Default::default);
    // 临界区只有 HashSet::insert，不会恐慌；即便锁中毒（Err）也取回内部
    // 状态继续去重，保证「每对只记一条」在任何情况下都成立。
    let mut guard = logged
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !guard.insert(key) {
        return;
    }
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.unlisted_model_mapped",
        json!({"from": source, "to": replacement}),
    );
}

fn select_model_route(
    settings: &crate::settings::BackendSettings,
    model: &str,
) -> anyhow::Result<Option<ModelRouteSelection>> {
    if model.is_empty() || settings.active_aggregate_relay_profile().is_some() {
        return Ok(None);
    }

    let source = settings.active_relay_profile();
    let Some(route) = source
        .model_routes
        .iter()
        .find(|route| route.model.trim() == model)
    else {
        return Ok(None);
    };
    let target_relay_id = route.target_relay_id.trim();
    if target_relay_id == source.id {
        anyhow::bail!("模型路由不能指向当前供应商自身：{model}");
    }
    let mut target = settings
        .relay_profiles
        .iter()
        .find(|profile| profile.id == target_relay_id)
        .cloned()
        .with_context(|| format!("模型路由目标供应商不存在：{target_relay_id}"))?;
    if target.relay_mode == crate::settings::RelayMode::Aggregate {
        anyhow::bail!("模型路由目标不能是聚合供应商：{}", target.name);
    }
    if target.protocol != RelayProtocol::Responses {
        anyhow::bail!("模型路由目标必须使用 Responses API：{}", target.name);
    }
    target.local_compaction_prompt_at_end |= source.local_compaction_prompt_at_end_enabled();

    let upstream_model = if route.target_model.trim().is_empty() {
        model.to_string()
    } else {
        route.target_model.trim().to_string()
    };
    Ok(Some(ModelRouteSelection {
        relay: target,
        source_relay_id: source.id,
        source_model: model.to_string(),
        upstream_model,
    }))
}

fn aggregate_upstream_model_override(
    settings: &crate::settings::BackendSettings,
    relay: &crate::settings::RelayProfile,
) -> Option<String> {
    settings.active_aggregate_relay_profile()?;
    let model = crate::relay_config::relay_profile_model(relay);
    let model = model.trim();
    (!model.is_empty()).then(|| model.to_string())
}

pub async fn open_models_proxy_request(
    original_user_agent: Option<&str>,
) -> anyhow::Result<UpstreamProxyResponse> {
    let settings = SettingsStore::default().load().unwrap_or_default();
    let relay = crate::relay_rotation::select_relay_for_probe(&settings)?;
    validate_upstream(&relay)?;

    // 官方登录成员没有 base_url：模型列表同样发往 chatgpt.com 后端并带账号身份。
    let official_member = crate::official_login::member_uses_official_login_transport(&relay);
    let official_credential = if official_member {
        Some(crate::official_login::resolve_official_credential(&relay, false).await?)
    } else {
        None
    };
    let base_url = if official_member {
        crate::official_login::official_base_url()
    } else {
        relay.base_url.clone()
    };
    let endpoint = models_url(&base_url);
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.models_request",
        json!({
            "relayId": relay.id,
            "relayName": relay.name,
            "endpoint": endpoint,
            "wireApi": UpstreamWireApi::Responses
        }),
    );
    let request = crate::http_client::proxied_client_for_relay(&effective_user_agent(
        &relay.user_agent,
        original_user_agent,
    ), &relay)?
    .get(endpoint);
    let request = match &official_credential {
        Some(credential) => with_official_login_auth(request, &relay, credential),
        None => with_relay_auth(request, &relay),
    };
    let upstream = send_upstream_request(request).await?;
    let status_code = upstream.status().as_u16();
    let content_type = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json; charset=utf-8")
        .to_string();

    Ok(UpstreamProxyResponse {
        web_search_context: None,
        status_code,
        is_stream: false,
        content_type,
        wire_api: UpstreamWireApi::Responses,
        upstream_reasoning_included: false,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        stream_prefix: Vec::new(),
        request_trace: None,
        exec_adapted: false,
        exec_outcome: None,
        websocket: None,
        response: Some(upstream),
    })
}

pub async fn open_audio_transcriptions_proxy_request(
    body: &[u8],
    content_type: &str,
    original_user_agent: Option<&str>,
) -> anyhow::Result<UpstreamProxyResponse> {
    let settings = SettingsStore::default().load().unwrap_or_default();
    let relay = crate::relay_rotation::select_relay_for_probe(&settings)?;
    validate_upstream(&relay)?;
    if crate::official_login::member_uses_official_login_transport(&relay) {
        anyhow::bail!("音频转写暂不支持官方登录成员「{}」", relay.name);
    }
    let content_type = content_type.trim();
    if content_type.is_empty() {
        anyhow::bail!("Audio transcriptions 请求缺少 Content-Type");
    }

    let endpoint = audio_transcriptions_url(&relay.base_url);
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.audio_transcriptions_request",
        json!({
            "relayId": relay.id,
            "relayName": relay.name,
            "endpoint": endpoint,
            "wireApi": UpstreamWireApi::AudioTranscriptions,
            "bodyBytes": body.len()
        }),
    );
    let request = crate::http_client::protocol_proxy_client_for_relay(&effective_user_agent(
        &relay.user_agent,
        original_user_agent,
    ), &relay)?
    .post(endpoint)
    .header(reqwest::header::CONTENT_TYPE, content_type)
    .body(body.to_vec());
    let upstream = send_upstream_request(with_relay_auth(request, &relay)).await?;
    let status_code = upstream.status().as_u16();
    let content_type = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json; charset=utf-8")
        .to_string();

    Ok(UpstreamProxyResponse {
        web_search_context: None,
        status_code,
        is_stream: false,
        content_type,
        wire_api: UpstreamWireApi::AudioTranscriptions,
        upstream_reasoning_included: false,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        stream_prefix: Vec::new(),
        request_trace: None,
        exec_adapted: false,
        exec_outcome: None,
        websocket: None,
        response: Some(upstream),
    })
}

pub async fn open_image_generations_proxy_request(
    body: &[u8],
    original_user_agent: Option<&str>,
) -> anyhow::Result<UpstreamProxyResponse> {
    open_image_proxy_request(
        body,
        "application/json",
        original_user_agent,
        ImageProxyEndpoint::Generations,
    )
    .await
}

pub async fn open_image_edits_proxy_request(
    body: &[u8],
    content_type: &str,
    original_user_agent: Option<&str>,
) -> anyhow::Result<UpstreamProxyResponse> {
    open_image_proxy_request(
        body,
        content_type,
        original_user_agent,
        ImageProxyEndpoint::Edits,
    )
    .await
}

#[derive(Debug, Clone, Copy)]
enum ImageProxyEndpoint {
    Generations,
    Edits,
}

impl ImageProxyEndpoint {
    fn url(self, base_url: &str) -> String {
        match self {
            Self::Generations => image_generations_url(base_url),
            Self::Edits => image_edits_url(base_url),
        }
    }

    fn wire_api(self) -> UpstreamWireApi {
        match self {
            Self::Generations => UpstreamWireApi::ImageGenerations,
            Self::Edits => UpstreamWireApi::ImageEdits,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Generations => "image_generations",
            Self::Edits => "image_edits",
        }
    }

    /// Codex CLI 的图片扩展按 `{provider base_url}/{path}` 拼接上游地址；
    /// 官方登录通道同样复用这两个相对路径。
    fn path(self) -> &'static str {
        match self {
            Self::Generations => "images/generations",
            Self::Edits => "images/edits",
        }
    }
}

async fn open_image_proxy_request(
    body: &[u8],
    content_type: &str,
    original_user_agent: Option<&str>,
    endpoint_kind: ImageProxyEndpoint,
) -> anyhow::Result<UpstreamProxyResponse> {
    let settings = SettingsStore::default().load().unwrap_or_default();
    let relay = crate::relay_rotation::select_relay_for_probe(&settings)?;
    open_image_request_with_relay(&relay, body, content_type, original_user_agent, endpoint_kind).await
}

/// 网关的生图入口：发给指定的上游（网关按「生图模型」选好，Key 也已换好）。
/// `edits` 为 true 时走 `/images/edits`（multipart），否则 `/images/generations`。
pub async fn open_gateway_image_request(
    relay: &crate::settings::RelayProfile,
    edits: bool,
    body: &[u8],
    content_type: &str,
    original_user_agent: Option<&str>,
) -> anyhow::Result<UpstreamProxyResponse> {
    let endpoint_kind = if edits {
        ImageProxyEndpoint::Edits
    } else {
        ImageProxyEndpoint::Generations
    };
    open_image_request_with_relay(relay, body, content_type, original_user_agent, endpoint_kind).await
}

async fn open_image_request_with_relay(
    relay: &crate::settings::RelayProfile,
    body: &[u8],
    content_type: &str,
    original_user_agent: Option<&str>,
    endpoint_kind: ImageProxyEndpoint,
) -> anyhow::Result<UpstreamProxyResponse> {
    let relay = relay.clone();
    let content_type = normalize_image_content_type(content_type, endpoint_kind)?;
    // 官方登录成员：Codex CLI 的 imagegen 扩展会把图片请求发给当前 provider 的
    // base_url；聚合代理下该地址是本地协议代理，这里要像 /responses、/models 一样
    // 用该账号的 OAuth 凭据转发到 chatgpt.com 后端，而不是直接拒绝。
    if crate::official_login::member_uses_official_login_transport(&relay) {
        return open_official_image_proxy_request(
            body,
            content_type,
            original_user_agent,
            endpoint_kind,
            &relay,
        )
        .await;
    }

    let base_url = if relay.upstream_base_url.trim().is_empty() {
        crate::relay_config::relay_profile_base_url(&relay)
    } else {
        relay.upstream_base_url.trim().to_string()
    };
    if is_local_protocol_proxy_base_url(&base_url) {
        anyhow::bail!("图片上游 Base URL 不能指向本地协议代理");
    }
    if base_url.trim().is_empty() {
        anyhow::bail!("图片上游 Base URL 不能为空");
    }
    if relay.api_key.trim().is_empty() && !relay.uses_no_auth() {
        anyhow::bail!("图片上游 Key 不能为空");
    }
    let endpoint = endpoint_kind.url(&base_url);
    let wire_api = endpoint_kind.wire_api();
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.image_request",
        json!({
            "relayId": relay.id,
            "relayName": relay.name,
            "endpoint": endpoint,
            "wireApi": wire_api,
            "bodyBytes": body.len(),
            "endpointKind": endpoint_kind.name()
        }),
    );
    let request = crate::http_client::protocol_proxy_client_for_relay(&effective_user_agent(
        &relay.user_agent,
        original_user_agent,
    ), &relay)?
    .post(endpoint)
    .header(reqwest::header::CONTENT_TYPE, content_type)
    .body(body.to_vec());
    let upstream = send_upstream_request_with_header_timeout(
        with_relay_auth(request, &relay),
        image_header_timeout(),
    )
    .await?;
    let status_code = upstream.status().as_u16();
    let content_type = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json; charset=utf-8")
        .to_string();

    Ok(UpstreamProxyResponse {
        web_search_context: None,
        status_code,
        is_stream: false,
        content_type,
        wire_api,
        upstream_reasoning_included: false,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        stream_prefix: Vec::new(),
        request_trace: None,
        exec_adapted: false,
        exec_outcome: None,
        websocket: None,
        response: Some(upstream),
    })
}

/// 图片接口的 Content-Type 归一化：官方登录通道和 API 通道共用。
fn normalize_image_content_type<'a>(
    content_type: &'a str,
    endpoint_kind: ImageProxyEndpoint,
) -> anyhow::Result<&'a str> {
    let content_type = content_type.trim();
    Ok(if content_type.is_empty() {
        match endpoint_kind {
            ImageProxyEndpoint::Generations => "application/json",
            ImageProxyEndpoint::Edits => {
                anyhow::bail!("图片 edits 请求缺少 Content-Type");
            }
        }
    } else {
        content_type
    })
}

/// 官方登录成员的生图上游：Codex CLI 的 imagegen 扩展对官方 provider 会请求
/// `{chatgpt backend}/images/{generations|edits}`，凭据是 ChatGPT OAuth，
/// 不是本地代理 Key。这里按同样的相对路径和认证头转发。
async fn open_official_image_proxy_request(
    body: &[u8],
    content_type: &str,
    original_user_agent: Option<&str>,
    endpoint_kind: ImageProxyEndpoint,
    relay: &crate::settings::RelayProfile,
) -> anyhow::Result<UpstreamProxyResponse> {
    let credential = crate::official_login::resolve_official_credential(relay, false).await?;
    let endpoint = format!(
        "{}/{}",
        crate::official_login::official_base_url().trim_end_matches('/'),
        endpoint_kind.path()
    );
    let wire_api = endpoint_kind.wire_api();
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.image_request",
        json!({
            "relayId": relay.id,
            "relayName": relay.name,
            "endpoint": endpoint,
            "wireApi": wire_api,
            "bodyBytes": body.len(),
            "endpointKind": endpoint_kind.name(),
            "officialLogin": true
        }),
    );
    let request = crate::http_client::protocol_proxy_client_for_relay(
        &effective_user_agent(&relay.user_agent, original_user_agent),
        &relay
    )?
    .post(endpoint)
    .header(reqwest::header::CONTENT_TYPE, content_type)
    .body(body.to_vec());
    let upstream = send_upstream_request_with_header_timeout(
        with_official_login_auth(request, relay, &credential),
        image_header_timeout(),
    )
    .await?;
    let status_code = upstream.status().as_u16();
    let content_type = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json; charset=utf-8")
        .to_string();

    Ok(UpstreamProxyResponse {
        web_search_context: None,
        status_code,
        is_stream: false,
        content_type,
        wire_api,
        upstream_reasoning_included: false,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        stream_prefix: Vec::new(),
        request_trace: None,
        exec_adapted: false,
        exec_outcome: None,
        websocket: None,
        response: Some(upstream),
    })
}

/// 模型请求等上游响应头的上限。非流式请求要整段生成完才回响应头，和压缩是同一种情况：
/// 按探测类请求的 30 秒等，大上下文的非流式调用必然超时，客户端重试同一请求就一直 502（#3164）。
fn response_header_timeout(is_stream: bool) -> Option<Duration> {
    model_response_header_timeout(is_stream)
}

/// Responses 代理一次上游请求等响应头的上限：
/// - 配置 `0` 时关闭响应头超时（返回 `None`）；
/// - 自定义正数时覆盖流式与非流式模型请求，压缩/网关跳至少保持 [`UPSTREAM_SLOW_HEADER_TIMEOUT`]；
/// - 未配置时沿用内置默认（压缩/网关跳/非流式 600s，流式 120s）。
fn responses_request_header_timeout(
    configured: Option<u64>,
    is_stream: bool,
    compaction: bool,
    via_gateway: bool,
    request: &Value,
) -> Option<Duration> {
    // Codex 在普通 /responses 上发内联摘要时仍带 stream=true。只让它和原生
    // 压缩共用响应头等待预算；返回内容仍按普通文字流处理，不能封装成 checkpoint。
    let summary = local_compaction::is_summary_request(request, COMPACTION_SUMMARY_INSTRUCTION);
    resolve_responses_request_header_timeout(configured, is_stream, compaction || summary, via_gateway)
}

fn image_header_timeout() -> Option<Duration> {
    let configured = SettingsStore::default()
        .load()
        .ok()
        .and_then(|settings| settings.upstream_stream_header_timeout_secs);
    resolve_image_header_timeout(configured)
}

/// launcher 已下发第一轮部分输出后，用该函数发起二段模型请求。
pub(crate) async fn send_web_search_followup_request(
    context: &WebSearchExecutionContext,
    followup_request: &Value,
    session_headers: ProxySessionHeaders<'_>,
) -> anyhow::Result<UpstreamProxyResponse> {
    let followup = match send_responses_upstream_request(
        &context.relay,
        &context.endpoint,
        followup_request,
        UpstreamWireApi::ChatCompletions,
        true,
        context.original_user_agent.as_deref(),
        context.beta_features.as_deref(),
        session_headers,
        None,
        upstream_stream_header_timeout(),
    )
    .await
    {
        Ok(response) => response,
        Err(error) => {
            crate::relay_rotation::record_relay_request_failure(&context.settings);
            return Err(error);
        }
    };
    let status_code = followup.status().as_u16();
    let content_type = followup
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    crate::relay_rotation::record_relay_request_event(
        &context.settings,
        if (200..300).contains(&status_code) {
            RotationEvent::Success
        } else {
            RotationEvent::Failure
        },
    );
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "web_search.followup_response",
        json!({
            "relayId": context.relay.id,
            "statusCode": status_code,
            "contentType": content_type,
            "stream": content_type.contains("text/event-stream")
        }),
    );
    let upstream_reasoning_included = response_includes_upstream_reasoning(&followup);
    Ok(UpstreamProxyResponse {
        web_search_context: None,
        status_code,
        is_stream: content_type.contains("text/event-stream"),
        content_type,
        wire_api: UpstreamWireApi::ChatCompletions,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        stream_prefix: Vec::new(),
        request_trace: None,
        exec_adapted: false,
        exec_outcome: None,
        websocket: None,
        upstream_reasoning_included,
        response: Some(followup),
    })
}

pub async fn open_chat_completions_proxy_request(
    body: &str,
    original_user_agent: Option<&str>,
) -> anyhow::Result<UpstreamProxyResponse> {
    let settings = SettingsStore::default().load().unwrap_or_default();
    let relay = settings.active_relay_profile();
    if relay.protocol != RelayProtocol::ChatCompletions {
        anyhow::bail!("当前中转未启用 Chat Completions 协议代理");
    }
    if relay.base_url.trim().is_empty() {
        anyhow::bail!("Chat Completions 上游 Base URL 不能为空");
    }
    if relay.api_key.trim().is_empty() && !relay.uses_no_auth() {
        anyhow::bail!("Chat Completions 上游 Key 不能为空");
    }

    let mut request_json: Value = serde_json::from_str(body)?;
    // 与 Responses 路径同规则的目录外模型映射（#1183/#1446/#1457）：
    // 这条直通路径此前对模型名零干预，后台任务的 gpt-* 原样打到上游。
    let requested_model = request_json
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    // 自动审批模型优先于目录外映射（与 Responses 路径的 upstream_request_parts 一致）。
    if let Some(auto_review_model) = auto_review_model_rewrite(&relay, &requested_model) {
        request_json["model"] = json!(auto_review_model);
    } else if let Some(replacement) = unlisted_model_replacement(&settings, &requested_model) {
        log_unlisted_model_mapping(&requested_model, &replacement);
        request_json["model"] = Value::String(replacement);
    }
    let is_stream = request_json
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let request = crate::http_client::protocol_proxy_client_for_relay(&effective_user_agent(
        &relay.user_agent,
        original_user_agent,
    ), &relay)?
    .post(chat_completions_url(&relay.base_url))
    .header(reqwest::header::CONTENT_TYPE, "application/json")
    .json(&request_json);
    let upstream = send_upstream_request_for_responses(
        with_relay_auth(request, &relay),
        is_stream,
    )
    .await?;
    let status_code = upstream.status().as_u16();
    let content_type = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();

    Ok(UpstreamProxyResponse {
        web_search_context: None,
        status_code,
        is_stream: is_stream || content_type.contains("text/event-stream"),
        content_type,
        wire_api: UpstreamWireApi::ChatCompletions,
        upstream_reasoning_included: false,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: None,
        stream_prefix: Vec::new(),
        request_trace: None,
        exec_adapted: false,
        exec_outcome: None,
        websocket: None,
        response: Some(upstream),
    })
}

/// 补齐搜索历史的工具声明，不删历史，也不为无工具的压缩请求启用搜索。
pub fn ensure_web_search_tool_for_history(request_json: &mut Value) -> bool {
    let Some(input) = request_json.get("input").and_then(Value::as_array) else {
        return false;
    };
    if !input.iter().any(|item| item["type"] == "web_search_call") {
        return false;
    }
    let is_web_search = |tool: &Value| {
        matches!(
            tool.get("type").and_then(Value::as_str),
            Some("web_search" | "web_search_preview" | "web_search_preview_2025_03_11")
        )
    };
    let mut has_additional_tools = false;
    for tool in input
        .iter()
        .filter(|item| item["type"] == "additional_tools")
        .filter_map(|item| item.get("tools").and_then(Value::as_array))
        .flatten()
    {
        has_additional_tools = true;
        if is_web_search(tool) {
            return false;
        }
    }
    let has_tools = match request_json.get("tools") {
        None | Some(Value::Null) => false,
        Some(Value::Array(tools)) => {
            if tools.iter().any(is_web_search) {
                return false;
            }
            !tools.is_empty()
        }
        _ => return false,
    } || has_additional_tools;
    let tool = json!({"type": "web_search", "external_web_access": false});
    if let Some(tools) = request_json.get_mut("tools").and_then(Value::as_array_mut) {
        tools.push(tool);
    } else {
        request_json["tools"] = json!([tool]);
    }
    if !has_tools
        && (matches!(request_json.get("tool_choice"), None | Some(Value::Null))
            || matches!(
                request_json.get("tool_choice").and_then(Value::as_str),
                Some("auto" | "none")
            ))
    {
        request_json["tool_choice"] = json!("none");
    }
    true
}

/// 请求是否完全没有声明工具（含 Responses Lite 的 `additional_tools` 输入项）。
/// 只在这类请求上自动补搜索声明，避免改变正常轮次能调用的工具集合。
fn request_declares_no_tools(body: &Value) -> bool {
    let tools_absent = match body.get("tools") {
        None | Some(Value::Null) => true,
        Some(Value::Array(tools)) => tools.is_empty(),
        _ => false,
    };
    tools_absent
        && !body
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(|item| item["type"] == "additional_tools"))
}

fn strip_reasoning_parameters(body: &mut Value) {
    if let Some(object) = body.as_object_mut() {
        for key in ["reasoning", "reasoning_effort", "thinking", "enable_thinking", "reasoning_split", "thinking_budget"] {
            object.remove(key);
        }
        if let Some(include) = object.get_mut("include").and_then(Value::as_array_mut) {
            include.retain(|entry| entry.as_str() != Some("reasoning.encrypted_content"));
        }
    }
}

/// 用户明确选择严格上游契约时才投影请求；不修改 rollout，也不验证/伪造账号密文。
fn project_strict_reasoning_history(body: &mut Value) -> anyhow::Result<()> {
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else { return Ok(()); };
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("reasoning")
            || !item.get("content").and_then(Value::as_array).is_some_and(|parts| !parts.is_empty())
            || !item.get("encrypted_content").is_some_and(|value| !value.is_null())
        { continue; }
        let raw = item.get("encrypted_content").and_then(Value::as_str).unwrap_or("");
        let decoded = base64::engine::general_purpose::URL_SAFE.decode(raw)
            .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(raw));
        let recognized_envelope = decoded.is_ok_and(|bytes| bytes.len() >= 73
            && bytes[0] == 0x80 && (bytes.len() - 57) % 16 == 0);
        if !recognized_envelope {
            anyhow::bail!("incompatible_reasoning_history: 推理同时包含明文与无法识别的加密项；请求未发出，本地历史保持原样。请使用原供应商继续，或在新会话中切换模型。");
        }
        // 仅检查信封格式；真正的认证/解密仍由选定上游完成，失败不重放或降级。
        item["content"] = json!([]);
    }
    Ok(())
}

/// Responses 托管生图工具的类型名。
const IMAGE_GENERATION_TOOL_TYPE: &str = "image_generation";

fn is_image_generation_tool(tool: &Value) -> bool {
    tool.get("type").and_then(Value::as_str) == Some(IMAGE_GENERATION_TOOL_TYPE)
}

/// 从 Responses 请求里移除托管生图工具：顶层 `tools`、以输入项形式交来的
/// `additional_tools`，以及指向它的 `tool_choice`。工具删空时连 `tool_choice` 一起去掉，
/// 免得 `required` 落在空工具表上。返回是否改动过请求。
pub fn strip_image_generation_tool(body: &mut Value) -> bool {
    let Some(object) = body.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    if let Some(Value::Array(items)) = object.get_mut("input") {
        for item in items.iter_mut() {
            if item.get("type").and_then(Value::as_str) == Some("additional_tools")
                && let Some(Value::Array(tools)) = item.get_mut("tools")
            {
                let before = tools.len();
                tools.retain(|tool| !is_image_generation_tool(tool));
                changed |= tools.len() != before;
            }
        }
    }
    let mut tools_emptied = false;
    if let Some(Value::Array(tools)) = object.get_mut("tools") {
        let before = tools.len();
        tools.retain(|tool| !is_image_generation_tool(tool));
        if tools.len() != before {
            changed = true;
            tools_emptied = tools.is_empty();
        }
    }
    if tools_emptied {
        object.remove("tools");
        object.remove("tool_choice");
        return true;
    }
    match object.get_mut("tool_choice") {
        // 指名要生图工具：工具已不在，退回默认的自动选择。
        Some(choice) if is_image_generation_tool(choice) => {
            object.remove("tool_choice");
            changed = true;
        }
        // allowed_tools 白名单里的生图工具也一并去掉。
        Some(choice) => {
            if let Some(Value::Array(allowed)) = choice.get_mut("tools") {
                let before = allowed.len();
                allowed.retain(|tool| !is_image_generation_tool(tool));
                changed |= allowed.len() != before;
            }
        }
        None => {}
    }
    changed
}

/// 清理纯消息无状态 Codex 起名请求里附带的工具声明（#3696）：
/// Codex 26.1209 的临时起名 turn（如 `model=gpt-6-luna`）不会调用任何工具，但仍会附带默认工具表
/// （含 `custom` 工具 `exec`、`additional_tools` 等）。当起名请求发往第三方上游（如 DeepSeek）时，
/// 保留这些工具不仅浪费 token，还会直接触发 HTTP 400。
///
/// 安全边界：
/// - 必须命中 [`crate::gateway::route::is_codex_title_request`]；
/// - 必须无状态（不带 `previous_response_id` / `conversation` / `conversation_id`）；
/// - `input` 只能包含普通 `message`（以及将被一并移除的 `additional_tools`），
///   若存在工具调用/返回历史（如分叉线程重新起名），保持原样交由下游兼容链路处理。
fn strip_codex_title_request_tools(body: &mut Value) -> bool {
    if !crate::gateway::route::is_codex_title_request(body) {
        return false;
    }
    let has_state_ref = ["previous_response_id", "conversation", "conversation_id"]
        .iter()
        .any(|key| {
            body.get(*key).is_some_and(|value| {
                !value.is_null() && value.as_str().is_none_or(|s| !s.trim().is_empty())
            })
        });
    if has_state_ref {
        return false;
    }
    let pure_messages_only = match body.get("input") {
        Some(Value::String(_)) => true,
        Some(Value::Array(items)) => items.iter().all(|item| {
            match item.get("type").and_then(Value::as_str) {
                Some("message") | Some("additional_tools") => true,
                None => item.get("role").is_some(),
                Some(_) => false,
            }
        }),
        _ => false,
    };
    if !pure_messages_only {
        return false;
    }
    let Some(object) = body.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    if let Some(Value::Array(items)) = object.get_mut("input") {
        let before = items.len();
        items.retain(|item| item.get("type").and_then(Value::as_str) != Some("additional_tools"));
        changed |= items.len() != before;
    }
    changed |= object.remove("tools").is_some();
    changed |= object.remove("tool_choice").is_some();
    changed |= object.remove("parallel_tool_calls").is_some();
    changed
}

/// Codex 自动审批（「替我审批」）请求使用的固定模型 slug。
const CODEX_AUTO_REVIEW_MODEL: &str = crate::aggregate_catalog::CODEX_AUTO_REVIEW_MODEL;

/// codex-auto-review 的改写目标：供应商配置了审批模型（#1446）时返回它，否则 `None`。
/// 目录外模型映射（#1183）也用它判断是否让路，两处共用同一条规则。
fn auto_review_model_rewrite<'a>(
    relay: &'a crate::settings::RelayProfile,
    model: &str,
) -> Option<&'a str> {
    let auto_review_model = relay.auto_review_model.trim();
    (!auto_review_model.is_empty() && model == CODEX_AUTO_REVIEW_MODEL)
        .then_some(auto_review_model)
}

#[cfg(test)]
async fn upstream_request_parts(
    relay: &crate::settings::RelayProfile,
    request_json: Value,
    request_path: &str,
    model_override: Option<&str>,
    preserve_compaction_trigger: bool,
    official_base: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    web_search_execution: bool,
) -> anyhow::Result<(String, Value, UpstreamWireApi, bool)> {
    let (endpoint, body, wire_api, synthetic_compaction, _) = upstream_request_parts_with_meta(
        relay,
        None,
        request_json,
        request_path,
        model_override,
        preserve_compaction_trigger,
        official_base,
        session_headers,
        web_search_execution,
    )
    .await?;
    Ok((endpoint, body, wire_api, synthetic_compaction))
}

#[allow(clippy::too_many_arguments)]
async fn upstream_request_parts_with_meta(
    relay: &crate::settings::RelayProfile,
    settings: Option<&crate::settings::BackendSettings>,
    mut request_json: Value,
    request_path: &str,
    model_override: Option<&str>,
    preserve_compaction_trigger: bool,
    official_base: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    web_search_execution: bool,
) -> anyhow::Result<(String, Value, UpstreamWireApi, bool, bool)> {
    let compact = is_responses_compact_proxy_path(request_path)
        || request_has_compaction_trigger(&request_json);
    let is_v2_compaction = compact && request_has_compaction_trigger(&request_json);
    // Chat 与 Anthropic 上游都没有原生压缩项，只能走合成摘要路径。
    // 走到这里还带着原生压缩项，说明调用方还有别的候选可切（没得切时已换成占位说明，#3106），
    // 交回这个错误让它换下一个候选。
    if relay.requires_protocol_proxy_conversion() && input_has_native_compaction(&request_json) {
        return Err(NativeCompactionUnsupported::history().into());
    }
    // 原生 v2 上游要先看到 compaction_trigger。只有确认它没有返回 compaction 项后才剥掉重试。
    if compact && !preserve_compaction_trigger {
        request_json = rewrite_request_for_compaction(strip_compaction_trigger(request_json));
        if input_has_native_compaction(&request_json) {
            return Err(NativeCompactionUnsupported::history().into());
        }
    }
    let synthetic_compaction = compact && relay.requires_protocol_proxy_conversion();
    if let Some(model) = model_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        request_json["model"] = json!(model);
    }
    // issue #1446：「替我审批」固定请求 codex-auto-review，第三方上游不认识，
    // 供应商配置了审批模型时按供应商改写；未配置保持原样转发。
    if let Some(auto_review_model) = auto_review_model_rewrite(
        relay,
        request_json.get("model").and_then(Value::as_str).unwrap_or(""),
    ) {
        request_json["model"] = json!(auto_review_model);
    }
    let request_model = request_json
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let request_is_stream = request_json
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let model = request_model.as_str();
    let effective_relay_owned = {
        let resolved = relay.protocol_for_model(model);
        if resolved != relay.protocol {
            let mut cloned = relay.clone();
            cloned.protocol = resolved;
            Some(cloned)
        } else {
            None
        }
    };
    let relay = effective_relay_owned.as_ref().unwrap_or(relay);
    // 部分 Responses 上游不认 Codex 的 input_image.detail（#2870 / #3878），收到会返回
    // 泛化的 invalid_request。供应商级开关打开后在转发前剥离（放在按模型解析协议之后，
    // 使单模型覆盖为 Responses 的场景同样生效）。
    if relay.strips_responses_image_detail() && strip_input_image_details(&mut request_json) {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "protocol_proxy.strip_responses_image_detail",
            json!({ "relayId": relay.id }),
        );
    }
    let compatibility_enabled = relay.request_compatibility_enabled();
    let reasoning_mode = if compatibility_enabled { relay.model_reasoning_parameters(model) } else { "auto" }.to_string();
    let requested_effort = request_json.pointer("/reasoning/effort").cloned();
    if reasoning_mode == "omit" { strip_reasoning_parameters(&mut request_json); }
    if relay.protocol == RelayProtocol::Responses && relay.strict_responses_reasoning && compatibility_enabled {
        project_strict_reasoning_history(&mut request_json)?;
    }
    // #228：Codex App 固定带托管生图工具，不支持生图的第三方 Responses 上游会整条拒绝；
    // 供应商打开「移除托管生图工具」时在转发前去掉。直连代理与 2.0 网关都经过这里。
    if relay.strips_image_generation_tool() && strip_image_generation_tool(&mut request_json) {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "protocol_proxy.strip_image_generation_tool",
            json!({ "relayId": relay.id }),
        );
    }
    // 拓展用 gateway.replaces 关掉 builtin:request-conversion：请求体保持 Responses 形状交给 upstream 段，
    // 由拓展转成上游协议（端点仍按供应商协议选；响应仍由 Codex++ 按上游协议转回 Responses）。
    let request_conversion =
        !crate::extension_gateway::builtin_replaced("builtin:request-conversion");
    let mut requested_context_1m = relay.protocol == RelayProtocol::AnthropicMessages
        && crate::anthropic_bridge::model_has_context_1m_marker(model);
    let mut body = match relay.protocol {
        _ if !request_conversion => request_json,
        RelayProtocol::Responses => request_json,
        RelayProtocol::ChatCompletions => responses_to_chat_completions_for_relay_with_web_search(
            request_json,
            relay,
            web_search_execution,
        )?,
        // Responses → Chat → Anthropic：第一跳复用上面同一份实现，第二跳在桥接模块里。
        // 剥掉模型名里的 `[1m]` 后通过 `requested_context_1m` 保留 1M 上下文信号，供协议层补 beta 头。
        RelayProtocol::AnthropicMessages => {
            let converted = crate::anthropic_bridge::responses_to_anthropic_messages_with_meta(
                request_json,
                &crate::anthropic_bridge::request_options(relay),
            )?;
            requested_context_1m |= converted.requested_context_1m;
            converted.body
        }
        // Responses → Gemini generateContent：模型与流式标志体现在 URL 中。
        RelayProtocol::Gemini => crate::gemini_bridge::responses_to_gemini_request(request_json)?,
    };
    if request_conversion
        && relay.protocol == RelayProtocol::ChatCompletions
        && prompt_prefix_stabilizer_enabled(relay)
    {
        stabilize_chat_prompt_prefix(&mut body);
    }
    if reasoning_mode == "omit" {
        strip_reasoning_parameters(&mut body);
    } else if request_conversion
        && reasoning_mode == "passthrough"
        && relay.protocol == RelayProtocol::ChatCompletions
    {
        strip_reasoning_parameters(&mut body);
        if let Some(effort) = requested_effort { body["reasoning_effort"] = effort; }
    }
    if relay.protocol == RelayProtocol::Responses {
        let legacy_compact_path = is_responses_compact_proxy_path(request_path);
        // 官方登录上游（chatgpt.com 后端）自 2026-10 起要求：请求回放
        // `web_search_call` 历史时必须声明 web_search 工具，否则流式返回
        // `response protection is unavailable`。Codex 对自定义 provider 走本地压缩
        // （`tools` 为空），所以官方成员的每个压缩请求都会被拒。
        // 没有声明工具或前一跳已恢复缓存工具的本地摘要都需补齐声明。
        // 后者必须已有 none 和明确摘要身份，带工具的普通轮次保持原样。
        // 拓展用 gateway.replaces 关掉 builtin:official-shaping 时不自动补，由拓展在 upstream 段整理。
        let official_auto_repair = official_base.is_some()
            && !legacy_compact_path
            && !crate::extension_gateway::builtin_replaced("builtin:official-shaping")
            && (request_declares_no_tools(&body)
                || (body.get("tool_choice").and_then(Value::as_str) == Some("none")
                    && local_compaction::is_summary_request(&body, COMPACTION_SUMMARY_INSTRUCTION)));
        let opt_in_repair = relay.web_search_history_compat_enabled() && !legacy_compact_path;
        if (opt_in_repair || official_auto_repair) && ensure_web_search_tool_for_history(&mut body)
        {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "protocol_proxy.web_search_history_compat",
                json!({
                    "action": "declare_web_search",
                    "source": if official_auto_repair { "official_login" } else { "provider_opt_in" },
                    "inputContainsWebSearchCall": true
                }),
            );
        }
        let orphan_calls = downgrade_orphan_function_calls(&mut body);
        if orphan_calls > 0 {
            // 只记录条数，不记录 call_id / 工具名之外的请求内容。
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "protocol_proxy.orphan_function_call_downgraded",
                json!({
                    "relayId": relay.id,
                    "count": orphan_calls,
                }),
            );
        }
        let callless_outputs = downgrade_callless_function_outputs(&mut body);
        if !callless_outputs.is_empty() {
            // 只记录条数与工具名，不记录 output 内容。
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "protocol_proxy.callless_function_output_downgraded",
                json!({
                    "relayId": relay.id,
                    "count": callless_outputs.len(),
                    "names": callless_outputs,
                }),
            );
        }
        // 续聊上游会校验已接收的历史，不能把后续检索的新工具并回旧 output（#3745）。
        normalize_responses_item_ids(&mut body);
    }

    // base64 图片一旦落进文本字段会把 token 估算撑到不可用，必须在 VLM 预处理前清掉。
    if guard_inline_image_data_urls(&mut body) {
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "inline_image_data_url_leak",
            json!({ "model": model, "protocol": format!("{:?}", relay.protocol) }),
        );
    }

    // Image handling (per-model): send-as-is / strip / VLM analysis
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !model.is_empty() {
        use crate::vision::ImageHandling;
        match crate::vision::image_handling_mode(&model, &relay.model_vlm) {
            ImageHandling::SendAsIs => {
                // 供应商开了大图压缩时，超过阈值的 base64 图片缩放转 JPEG，
                // 避免撑爆上游请求体上限（413）。失败/不支持时原样放行。
                if relay.image_compress == crate::settings::ImageCompression::History
                    && relay.compresses_large_images()
                    && !compact
                    && !crate::responses_websocket::active()
                    && let Some(input) = body.get_mut("input").and_then(Value::as_array_mut)
                {
                    let start = Instant::now();
                    let (count, saved) = Box::pin(crate::image_compress::compress_tool_history(input)).await;
                    if count > 0 {
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "gateway.history_images",
                            json!({"count": count, "savedBytes": saved, "elapsedMs": start.elapsed().as_millis()}),
                        );
                    }
                } else if relay.image_compress == crate::settings::ImageCompression::Standard(true)
                    && relay.compresses_large_images()
                {
                    let mut replaced = 0;
                    for key in &["messages", "input"] {
                        if let Some(arr) = body.get_mut(key).and_then(Value::as_array_mut) {
                            replaced +=
                                crate::image_compress::compress_image_data_urls(arr).await;
                        }
                    }
                    if replaced > 0 {
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "protocol_proxy.image_compressed",
                            json!({ "relayId": relay.id, "model": model, "count": replaced }),
                        );
                    }
                }
            }
            ImageHandling::Strip => {
                for key in &["messages", "input"] {
                    if let Some(arr) = body.get_mut(key).and_then(Value::as_array_mut) {
                        crate::vision::strip_images_only(arr);
                    }
                }
            }
            ImageHandling::Vlm => {
                let vlm_config = crate::vision::resolve_vlm_config_for_relay(relay, settings);

                for key in &["messages", "input"] {
                    if let Some(arr) = body.get_mut(key).and_then(Value::as_array_mut) {
                        crate::vision::strip_image_blocks_with_context(
                            arr,
                            &vlm_config,
                            &relay.model_windows,
                            &relay.context_window,
                            &model,
                            session_headers.thread_id,
                            relay.protocol == crate::settings::RelayProtocol::Responses,
                        )
                        .await?;
                    }
                }
            }
        }
    }

    let wire_api = match relay.protocol {
        RelayProtocol::Responses => UpstreamWireApi::Responses,
        RelayProtocol::ChatCompletions => UpstreamWireApi::ChatCompletions,
        RelayProtocol::AnthropicMessages => UpstreamWireApi::AnthropicMessages,
        RelayProtocol::Gemini => UpstreamWireApi::Gemini,
    };
    // 官方登录成员没有用户填写的 base_url，固定发往 chatgpt.com 后端。
    let endpoint_base = official_base
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(relay.base_url.trim());
    Ok((
        match relay.protocol {
            // v2 压缩请求走普通 /responses 端点（compaction_trigger 在 input 里）；
            // 显式 legacy compact 保留原端点。
            RelayProtocol::Responses if compact && !is_v2_compaction => {
                responses_compact_url(endpoint_base)
            }
            RelayProtocol::Responses => responses_url(endpoint_base),
            RelayProtocol::ChatCompletions => chat_completions_url(endpoint_base),
            RelayProtocol::AnthropicMessages => {
                crate::anthropic_bridge::anthropic_messages_url(endpoint_base)
            }
            RelayProtocol::Gemini => crate::gemini_bridge::gemini_generate_url(
                endpoint_base,
                &request_model,
                request_is_stream,
            ),
        },
        body,
        wire_api,
        synthetic_compaction,
        requested_context_1m,
    ))
}

/// 上游 Zstd 请求体压缩等级（#3578）：与原版 Codex 一致使用 Level 3，兼顾压缩率与低延迟。
pub(crate) const UPSTREAM_ZSTD_COMPRESSION_LEVEL: i32 = 3;

fn official_responses_endpoint(endpoint: &str) -> bool {
    endpoint.strip_prefix(crate::official_login::OFFICIAL_LOGIN_BASE_URL) == Some("/responses")
}

/// 本机内存不足：序列化请求体时申请不到内存（#3362）。不 panic / abort，
/// 由调用方映射成 503 `local_memory_pressure`（请求尚未转发，可安全重试）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalMemoryPressure {
    /// 申请失败时已经写出的字节数（只用于诊断，不含任何请求内容）。
    pub(crate) written_bytes: usize,
}

impl std::fmt::Display for LocalMemoryPressure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "本机内存不足，序列化请求体失败（已写出 {} 字节），本次请求尚未转发",
            self.written_bytes
        )
    }
}

impl std::error::Error for LocalMemoryPressure {}

pub(crate) const LOCAL_MEMORY_PRESSURE_CODE: &str = "local_memory_pressure";

/// 只用 `try_reserve` 扩容的 `Vec<u8>` 写入器：申请不到内存时返回 `OutOfMemory`，
/// 而不是像 `Vec::extend` / `serde_json::to_vec` 那样直接 abort 进程。
/// `limit` 是长度上限（生产为 `usize::MAX`，测试用它模拟申请失败）。
struct FallibleVecWriter {
    buf: Vec<u8>,
    limit: usize,
}

impl std::io::Write for FallibleVecWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let out_of_memory = || std::io::Error::from(std::io::ErrorKind::OutOfMemory);
        let needed = self
            .buf
            .len()
            .checked_add(data.len())
            .filter(|needed| *needed <= self.limit)
            .ok_or_else(out_of_memory)?;
        if needed > self.buf.capacity() {
            self.buf.try_reserve(data.len()).map_err(|_| out_of_memory())?;
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 可失败的 JSON 序列化（#3362）：`size_hint == 0` 时先用 `json_encoded_len` 算精确字节数并
/// `try_reserve_exact` 一次预留，每次写入都走 `try_reserve`，不调用可能 abort 的 `shrink_to_fit`，
/// 交给 `Bytes::from(Vec)` 时也不会连带保留翻倍扩容留下的空闲容量。
/// `size_hint` 是预估长度（未知时传 0）。
pub(crate) fn serialize_json_fallible(
    value: &Value,
    size_hint: usize,
) -> Result<Vec<u8>, LocalMemoryPressure> {
    serialize_json_fallible_with_limit(value, size_hint, usize::MAX)
}

fn serialize_json_fallible_with_limit(
    value: &Value,
    size_hint: usize,
    limit: usize,
) -> Result<Vec<u8>, LocalMemoryPressure> {
    let mut writer = FallibleVecWriter {
        buf: Vec::new(),
        limit,
    };
    let reserve = if size_hint > 0 {
        size_hint
    } else {
        usize::try_from(json_encoded_len(value))
            .map_err(|_| LocalMemoryPressure { written_bytes: 0 })?
    };
    let hint = reserve.min(limit);
    if hint > 0 && writer.buf.try_reserve_exact(hint).is_err() {
        return Err(LocalMemoryPressure { written_bytes: 0 });
    }
    // `Value` 本身总能序列化（键都是字符串、没有 NaN），失败只可能来自写入器申请不到内存。
    if serde_json::to_writer(&mut writer, value).is_err() {
        return Err(LocalMemoryPressure {
            written_bytes: writer.buf.len(),
        });
    }
    Ok(writer.buf)
}

/// 只数序列化后的字节数，不分配正文（请求日志的 `requestBodyBytes`）。
fn json_encoded_len(value: &Value) -> u64 {
    struct Counter(u64);
    impl std::io::Write for Counter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0 += data.len() as u64;
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

/// 本机内存不足、请求体都没能序列化出来：回 503 `local_memory_pressure`（与 Windows 提交内存
/// 余量不足时的拒绝同一形状），不把它算作上游失败、不切换候选。
fn local_memory_pressure_response(error: &LocalMemoryPressure) -> anyhow::Result<UpstreamProxyResponse> {
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.local_memory_pressure",
        json!({ "stage": "serialize_request", "writtenBytes": error.written_bytes }),
    );
    Ok(UpstreamProxyResponse {
        web_search_context: None,
        status_code: 503,
        content_type: "application/json".to_string(),
        is_stream: false,
        wire_api: UpstreamWireApi::Responses,
        upstream_reasoning_included: false,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: Some(
            json!({
                "error": {
                    "type": "server_error",
                    "code": LOCAL_MEMORY_PRESSURE_CODE,
                    "message": "本机内存不足，序列化请求体失败，本次请求尚未转发，请释放内存后重试。"
                }
            })
            .to_string()
            .into_bytes(),
        ),
        stream_prefix: Vec::new(),
        request_trace: None,
        exec_adapted: false,
        exec_outcome: None,
        websocket: None,
        response: None,
    })
}

/// 错误链里是否有 [`LocalMemoryPressure`]（带 context 包装时同样认得出）。
fn local_memory_pressure_of(error: &anyhow::Error) -> Option<LocalMemoryPressure> {
    error.downcast_ref::<LocalMemoryPressure>().copied()
}

/// 把 JSON 请求体挂到上游 HTTP 请求上；按供应商开关决定是否做 Zstd 无损压缩（#3578）。
/// 返回 `(builder, did_compress)`；仅当实际发出了 `Content-Encoding: zstd` 时第二项为 true。
///
/// 不可失败的旧签名（网关原生转发在用）：申请不到内存时退回 reqwest 自带的序列化，行为与改动前一致。
/// 协议代理自己的发送链用 [`try_attach_upstream_json_body`]，申请不到内存时回 503。
pub(crate) fn attach_upstream_json_body(
    builder: reqwest::RequestBuilder,
    upstream_body: &Value,
    use_zstd: bool,
    relay_name: &str,
    endpoint: &str,
) -> (reqwest::RequestBuilder, bool) {
    match serialize_json_fallible(upstream_body, 0) {
        Ok(raw) => attach_serialized_json_body(builder, raw, use_zstd, relay_name, endpoint),
        Err(_) => (builder.json(upstream_body), false),
    }
}

/// 同 [`attach_upstream_json_body`]，但序列化申请不到内存时返回 [`LocalMemoryPressure`]。
pub(crate) fn try_attach_upstream_json_body(
    builder: reqwest::RequestBuilder,
    upstream_body: &Value,
    use_zstd: bool,
    relay_name: &str,
    endpoint: &str,
) -> Result<(reqwest::RequestBuilder, bool), LocalMemoryPressure> {
    let raw = serialize_json_fallible(upstream_body, 0)?;
    Ok(attach_serialized_json_body(builder, raw, use_zstd, relay_name, endpoint))
}

/// 与 `RequestBuilder::json` 一致：已有 Content-Type（如用户自定义头）时不覆盖，没有才补 application/json。
fn attach_plain_json_bytes(builder: reqwest::RequestBuilder, raw: Vec<u8>) -> reqwest::RequestBuilder {
    let has_content_type = builder
        .try_clone()
        .and_then(|probe| probe.build().ok())
        .is_some_and(|request| request.headers().contains_key(reqwest::header::CONTENT_TYPE));
    let builder = if has_content_type {
        builder
    } else {
        builder.header(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        )
    };
    builder.body(raw)
}

fn attach_serialized_json_body(
    builder: reqwest::RequestBuilder,
    raw: Vec<u8>,
    use_zstd: bool,
    relay_name: &str,
    endpoint: &str,
) -> (reqwest::RequestBuilder, bool) {
    if !use_zstd || is_local_protocol_proxy_base_url(endpoint) {
        return (attach_plain_json_bytes(builder, raw), false);
    }
    // .body() 不会像 .json() 那样补类型。用 headers 替换已有值，避免重复的
    // Content-Type 被合并成 "application/json, application/json" 后遭上游拒绝。
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    // 官方 Responses 的长历史才自动压缩；第三方仍按用户开关处理。
    if official_responses_endpoint(endpoint) && raw.len() < 512 * 1024 {
        return (builder.headers(headers).body(raw), false);
    }
    let Ok(compressed) = zstd::stream::encode_all(
        std::io::Cursor::new(&raw),
        UPSTREAM_ZSTD_COMPRESSION_LEVEL,
    ) else {
        return (attach_plain_json_bytes(builder, raw), false);
    };
    let raw_bytes = raw.len();
    drop(raw);
    let compressed_bytes = compressed.len();
    let ratio_percent = if raw_bytes > 0 {
        ((compressed_bytes as f64 / raw_bytes as f64) * 1000.0).round() / 10.0
    } else {
        100.0
    };
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "protocol_proxy.zstd_compressed",
        json!({
            "relayName": crate::gateway::accounts::mask_account_name(relay_name),
            "rawBytes": raw_bytes,
            "compressedBytes": compressed_bytes,
            "ratioPercent": ratio_percent,
            "level": UPSTREAM_ZSTD_COMPRESSION_LEVEL,
        }),
    );
    headers.insert(
        reqwest::header::CONTENT_ENCODING,
        reqwest::header::HeaderValue::from_static("zstd"),
    );
    (builder.headers(headers).body(compressed), true)
}

pub(crate) async fn execute_web_search_round(
    live_request_id: Option<&str>,
    mut upstream: UpstreamProxyResponse,
    relay: crate::settings::RelayProfile,
    endpoint: String,
    chat_request: Value,
    original_request: &Value,
    settings: &crate::settings::BackendSettings,
    original_user_agent: Option<&str>,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    search_endpoint: Option<&str>,
) -> anyhow::Result<UpstreamProxyResponse> {
    let wait = crate::launcher::UpstreamWait::new(live_request_id, settings);
    let first_content_type = upstream.content_type.clone();
    let first_is_stream = upstream.is_stream;
    let first_body = if let Some(body) = upstream.buffered_body.take() {
        body
    } else {
        match upstream.take_response() {
            Ok(mut response) => {
                match read_limited_body_with_wait(
                    &mut response,
                    MAX_NATIVE_COMPACTION_PROBE_BODY_BYTES,
                    Some(wait),
                )
                .await?
                {
                    Ok(body) => body,
                    Err(error) => {
                        return Ok(web_search_failure_response(
                            original_request,
                            error.to_string(),
                        ));
                    }
                }
            }
            Err(error) => {
                return Ok(web_search_failure_response(
                    original_request,
                    error.to_string(),
                ));
            }
        }
    };
    drop(upstream);

    let first_response =
        match crate::web_search::parse_chat_response(&first_body, &first_content_type) {
            Ok(response) => response,
            Err(error) => {
                return Ok(web_search_failure_response(
                    original_request,
                    error.to_string(),
                ));
            }
        };
    let (search_calls, has_client_tool) =
        match first_response.web_search_calls_with_client_tools() {
            Ok(calls) => calls,
            Err(error) => {
                return Ok(web_search_failure_response(
                    original_request,
                    error.to_string(),
                ));
            }
        };
    if search_calls.is_empty() {
        if let Some(usage) = first_response.usage.as_ref() {
            crate::context_usage::record_usage(
                session_headers.thread_id,
                &first_response.model,
                usage,
            );
        }
        return converted_chat_response(
            &first_body,
            &first_content_type,
            first_is_stream,
            original_request,
        );
    }

    return Box::pin(non_stream_web_search_orchestration(
        wait,
        first_response,
        search_calls,
        has_client_tool,
        relay,
        endpoint,
        chat_request,
        original_request,
        settings,
        original_user_agent,
        beta_features,
        session_headers,
        search_endpoint,
    ))
    .await;
}

async fn non_stream_web_search_orchestration(
    wait: crate::launcher::UpstreamWait<'_>,
    mut current_response: crate::web_search::ParsedChatResponse,
    mut current_search_calls: Vec<crate::web_search::WebSearchToolCall>,
    mut current_has_client_tool: bool,
    relay: crate::settings::RelayProfile,
    endpoint: String,
    mut current_chat_request: Value,
    original_request: &Value,
    settings: &crate::settings::BackendSettings,
    original_user_agent: Option<&str>,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    search_endpoint: Option<&str>,
) -> anyhow::Result<UpstreamProxyResponse> {
    let max_rounds = usize::from(settings.web_search.max_rounds);
    let mut search_round = 1usize;
    let mut accumulated_search_outputs = Vec::new();
    let mut prior_output_items = Vec::new();

    loop {
        let search_outputs = match wait.run(crate::web_search::execute_web_search_calls_at(
            &settings.web_search,
            &current_search_calls,
            search_endpoint,
        ))
        .await?
        {
            Ok(outputs) => outputs,
            Err(error) => {
                let message = error.to_string();
                let failed_outputs =
                    failed_non_stream_web_search_outputs(&current_search_calls, &message);
                prior_output_items.extend(web_search_round_output_items(
                    &current_response,
                    original_request,
                    "failed",
                    Some(json!({
                        "code": "web_search_provider_failed",
                        "message": message
                    })),
                )?);
                if current_has_client_tool {
                    if let Some(usage) = current_response.usage.as_ref() {
                        crate::context_usage::record_usage(
                            session_headers.thread_id,
                            &current_response.model,
                            usage,
                        );
                    }
                    return non_stream_web_search_response(
                        original_request,
                        prior_output_items,
                        None,
                        &accumulated_search_outputs,
                        &current_response.model,
                        &current_response.id,
                    );
                }
                let summary = Box::pin(send_non_stream_web_search_summary(
                    wait,
                    &relay,
                    &endpoint,
                    &current_chat_request,
                    &current_response,
                    &failed_outputs,
                    settings,
                    crate::web_search::WebSearchFollowupNotice::ProviderFailed {
                        search_round,
                        reason: message,
                    },
                    original_user_agent,
                    beta_features,
                    session_headers,
                ))
                .await?;
                return non_stream_web_search_response(
                    original_request,
                    prior_output_items,
                    summary.as_ref(),
                    &accumulated_search_outputs,
                    &current_response.model,
                    &current_response.id,
                );
            }
        };

        prior_output_items.extend(web_search_round_output_items(
            &current_response,
            original_request,
            "completed",
            None,
        )?);
        accumulated_search_outputs.extend(search_outputs.iter().cloned());

        if current_has_client_tool {
            if let Some(usage) = current_response.usage.as_ref() {
                crate::context_usage::record_usage(
                    session_headers.thread_id,
                    &current_response.model,
                    usage,
                );
            }
            return non_stream_web_search_response(
                original_request,
                prior_output_items,
                None,
                &accumulated_search_outputs,
                &current_response.model,
                &current_response.id,
            );
        }

        let retain_web_search_tool = search_round < max_rounds;
        let followup_notice = if retain_web_search_tool {
            crate::web_search::WebSearchFollowupNotice::RoundsLeft {
                completed_rounds: search_round,
                max_rounds,
            }
        } else {
            crate::web_search::WebSearchFollowupNotice::Exhausted {
                completed_rounds: search_round,
                max_rounds,
            }
        };
        let followup_request = match crate::web_search::build_web_search_followup_request_with_web_search_tool(
                &current_chat_request,
                &current_response,
                &search_outputs,
                retain_web_search_tool,
                Some(followup_notice),
            ) {
                Ok(request) => request,
                Err(error) => {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "web_search.non_stream_fallback",
                        serde_json::json!({
                            "stage": "build_followup",
                            "searchRound": search_round,
                            "maxRounds": max_rounds,
                            "message": error.to_string()
                        }),
                    );
                    return non_stream_web_search_response(
                        original_request,
                        prior_output_items,
                        None,
                        &accumulated_search_outputs,
                        &current_response.model,
                        &current_response.id,
                    );
                }
            };
        if let Some(messages) = followup_request.get("messages").and_then(Value::as_array) {
            crate::context_usage::remember_request_boundary(
                session_headers.thread_id,
                followup_request
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                messages,
            );
        }

        let followup = match wait.run(Box::pin(send_responses_upstream_request(
            &relay,
            &endpoint,
            &followup_request,
            UpstreamWireApi::ChatCompletions,
            true,
            original_user_agent,
            beta_features,
            session_headers,
            None,
            upstream_stream_header_timeout(),
        )))
        .await?
        {
            Ok(response) => response,
            Err(error) => {
                crate::relay_rotation::record_relay_request_failure(settings);
                let error_kind = if error_chain(&error).contains("未返回响应头") {
                    "header_timeout"
                } else {
                    "network"
                };
                let reason = format!("上游传输失败：{error_kind}");
                let summary = Box::pin(send_non_stream_web_search_summary(
                    wait,
                    &relay,
                    &endpoint,
                    &current_chat_request,
                    &current_response,
                    &search_outputs,
                    settings,
                    crate::web_search::WebSearchFollowupNotice::UpstreamFailed {
                        reason,
                    },
                    original_user_agent,
                    beta_features,
                    session_headers,
                ))
                .await?;
                return non_stream_web_search_response(
                    original_request,
                    prior_output_items,
                    summary.as_ref(),
                    &accumulated_search_outputs,
                    &current_response.model,
                    &current_response.id,
                );
            }
        };
        let status_code = followup.status().as_u16();
        let content_type = followup
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        crate::relay_rotation::record_relay_request_event(
            settings,
            if (200..300).contains(&status_code) {
                RotationEvent::Success
            } else {
                RotationEvent::Failure
            },
        );
        if !(200..300).contains(&status_code) {
            let upstream_message = format!("HTTP {status_code}");
            let summary = Box::pin(send_non_stream_web_search_summary(
                wait,
                &relay,
                &endpoint,
                &current_chat_request,
                &current_response,
                &search_outputs,
                settings,
                crate::web_search::WebSearchFollowupNotice::UpstreamFailed {
                    reason: format!("status {status_code}: {upstream_message}"),
                },
                original_user_agent,
                beta_features,
                session_headers,
            ))
            .await?;
            return non_stream_web_search_response(
                original_request,
                prior_output_items,
                summary.as_ref(),
                &accumulated_search_outputs,
                &current_response.model,
                &current_response.id,
            );
        }

        let mut response = followup;
        let followup_body = match read_limited_body_with_wait(
            &mut response,
            MAX_NATIVE_COMPACTION_PROBE_BODY_BYTES,
            Some(wait),
        )
        .await?
        {
            Ok(body) => body,
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "web_search.non_stream_fallback",
                    serde_json::json!({
                        "stage": "read_followup",
                        "searchRound": search_round,
                        "maxRounds": max_rounds,
                        "message": error.to_string()
                    }),
                );
                return non_stream_web_search_response(
                    original_request,
                    prior_output_items,
                    None,
                    &accumulated_search_outputs,
                    &current_response.model,
                    &current_response.id,
                );
            }
        };
        let parsed = match crate::web_search::parse_chat_response(&followup_body, &content_type)
        {
            Ok(parsed) => parsed,
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "web_search.non_stream_fallback",
                    serde_json::json!({
                        "stage": "parse_followup",
                        "searchRound": search_round,
                        "maxRounds": max_rounds,
                        "message": error.to_string()
                    }),
                );
                return non_stream_web_search_response(
                    original_request,
                    prior_output_items,
                    None,
                    &accumulated_search_outputs,
                    &current_response.model,
                    &current_response.id,
                );
            }
        };
        if let Some(usage) = parsed.usage.as_ref() {
            crate::context_usage::record_usage(session_headers.thread_id, &parsed.model, usage);
        }

        let (next_search_calls, next_has_client_tool) =
            match parsed.web_search_calls_with_client_tools() {
                Ok(calls) => calls,
                Err(error) => {
                    let _ = crate::diagnostic_log::append_diagnostic_log(
                        "web_search.non_stream_fallback",
                        serde_json::json!({
                            "stage": "parse_followup_calls",
                            "searchRound": search_round,
                            "maxRounds": max_rounds,
                            "message": error.to_string()
                        }),
                    );
                    return non_stream_web_search_response(
                        original_request,
                        prior_output_items,
                        None,
                        &accumulated_search_outputs,
                        &current_response.model,
                        &current_response.id,
                    );
                }
            };

        if next_search_calls.is_empty() {
            return non_stream_web_search_response(
                original_request,
                prior_output_items,
                Some(&parsed),
                &accumulated_search_outputs,
                &parsed.model,
                &parsed.id,
            );
        }

        if !retain_web_search_tool {
            let message =
                format!("本次用户请求内 web_search 已达上限（{max_rounds}/{max_rounds}），该次调用未执行。");
            let failed_outputs =
                failed_non_stream_web_search_outputs(&next_search_calls, &message);
            prior_output_items.extend(web_search_round_output_items(
                &parsed,
                original_request,
                "failed",
                Some(json!({
                    "code": "web_search_round_limit",
                    "message": message
                })),
            )?);
            let summary = Box::pin(send_non_stream_web_search_summary(
                wait,
                &relay,
                &endpoint,
                &followup_request,
                &parsed,
                &failed_outputs,
                settings,
                crate::web_search::WebSearchFollowupNotice::Exhausted {
                    completed_rounds: search_round,
                    max_rounds,
                },
                original_user_agent,
                beta_features,
                session_headers,
            ))
            .await?;
            return non_stream_web_search_response(
                original_request,
                prior_output_items,
                summary.as_ref(),
                &accumulated_search_outputs,
                &parsed.model,
                &parsed.id,
            );
        }

        if let Some(messages) = followup_request.get("messages") {
            current_chat_request["messages"] = messages.clone();
        }
        current_response = parsed;
        current_search_calls = next_search_calls;
        current_has_client_tool = next_has_client_tool;
        search_round += 1;
    }
}

fn failed_non_stream_web_search_outputs(
    calls: &[crate::web_search::WebSearchToolCall],
    message: &str,
) -> Vec<crate::web_search::WebSearchToolOutput> {
    calls
        .iter()
        .map(|call| {
            let mut content = String::new();
            for query in &call.queries {
                if !content.is_empty() {
                    content.push_str("\n\n");
                }
                content.push_str(&format!(
                    "Web search failed for query: {query}\nError: {message}"
                ));
            }
            if content.is_empty() {
                content.push_str(&format!("Web search failed.\nError: {message}"));
            }
            crate::web_search::WebSearchToolOutput {
                call_id: call.call_id.clone(),
                queries: call.queries.clone(),
                content: content.clone(),
                summary: content,
            }
        })
        .collect()
}

fn web_search_round_output_items(
    parsed: &crate::web_search::ParsedChatResponse,
    original_request: &Value,
    search_status: &str,
    error: Option<Value>,
) -> anyhow::Result<Vec<Value>> {
    let response = chat_completion_to_response_with_web_search_request(
        chat_json_from_parsed(parsed),
        original_request,
    )?;
    let mut output = response
        .get("output")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for item in &mut output {
        if item.get("type").and_then(Value::as_str) != Some("web_search_call") {
            continue;
        }
        item["status"] = json!(search_status);
        if let Some(error) = &error {
            item["error"] = error.clone();
        }
    }
    Ok(output)
}

async fn send_non_stream_web_search_summary(
    wait: crate::launcher::UpstreamWait<'_>,
    relay: &crate::settings::RelayProfile,
    endpoint: &str,
    chat_request: &Value,
    parsed: &crate::web_search::ParsedChatResponse,
    outputs: &[crate::web_search::WebSearchToolOutput],
    settings: &crate::settings::BackendSettings,
    notice: crate::web_search::WebSearchFollowupNotice,
    original_user_agent: Option<&str>,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
) -> anyhow::Result<Option<crate::web_search::ParsedChatResponse>> {
    let summary_request =
        match crate::web_search::build_web_search_followup_request_with_web_search_tool(
            chat_request,
            parsed,
            outputs,
            false,
            Some(notice),
        ) {
            Ok(request) => request,
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "web_search.non_stream_summary_fallback",
                    serde_json::json!({
                        "stage": "build_summary",
                        "message": error.to_string()
                    }),
                );
                return Ok(None);
            }
        };
    if let Some(messages) = summary_request.get("messages").and_then(Value::as_array) {
        crate::context_usage::remember_request_boundary(
            session_headers.thread_id,
            summary_request
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(""),
            messages,
        );
    }

    let mut response = match wait.run(send_responses_upstream_request(
        relay,
        endpoint,
        &summary_request,
        UpstreamWireApi::ChatCompletions,
        true,
        original_user_agent,
        beta_features,
        session_headers,
        None,
        upstream_stream_header_timeout(),
    ))
    .await?
    {
        Ok(response) => response,
        Err(error) => {
            crate::relay_rotation::record_relay_request_failure(settings);
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "web_search.non_stream_summary_fallback",
                serde_json::json!({
                    "stage": "send_summary",
                    "message": error.to_string()
                }),
            );
            return Ok(None);
        }
    };
    let status_code = response.status().as_u16();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let response_is_success = (200..300).contains(&status_code);
    crate::relay_rotation::record_relay_request_event(
        settings,
        if response_is_success {
            RotationEvent::Success
        } else {
            RotationEvent::Failure
        },
    );
    if !response_is_success {
        let message = format!("上游返回 HTTP {status_code}");
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "web_search.non_stream_summary_fallback",
            serde_json::json!({
                "stage": "send_summary",
                "statusCode": status_code,
                "message": message
            }),
        );
        return Ok(None);
    }

    let body = match read_limited_body_with_wait(
        &mut response,
        MAX_NATIVE_COMPACTION_PROBE_BODY_BYTES,
        Some(wait),
    )
    .await?
    {
        Ok(body) => body,
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "web_search.non_stream_summary_fallback",
                serde_json::json!({
                    "stage": "read_summary",
                    "message": error.to_string()
                }),
            );
            return Ok(None);
        }
    };
    let summary = match crate::web_search::parse_chat_response(&body, &content_type) {
        Ok(summary) => summary,
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "web_search.non_stream_summary_fallback",
                serde_json::json!({
                    "stage": "parse_summary",
                    "message": error.to_string()
                }),
            );
            return Ok(None);
        }
    };
    let (search_calls, has_client_tool) = match summary.web_search_calls_with_client_tools() {
        Ok(calls) => calls,
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "web_search.non_stream_summary_fallback",
                serde_json::json!({
                    "stage": "parse_summary_calls",
                    "message": error.to_string()
                }),
            );
            return Ok(None);
        }
    };
    let has_text = summary
        .message
        .get("content")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty());
    if summary.finish_reason.is_none()
        || !search_calls.is_empty()
        || (!has_text && !has_client_tool)
    {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "web_search.non_stream_summary_fallback",
            serde_json::json!({
                "stage": "invalid_summary",
                "finishReason": summary.finish_reason,
                "searchCallCount": search_calls.len()
            }),
        );
        return Ok(None);
    }
    if let Some(usage) = summary.usage.as_ref() {
        crate::context_usage::record_usage(session_headers.thread_id, &summary.model, usage);
    }
    Ok(Some(summary))
}

fn non_stream_web_search_response(
    original_request: &Value,
    prior_output_items: Vec<Value>,
    summary: Option<&crate::web_search::ParsedChatResponse>,
    accumulated_search_outputs: &[crate::web_search::WebSearchToolOutput],
    fallback_model: &str,
    fallback_response_id: &str,
) -> anyhow::Result<UpstreamProxyResponse> {
    let mut response = match summary {
        Some(summary) => chat_completion_to_response_with_request(
            chat_json_from_parsed(summary),
            original_request,
        )?,
        None => json!({
            "id": response_id_from_chat_id(Some(fallback_response_id)),
            "object": "response",
            "created_at": 0,
            "status": "completed",
            "model": fallback_model,
            "output": [],
            "usage": chat_usage_to_responses_usage(None)
        }),
    };
    let mut output = prior_output_items;
    if let Some(summary_output) = response.get("output").and_then(Value::as_array) {
        output.extend(summary_output.iter().cloned());
    }
    if !accumulated_search_outputs.is_empty() {
        output.push(web_search_results_response_item(
            &response,
            accumulated_search_outputs,
        ));
    }
    response["output"] = json!(output);
    if let Some(response_object) = response.as_object_mut() {
        response_object.remove("error");
    }
    copy_response_request_fields(&mut response, Some(original_request));

    let target_stream = request_wants_stream(original_request);
    if target_stream {
        return Ok(UpstreamProxyResponse {
            web_search_context: None,
            stream_prefix: Vec::new(),
            request_trace: None,
            exec_adapted: false,
            exec_outcome: None,
            status_code: 200,
            is_stream: true,
            content_type: "text/event-stream; charset=utf-8".to_string(),
            wire_api: UpstreamWireApi::Responses,
            upstream_reasoning_included: false,
            compaction: false,
            native_compaction_passthrough: false,
            buffered_body: Some(responses_json_as_sse(&response)),
            websocket: None,
            response: None,
        });
    }
    Ok(UpstreamProxyResponse {
        web_search_context: None,
        stream_prefix: Vec::new(),
        request_trace: None,
        exec_adapted: false,
        exec_outcome: None,
        status_code: 200,
        is_stream: false,
        content_type: "application/json; charset=utf-8".to_string(),
        wire_api: UpstreamWireApi::Responses,
        upstream_reasoning_included: false,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: Some(serde_json::to_vec(&response)?),
        websocket: None,
        response: None,
    })
}

fn converted_chat_response(
    body: &[u8],
    content_type: &str,
    is_stream: bool,
    original_request: &Value,
) -> anyhow::Result<UpstreamProxyResponse> {
    let target_stream = request_wants_stream(original_request);
    if is_stream && target_stream {
        let text = String::from_utf8_lossy(body);
        return Ok(UpstreamProxyResponse {
            web_search_context: None,
            status_code: 200,
            content_type: "text/event-stream; charset=utf-8".to_string(),
            is_stream: true,
            wire_api: UpstreamWireApi::Responses,
            upstream_reasoning_included: false,
            compaction: false,
            native_compaction_passthrough: false,
            buffered_body: Some(
                chat_sse_to_responses_sse_with_request(&text, original_request).into_bytes(),
            ),
            stream_prefix: Vec::new(),
            request_trace: None,
            exec_adapted: false,
            exec_outcome: None,
            websocket: None,
            response: None,
        });
    }

    let parsed = crate::web_search::parse_chat_response(body, content_type)?;
    let response_json = chat_completion_to_response_with_request(
        chat_json_from_parsed(&parsed),
        original_request,
    )?;
    if target_stream {
        Ok(UpstreamProxyResponse {
            web_search_context: None,
            status_code: 200,
            content_type: "text/event-stream; charset=utf-8".to_string(),
            is_stream: true,
            wire_api: UpstreamWireApi::Responses,
            upstream_reasoning_included: false,
            compaction: false,
            native_compaction_passthrough: false,
            buffered_body: Some(responses_json_as_sse(&response_json)),
            stream_prefix: Vec::new(),
            request_trace: None,
            exec_adapted: false,
            exec_outcome: None,
            websocket: None,
            response: None,
        })
    } else {
        Ok(UpstreamProxyResponse {
            web_search_context: None,
            status_code: 200,
            content_type: "application/json; charset=utf-8".to_string(),
            is_stream: false,
            wire_api: UpstreamWireApi::Responses,
            upstream_reasoning_included: false,
            compaction: false,
            native_compaction_passthrough: false,
            buffered_body: Some(serde_json::to_vec(&response_json)?),
            stream_prefix: Vec::new(),
            request_trace: None,
            exec_adapted: false,
            exec_outcome: None,
            websocket: None,
            response: None,
        })
    }
}

fn request_wants_stream(request: &Value) -> bool {
    request
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn web_search_results_response_item(
    response: &Value,
    outputs: &[crate::web_search::WebSearchToolOutput],
) -> Value {
    let response_id = response.get("id").and_then(Value::as_str).unwrap_or("");
    // 历史回填只用紧凑摘要，并放进 reasoning item：
    // 主时间线不新增 assistant 正文，但下一轮重放时会转换成 reasoning_content。
    // 完整正文仅存在于当轮 followup 的 tool 输出中。
    let text = outputs
        .iter()
        .map(|output| output.summary.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let item_id = format!(
        "rs_{}_web_search_results",
        response_id_body(response_id)
    );
    json!({
        "id": item_id,
        "type": "reasoning",
        "reasoning_content": text,
        "summary": [{ "type": "summary_text", "text": text }]
    })
}

fn chat_json_from_parsed(parsed: &crate::web_search::ParsedChatResponse) -> Value {
    json!({
        "id": parsed.id,
        "model": parsed.model,
        "choices": [{
            "finish_reason": parsed.finish_reason,
            "message": parsed.message
        }],
        "usage": parsed.usage
    })
}

fn responses_json_as_sse(response: &Value) -> Vec<u8> {
    let mut output = String::new();
    push_sse(
        &mut output,
        "response.completed",
        json!({ "type": "response.completed", "response": response }),
    );
    output.push_str("data: [DONE]\n\n");
    output.into_bytes()
}

fn web_search_failure_response(
    original_request: &Value,
    message: String,
) -> UpstreamProxyResponse {
    let mut response = json!({
        "id": "resp_web_search_failed",
        "object": "response",
        "created_at": SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_secs())
            .unwrap_or(0),
        "status": "failed",
        "model": original_request
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(""),
        "output": [],
        "usage": default_responses_usage(),
        "error": {
            "type": "web_search_failed",
            "message": message
        }
    });
    copy_response_request_fields(&mut response, Some(original_request));
    let target_stream = request_wants_stream(original_request);
    let (content_type, body) = if target_stream {
        let mut output = String::new();
        push_sse(
            &mut output,
            "response.failed",
            json!({ "type": "response.failed", "response": response }),
        );
        (
            "text/event-stream; charset=utf-8".to_string(),
            output.into_bytes(),
        )
    } else {
        (
            "application/json; charset=utf-8".to_string(),
            serde_json::to_vec(&response).unwrap_or_default(),
        )
    };
    UpstreamProxyResponse {
        web_search_context: None,
        status_code: 200,
        is_stream: target_stream,
        content_type,
        wire_api: UpstreamWireApi::Responses,
        upstream_reasoning_included: false,
        compaction: false,
        native_compaction_passthrough: false,
        buffered_body: Some(body),
        stream_prefix: Vec::new(),
        request_trace: None,
        exec_adapted: false,
        exec_outcome: None,
        websocket: None,
        response: None,
    }
}

/// 上游对 `Content-Encoding: zstd` 的负向能力记忆：relay.id -> 记录时刻。
/// TTL 内不再先发一次必然失败的压缩请求；供应商配置变化（如改 Base URL/关开关）靠 TTL 过期自然失效。
fn zstd_unsupported_relays() -> &'static Mutex<BTreeMap<String, Instant>> {
    static RELAYS: OnceLock<Mutex<BTreeMap<String, Instant>>> = OnceLock::new();
    RELAYS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

const ZSTD_UNSUPPORTED_TTL: Duration = Duration::from_secs(10 * 60);
/// 400 invalid_json 判定允许读取的错误正文上限，防止超大响应拖慢回退。
const ZSTD_400_PROBE_LIMIT: usize = 64 * 1024;

fn zstd_recently_unsupported(relay_id: &str) -> bool {
    let mut map = zstd_unsupported_relays().lock().expect("zstd relay cache poisoned");
    map.retain(|_, at| at.elapsed() < ZSTD_UNSUPPORTED_TTL);
    map.contains_key(relay_id)
}

fn remember_zstd_unsupported(relay_id: &str) {
    zstd_unsupported_relays()
        .lock()
        .expect("zstd relay cache poisoned")
        .insert(relay_id.to_string(), Instant::now());
}

/// 上游把 zstd 二进制正文当 JSON 解析失败时的结构化错误正文特征：
/// `error.code`/`error.type`/`error.message`（或顶层同名字段）为 `invalid_json`，
/// 或明确写 request body must be valid JSON。普通参数校验 400 不匹配。
fn upstream_rejects_compressed_body_json(body: &[u8]) -> bool {
    if body.len() > ZSTD_400_PROBE_LIMIT {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let error = value.get("error").unwrap_or(&value);
    let fields = [
        error.get("code").and_then(|v| v.as_str()).unwrap_or(""),
        error.get("type").and_then(|v| v.as_str()).unwrap_or(""),
        error.get("message").and_then(|v| v.as_str()).unwrap_or(""),
    ];
    fields.iter().any(|text| {
        let lower = text.to_ascii_lowercase();
        lower.contains("invalid_json") || lower.contains("valid json")
    })
}

/// 413 缩小重发记进请求日志的重试原因 / 尝试详情（#3879）。
pub(crate) const PAYLOAD_TOO_LARGE_SHRINK_REASON: &str = "payload_too_large_shrink";

/// 请求体里的内联 base64 图片概况（只有数字，不含任何内容）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct InlineImageStats {
    pub(crate) inline_image_count: u32,
    pub(crate) inline_image_bytes: u64,
}

/// 是否为整串的 base64 图片 data URL（`data:image/<fmt>;base64,...`）。
fn is_inline_image_data_url(text: &str) -> bool {
    text.starts_with(IMAGE_DATA_URL_PREFIX)
        && text
            .get(..text.len().min(64))
            .is_some_and(|head| head.contains(";base64,"))
}

/// 轻量统计请求体里的内联图片张数与 data URL 总字节数（#3879）。只遍历、不分配。
pub(crate) fn inspect_inline_images(value: &Value) -> InlineImageStats {
    fn walk(value: &Value, stats: &mut InlineImageStats) {
        match value {
            Value::String(text) if is_inline_image_data_url(text) => {
                stats.inline_image_count = stats.inline_image_count.saturating_add(1);
                stats.inline_image_bytes = stats.inline_image_bytes.saturating_add(text.len() as u64);
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, stats)),
            Value::Object(map) => map.values().for_each(|item| walk(item, stats)),
            _ => {}
        }
    }
    let mut stats = InlineImageStats::default();
    walk(value, &mut stats);
    stats
}

/// 413 缩小重发时才压的图片下限：再小的图重新编码也省不了几个字节。
const PAYLOAD_SHRINK_MIN_IMAGE_BYTES: usize = 8 * 1024;
/// 413 缩小重发时整份请求体图片压缩的最长等待；超时按「没缩小」处理，交回原 413。
const PAYLOAD_SHRINK_TIMEOUT: Duration = Duration::from_secs(60);
/// 读 413 原始错误体的上限（nginx / openresty 的错误页只有几百字节）。
const PAYLOAD_TOO_LARGE_BODY_LIMIT: usize = 64 * 1024;

/// 上游回 413 时把请求体里的内联 base64 图片（png / jpeg）缩放转 JPEG（#3879）。
///
/// 与供应商「大图压缩」不同：不看 4 MiB 历史阈值，任何位置的图片 data URL 都处理；
/// 只替换整串是图片 data URL 的字符串，其余字段一律不碰。输出只取决于输入（JPEG 编码确定），
/// 同一张图每次结果逐字节一致。只在结果更短时替换。返回 `(替换张数, 省下的字节数)`。
/// CPU 密集，调用方应放进 `spawn_blocking`。
pub(crate) fn shrink_for_payload_limit(body: &mut Value) -> (usize, u64) {
    fn walk(value: &mut Value, replaced: &mut usize, saved: &mut u64) {
        match value {
            Value::String(text) => {
                if text.len() < PAYLOAD_SHRINK_MIN_IMAGE_BYTES || !is_inline_image_data_url(text) {
                    return;
                }
                if let Some(compressed) = crate::image_compress::compress_data_url(text)
                    && compressed.len() < text.len()
                {
                    *saved += (text.len() - compressed.len()) as u64;
                    *replaced += 1;
                    *text = compressed;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| walk(item, replaced, saved)),
            Value::Object(map) => map.values_mut().for_each(|item| walk(item, replaced, saved)),
            _ => {}
        }
    }
    let mut replaced = 0;
    let mut saved = 0;
    walk(body, &mut replaced, &mut saved);
    (replaced, saved)
}

/// 把这次实际发往上游的请求体大小与内联图片概况写进请求轨迹（只记数字）。
fn record_request_payload_stats(
    trace: &mut crate::request_log::RequestTrace,
    body: &Value,
    live_request_id: Option<&str>,
) {
    let stats = inspect_inline_images(body);
    trace.request_body_bytes = Some(json_encoded_len(body));
    trace.inline_image_count = (stats.inline_image_count > 0).then_some(stats.inline_image_count);
    trace.inline_image_bytes = (stats.inline_image_count > 0).then_some(stats.inline_image_bytes);
    if let Some(id) = live_request_id {
        crate::request_log::update_running_payload_stats(id, trace);
    }
}

/// 413 自动缩小重发只对第三方中转生效：官方 ChatGPT 端点、本机网关 / 本机代理这一跳不做（#3879）。
fn payload_shrink_eligible(
    relay: &crate::settings::RelayProfile,
    endpoint: &str,
    official_member: bool,
) -> bool {
    !official_member
        && relay.id != crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
        && !is_local_protocol_proxy_base_url(endpoint)
        && !official_responses_endpoint(endpoint)
        && !endpoint
            .trim()
            .starts_with(crate::official_login::OFFICIAL_LOGIN_BASE_URL)
}

/// 413 后的 Zstd 探测被拒：415，或 400 且正文说请求体不是合法 JSON / UTF-8
/// （涵盖 Go `encoding/json`、Python/FastAPI/LiteLLM、Rust `serde_json`、Node 等报错）。
fn upstream_rejects_zstd_probe(status: u16, body: &[u8]) -> bool {
    if status == 415 {
        return true;
    }
    if status != 400 || body.len() > ZSTD_400_PROBE_LIMIT {
        return false;
    }
    if upstream_rejects_compressed_body_json(body) {
        return true;
    }
    let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
    [
        "invalid character",
        "looking for beginning of value",
        "cannot unmarshal",
        "unexpected end of json",
        "unexpected token",
        "not valid json",
        "'utf-8' codec can't decode",
        "json decode error",
        "expecting value: line 1 column 1",
        "expected value at line 1 column 1",
        "invalid utf-8",
        "invalid json",
        "invalid_json",
        "valid json",
        "malformed json",
        "json parse",
        "parse json",
        "unsupported content-encoding",
        "unsupported content encoding",
    ]
    .iter()
    .any(|hint| lower.contains(hint))
}

/// 413 自救的结果，见 [`recover_payload_too_large`]。
pub(crate) struct PayloadTooLargeRecovery {
    /// 最终交回的上游响应（缩小后仍失败、或无可缩小时就是原来的 413）。
    pub(crate) response: reqwest::Response,
    /// 诊断用的动作名。
    pub(crate) action: &'static str,
    /// 额外发出的上游请求数（不含最初那次 413）。
    pub(crate) extra_sends: u32,
    /// 最终响应用的是图片压缩后的请求体时为 Some，调用方据此替换 `upstream_body`。
    pub(crate) shrunk_body: Option<Value>,
    /// 原始请求体字节数（未压缩 JSON）。
    pub(crate) raw_bytes: u64,
    /// 最后一次实际发出的请求体字节数（Zstd 时为压缩后大小）。
    pub(crate) sent_bytes: Option<u64>,
    /// 最后一次是否带了 `Content-Encoding: zstd`。
    pub(crate) zstd: bool,
    pub(crate) images: InlineImageStats,
    /// 压缩了几张图。
    pub(crate) images_shrunk: usize,
}

fn request_builder_body_len(builder: &reqwest::RequestBuilder) -> Option<u64> {
    let request = builder.try_clone()?.build().ok()?;
    request.body()?.as_bytes().map(|bytes| bytes.len() as u64)
}

/// 发一次（不带内部的 415 回退），返回响应、是否压缩、实际正文字节数。
#[allow(clippy::too_many_arguments)]
async fn send_payload_attempt(
    relay: &crate::settings::RelayProfile,
    endpoint: &str,
    body: &Value,
    wire_api: UpstreamWireApi,
    is_stream: bool,
    original_user_agent: Option<&str>,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    header_timeout: Option<Duration>,
    allow_zstd: bool,
    requested_context_1m: bool,
) -> anyhow::Result<(reqwest::Response, bool, Option<u64>)> {
    let (builder, compressed) = build_responses_upstream_request_with_zstd_and_context_1m(
        relay, endpoint, body, wire_api, is_stream,
        original_user_agent, beta_features, session_headers, None,
        allow_zstd, requested_context_1m,
    )?;
    let sent = request_builder_body_len(&builder);
    let response = send_upstream_request_with_header_timeout(builder, header_timeout).await?;
    Ok((response, compressed, sent))
}

/// 第三方中转回了 413 Payload Too Large（#3879）：有限次数地缩小请求体后重发，绝不打转。
///
/// - 先把内联 base64 图片压成 JPEG（没有图片 / 压不小就不换请求体）；
/// - 还没用过 Zstd、且这家没被记成不支持：带 `Content-Encoding: zstd` 发一次
///   （有压小的图就发压小后的）。2xx 即成功；415 / 400 invalid JSON 说明不支持 Zstd，
///   记下来，有压小的图就未压缩重发一次，否则**交回原来的 413**——不能把清楚的 413 换成费解的 400 / 415；
/// - 已经用过 Zstd（或已知不支持）：只有压小了图才重发一次。
///
/// 连同最初的 413，同一候选最多 3 次上游请求。发送失败一律交回原 413。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn recover_payload_too_large(
    relay: &crate::settings::RelayProfile,
    endpoint: &str,
    upstream_body: &Value,
    wire_api: UpstreamWireApi,
    is_stream: bool,
    original_user_agent: Option<&str>,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    header_timeout: Option<Duration>,
    original: reqwest::Response,
) -> anyhow::Result<PayloadTooLargeRecovery> {
    recover_payload_too_large_with_context_1m(
        relay,
        endpoint,
        upstream_body,
        wire_api,
        is_stream,
        original_user_agent,
        beta_features,
        session_headers,
        header_timeout,
        original,
        false,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn recover_payload_too_large_with_context_1m(
    relay: &crate::settings::RelayProfile,
    endpoint: &str,
    upstream_body: &Value,
    wire_api: UpstreamWireApi,
    is_stream: bool,
    original_user_agent: Option<&str>,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    header_timeout: Option<Duration>,
    original: reqwest::Response,
    requested_context_1m: bool,
    chat_wait: Option<crate::launcher::UpstreamWait<'_>>,
) -> anyhow::Result<PayloadTooLargeRecovery> {
    // 先把原 413 读进内存：可能要原样交回，期间连接被对端关掉也不丢正文。
    let (_, original) = buffer_upstream_error_response(original, PAYLOAD_TOO_LARGE_BODY_LIMIT, chat_wait).await?;
    let raw_bytes = json_encoded_len(upstream_body);
    let images = inspect_inline_images(upstream_body);
    let mut recovery = PayloadTooLargeRecovery {
        response: original,
        action: "no_shrink_possible",
        extra_sends: 0,
        shrunk_body: None,
        raw_bytes,
        sent_bytes: Some(raw_bytes),
        zstd: false,
        images,
        images_shrunk: 0,
    };
    // 图片压缩：CPU 密集，放进阻塞线程池；超时或失败按没压小处理。
    let mut shrunk: Option<Value> = None;
    if images.inline_image_count > 0 {
        let mut candidate = upstream_body.clone();
        let shrink = tokio::task::spawn_blocking(move || {
            let result = shrink_for_payload_limit(&mut candidate);
            (candidate, result)
        });
        if let Ok(Ok((candidate, (replaced, saved)))) =
            tokio::time::timeout(PAYLOAD_SHRINK_TIMEOUT, shrink).await
            && replaced > 0
            && saved > 0
        {
            recovery.images_shrunk = replaced;
            shrunk = Some(candidate);
        }
    }
    let zstd_probe = !relay.compresses_zstd_request_body() && !zstd_recently_unsupported(&relay.id);
    if zstd_probe {
        let body = shrunk.as_ref().unwrap_or(upstream_body);
        let attempt = send_payload_attempt(
            relay, endpoint, body, wire_api, is_stream,
            original_user_agent, beta_features, session_headers, header_timeout, true,
            requested_context_1m,
        )
        .await;
        let Ok((mut response, compressed, sent)) = attempt else {
            recovery.action = "zstd_probe_send_failed";
            recovery.extra_sends = 1;
            return Ok(recovery);
        };
        recovery.extra_sends = 1;
        let status = response.status().as_u16();
        let mut rejected = status == 415;
        if status == 400 {
            let (probe, rebuilt) =
                buffer_upstream_error_response(response, ZSTD_400_PROBE_LIMIT + 1, chat_wait).await?;
            response = rebuilt;
            rejected = upstream_rejects_zstd_probe(status, &probe);
        }
        if !rejected {
            // 2xx 成功；仍 413（压缩后也放不下）或其它上游错误：都是这次真实发出请求的结果，原样交回。
            recovery.response = response;
            recovery.sent_bytes = sent;
            recovery.zstd = compressed;
            recovery.action = if shrunk.is_some() { "image_shrink_zstd_retry" } else { "zstd_retry" };
            recovery.shrunk_body = shrunk;
            return Ok(recovery);
        }
        drop(response);
        remember_zstd_unsupported(&relay.id);
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "protocol_proxy.zstd_fallback",
            json!({
                "relayId": relay.id,
                "relayName": crate::gateway::accounts::mask_account_name(&relay.name),
                "triggerStatus": 413,
                "reason": "payload_too_large_probe",
                "status": status,
            }),
        );
        let Some(shrunk_body) = shrunk else {
            // 没有更小的东西可发：交回原来的 413，不把它换成费解的 400 / 415。
            recovery.action = "zstd_rejected_original_413";
            return Ok(recovery);
        };
        match send_payload_attempt(
            relay, endpoint, &shrunk_body, wire_api, is_stream,
            original_user_agent, beta_features, session_headers, header_timeout, false,
            requested_context_1m,
        )
        .await
        {
            Ok((response, compressed, sent)) => {
                recovery.response = response;
                recovery.sent_bytes = sent;
                recovery.zstd = compressed;
                recovery.shrunk_body = Some(shrunk_body);
                recovery.action = "image_shrink_retry_after_zstd_rejected";
            }
            Err(_) => recovery.action = "image_shrink_send_failed",
        }
        recovery.extra_sends = 2;
        return Ok(recovery);
    }
    let Some(shrunk_body) = shrunk else {
        return Ok(recovery);
    };
    // 已用过 Zstd（或已知不支持）：照这家原来的压缩设置，用压小后的请求体发一次；
    // 若用户开了 Zstd 且压小后过了网关 413 却被后端以 415 / 400 拒收压缩正文，
    // 记下不支持 Zstd 并用压小后的正文未压缩再重发一次；重发失败或未变小时交回原 413（绝不泄漏 415/400）。
    let use_zstd = relay.compresses_zstd_request_body() && !zstd_recently_unsupported(&relay.id);
    match send_payload_attempt(
        relay, endpoint, &shrunk_body, wire_api, is_stream,
        original_user_agent, beta_features, session_headers, header_timeout, use_zstd,
        requested_context_1m,
    )
    .await
    {
        Ok((mut response, compressed, sent)) => {
            recovery.extra_sends = 1;
            let status = response.status().as_u16();
            let mut zstd_rejected = false;
            if compressed {
                if status == 415 {
                    zstd_rejected = true;
                } else if status == 400 {
                    let (probe, rebuilt) =
                        buffer_upstream_error_response(response, ZSTD_400_PROBE_LIMIT + 1, chat_wait).await?;
                    response = rebuilt;
                    zstd_rejected = upstream_rejects_zstd_probe(status, &probe);
                }
            }
            if !zstd_rejected {
                recovery.response = response;
                recovery.sent_bytes = sent;
                recovery.zstd = compressed;
                recovery.shrunk_body = Some(shrunk_body);
                recovery.action = "image_shrink_retry";
                return Ok(recovery);
            }
            drop(response);
            remember_zstd_unsupported(&relay.id);
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "protocol_proxy.zstd_fallback",
                json!({
                    "relayId": relay.id,
                    "relayName": crate::gateway::accounts::mask_account_name(&relay.name),
                    "triggerStatus": 413,
                    "reason": "payload_too_large_image_shrink",
                    "status": status,
                }),
            );
            if json_encoded_len(&shrunk_body) >= raw_bytes {
                recovery.action = "zstd_rejected_original_413";
                return Ok(recovery);
            }
            match send_payload_attempt(
                relay, endpoint, &shrunk_body, wire_api, is_stream,
                original_user_agent, beta_features, session_headers, header_timeout, false,
                requested_context_1m,
            )
            .await
            {
                Ok((response, compressed, sent)) => {
                    recovery.response = response;
                    recovery.sent_bytes = sent;
                    recovery.zstd = compressed;
                    recovery.shrunk_body = Some(shrunk_body);
                    recovery.action = "image_shrink_retry_after_zstd_rejected";
                }
                Err(_) => recovery.action = "image_shrink_send_failed",
            }
            recovery.extra_sends = 2;
        }
        Err(_) => {
            recovery.extra_sends = 1;
            recovery.action = "image_shrink_send_failed";
        }
    }
    Ok(recovery)
}

async fn send_responses_upstream_request(
    relay: &crate::settings::RelayProfile,
    endpoint: &str,
    upstream_body: &Value,
    wire_api: UpstreamWireApi,
    is_stream: bool,
    original_user_agent: Option<&str>,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    official_credential: Option<&crate::official_login::OfficialCredential>,
    header_timeout: impl Into<Option<Duration>>,
) -> anyhow::Result<reqwest::Response> {
    send_responses_upstream_request_with_context_1m(
        relay,
        endpoint,
        upstream_body,
        wire_api,
        is_stream,
        original_user_agent,
        beta_features,
        session_headers,
        official_credential,
        header_timeout,
        false,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_responses_upstream_request_with_context_1m(
    relay: &crate::settings::RelayProfile,
    endpoint: &str,
    upstream_body: &Value,
    wire_api: UpstreamWireApi,
    is_stream: bool,
    original_user_agent: Option<&str>,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    official_credential: Option<&crate::official_login::OfficialCredential>,
    header_timeout: impl Into<Option<Duration>>,
    requested_context_1m: bool,
    chat_wait: Option<crate::launcher::UpstreamWait<'_>>,
) -> anyhow::Result<reqwest::Response> {
    let header_timeout = header_timeout.into();
    let want_zstd = relay.compresses_zstd_request_body()
        && (official_credential.is_none() || official_responses_endpoint(endpoint))
        && !zstd_recently_unsupported(&relay.id);
    let (builder, compressed) = build_responses_upstream_request_with_zstd_and_context_1m(
        relay, endpoint, upstream_body, wire_api, is_stream,
        original_user_agent, beta_features, session_headers, official_credential,
        want_zstd, requested_context_1m,
    )?;
    let mut response = send_upstream_request_with_header_timeout(builder, header_timeout).await?;
    // 上游明确返回 415 Unsupported Media Type 表示不支持 Content-Encoding: zstd，
    // 在解析请求体前即被拒收、无业务副作用，安全回退一次未压缩 JSON 重发。
    // 部分上游（如 OpenDesign）不回 415，而是把 zstd 二进制正文当 JSON 解析、
    // 在应用层返回 400 invalid_json：此时同样进入一次未压缩重发（#3804）。
    let mut fallback_reason: Option<&'static str> = None;
    if compressed {
        let status = response.status();
        if status == reqwest::StatusCode::UNSUPPORTED_MEDIA_TYPE {
            fallback_reason = Some("415");
        } else if status == reqwest::StatusCode::BAD_REQUEST {
            // 多探测一个字节以识别超限正文。未命中时把已读前缀和剩余流一起交还。
            let (body, rebuilt) =
                buffer_upstream_error_response(response, ZSTD_400_PROBE_LIMIT + 1, chat_wait).await?;
            response = rebuilt;
            if upstream_rejects_compressed_body_json(&body) {
                fallback_reason = Some("400-invalid_json");
            }
        }
    }
    if let Some(reason) = fallback_reason {
        drop(response);
        remember_zstd_unsupported(&relay.id);
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "protocol_proxy.zstd_fallback",
            json!({
                "relayId": relay.id,
                "relayName": crate::gateway::accounts::mask_account_name(&relay.name),
                "triggerStatus": if reason == "415" { 415 } else { 400 },
                "reason": reason,
                "status": if reason == "415" { 415 } else { 400 },
            }),
        );
        let (fallback_builder, _) = build_responses_upstream_request_with_zstd_and_context_1m(
            relay, endpoint, upstream_body, wire_api, is_stream,
            original_user_agent, beta_features, session_headers, official_credential,
            false, requested_context_1m,
        )?;
        return send_upstream_request_with_header_timeout(fallback_builder, header_timeout).await;
    }
    Ok(response)
}

fn build_responses_upstream_request(
    relay: &crate::settings::RelayProfile,
    endpoint: &str,
    upstream_body: &Value,
    wire_api: UpstreamWireApi,
    is_stream: bool,
    original_user_agent: Option<&str>,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    official_credential: Option<&crate::official_login::OfficialCredential>,
) -> anyhow::Result<reqwest::RequestBuilder> {
    build_responses_upstream_request_with_zstd_and_context_1m(
        relay, endpoint, upstream_body, wire_api, is_stream,
        original_user_agent, beta_features, session_headers, official_credential,
        false, false,
    )
    .map(|(builder, _)| builder)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn build_responses_upstream_request_with_zstd(
    relay: &crate::settings::RelayProfile,
    endpoint: &str,
    upstream_body: &Value,
    wire_api: UpstreamWireApi,
    is_stream: bool,
    original_user_agent: Option<&str>,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    official_credential: Option<&crate::official_login::OfficialCredential>,
    allow_zstd: bool,
) -> anyhow::Result<(reqwest::RequestBuilder, bool)> {
    build_responses_upstream_request_with_zstd_and_context_1m(
        relay,
        endpoint,
        upstream_body,
        wire_api,
        is_stream,
        original_user_agent,
        beta_features,
        session_headers,
        official_credential,
        allow_zstd,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_responses_upstream_request_with_zstd_and_context_1m(
    relay: &crate::settings::RelayProfile,
    endpoint: &str,
    upstream_body: &Value,
    wire_api: UpstreamWireApi,
    is_stream: bool,
    original_user_agent: Option<&str>,
    beta_features: Option<&str>,
    session_headers: ProxySessionHeaders<'_>,
    official_credential: Option<&crate::official_login::OfficialCredential>,
    allow_zstd: bool,
    requested_context_1m: bool,
) -> anyhow::Result<(reqwest::RequestBuilder, bool)> {
    let is_anthropic = wire_api == UpstreamWireApi::AnthropicMessages
        || relay.protocol == crate::settings::RelayProtocol::AnthropicMessages;
    // 伪装 Claude Code 时 UA 必须换成官方 CLI 的值，否则网关按 UA 判定客户端。
    let user_agent = if is_anthropic && relay.anthropic_impersonate_claude_code {
        crate::anthropic_bridge::CLAUDE_CODE_USER_AGENT.to_string()
    } else {
        effective_user_agent(&relay.user_agent, original_user_agent)
    };
    let (mut builder, compressed) = upstream_request_builder_with_zstd(
        crate::http_client::protocol_proxy_client_for_relay(&user_agent, &relay)?,
        endpoint,
        relay,
        is_stream,
        upstream_body,
        official_credential,
        allow_zstd,
    )?;
    builder = with_client_session_headers(builder, relay, session_headers);
    // 转给 Codex++ 自己的本机网关时打上标记：这一层已经跑过拓展的网关中间件，网关那层不再跑一遍。
    // 只发往本机回环地址，外部中转站看不到这个头。
    if is_local_protocol_proxy_base_url(endpoint) {
        builder = builder.header(crate::extension_gateway::EXTENSIONS_APPLIED_HEADER, "1");
    }
    if crate::gateway::accounts::relay_account_kind(relay).as_deref() == Some("copilot")
        && chat_body_contains_image_url(upstream_body)
        && !relay
            .custom_headers
            .iter()
            .any(|header| header.key.trim().eq_ignore_ascii_case("copilot-vision-request"))
    {
        builder = builder.header("Copilot-Vision-Request", "true");
    }
    if is_anthropic {
        // 1M 上下文 / Claude Code 身份都靠 anthropic-beta 表达；用户显式配了该头就不插手。
        let has_custom_beta = relay
            .custom_headers
            .iter()
            .any(|header| header.key.trim().eq_ignore_ascii_case("anthropic-beta"));
        if !has_custom_beta {
            let model = upstream_body
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("");
            let context_1m = requested_context_1m
                || crate::anthropic_bridge::model_declares_context_1m(relay, model);
            if let Some(beta) = crate::anthropic_bridge::anthropic_beta_header(
                relay.anthropic_impersonate_claude_code,
                context_1m,
            ) {
                builder = builder.header("anthropic-beta", beta);
            }
        }
        if relay.anthropic_impersonate_claude_code {
            builder = builder.header("x-app", "cli");
        }
    }
    if wire_api == UpstreamWireApi::Responses {
        if let Some(value) = beta_features.filter(|value| !value.is_empty()) {
            builder = builder.header("x-codex-beta-features", value);
        }
        // 官方登录通道自己定 originator 等身份头，不叠加客户端带来的。
        if official_credential.is_none() {
            builder = with_client_identity_headers(
                builder,
                relay,
                session_headers.client_identity,
                beta_features.is_some_and(|value| !value.is_empty()),
            );
        }
    }
    Ok((builder, compressed))
}

/// Codex 的客户端身份头（#2783）：供应商显式配了同名头时以供应商为准，避免发出两个同名头。
fn with_client_identity_headers(
    mut builder: reqwest::RequestBuilder,
    relay: &crate::settings::RelayProfile,
    identity: &[(String, String)],
    beta_features_sent: bool,
) -> reqwest::RequestBuilder {
    for (name, value) in identity {
        // 名单外的头一律不发；调用方传进来的也再核对一次。
        if !CODEX_CLIENT_IDENTITY_HEADERS
            .iter()
            .any(|allowed| name.eq_ignore_ascii_case(allowed))
        {
            continue;
        }
        if beta_features_sent && name.eq_ignore_ascii_case("x-codex-beta-features") {
            continue;
        }
        if relay
            .custom_headers
            .iter()
            .any(|header| header.key.trim().eq_ignore_ascii_case(name))
        {
            continue;
        }
        if let Ok(value) = reqwest::header::HeaderValue::from_str(value.trim()) {
            builder = builder.header(name.as_str(), value);
        }
    }
    builder
}

fn upstream_request_builder(
    client: reqwest::Client,
    endpoint: &str,
    relay: &crate::settings::RelayProfile,
    is_stream: bool,
    upstream_body: &Value,
    official_credential: Option<&crate::official_login::OfficialCredential>,
) -> reqwest::RequestBuilder {
    upstream_request_builder_with_zstd(
        client.clone(),
        endpoint,
        relay,
        is_stream,
        upstream_body,
        official_credential,
        false,
    )
    .map(|(builder, _)| builder)
    // 只有申请不到内存时才会走到这里：退回不带正文的请求，发送时由上游报错。
    .unwrap_or_else(|_| client.post(endpoint))
}

fn upstream_request_builder_with_zstd(
    client: reqwest::Client,
    endpoint: &str,
    relay: &crate::settings::RelayProfile,
    is_stream: bool,
    upstream_body: &Value,
    official_credential: Option<&crate::official_login::OfficialCredential>,
    allow_zstd: bool,
) -> Result<(reqwest::RequestBuilder, bool), LocalMemoryPressure> {
    let mut builder = client.post(endpoint);
    builder = match official_credential {
        Some(credential) => with_official_login_auth(builder, relay, credential),
        // 拓展关掉了 builtin:auth-headers：只带供应商自定义头，鉴权头由拓展的 upstream 段给。
        // 转给 Codex++ 本机网关的这一跳仍带网关令牌，否则网关会拒收。
        None if !is_local_protocol_proxy_base_url(endpoint)
            && crate::extension_gateway::builtin_replaced("builtin:auth-headers") =>
        {
            crate::relay_headers::apply_headers(builder, &relay.custom_headers)
        }
        None => with_relay_auth(builder, relay),
    };
    if is_stream {
        builder = builder
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .header(reqwest::header::CACHE_CONTROL, "no-cache");
    }
    try_attach_upstream_json_body(builder, upstream_body, allow_zstd, &relay.name, endpoint)
}

fn validate_upstream(relay: &crate::settings::RelayProfile) -> anyhow::Result<()> {
    // 纯官方 profile 没有 URL/Key：凭据齐全时走官方登录通道，否则给出可行动的错误。
    if crate::official_login::is_official_login_profile(relay) && relay.base_url.trim().is_empty()
    {
        if crate::official_login::official_login_available(relay) {
            return Ok(());
        }
        anyhow::bail!(
            "官方登录成员「{}」缺少 ChatGPT 登录凭据，请先在管理器中完成或导入官方登录",
            relay.name
        );
    }
    if relay.base_url.trim().is_empty() {
        anyhow::bail!("上游 Base URL 不能为空");
    }
    if relay.api_key.trim().is_empty() && !relay.uses_no_auth() {
        anyhow::bail!("上游 Key 不能为空");
    }
    Ok(())
}

fn with_relay_auth(
    request: reqwest::RequestBuilder,
    relay: &crate::settings::RelayProfile,
) -> reqwest::RequestBuilder {
    // 认证（API Key / 无认证）+ 供应商自定义请求头，统一在 relay_headers 里决定优先级。
    // Anthropic 上游的 `x-api-key` 与 `anthropic-version` 也在这里按协议注入。
    crate::relay_headers::apply_for_protocol(request, relay)
}

/// 官方登录成员的上游认证：OAuth Bearer + `chatgpt-account-id`，
/// 供应商自定义头照常保留（显式 `Authorization` 除外，官方身份不能被用户头覆盖）。
fn with_official_login_auth(
    mut builder: reqwest::RequestBuilder,
    relay: &crate::settings::RelayProfile,
    credential: &crate::official_login::OfficialCredential,
) -> reqwest::RequestBuilder {
    // originator 是官方后端识别客户端来源的固定头（Codex CLI 同值）。
    builder = builder
        .bearer_auth(credential.access_token.trim())
        .header("originator", "codex_cli_rs");
    if !credential.account_id.trim().is_empty() {
        builder = builder.header("chatgpt-account-id", credential.account_id.trim());
    }
    let custom_headers: Vec<crate::settings::RelayHeaderKeyValue> = relay
        .custom_headers
        .iter()
        .filter(|header| !header.key.trim().eq_ignore_ascii_case("authorization"))
        .cloned()
        .collect();
    crate::relay_headers::apply_headers(builder, &custom_headers)
}

fn with_client_session_headers(
    mut builder: reqwest::RequestBuilder,
    relay: &crate::settings::RelayProfile,
    headers: ProxySessionHeaders<'_>,
) -> reqwest::RequestBuilder {
    for (name, value) in [
        ("session-id", headers.session_id),
        ("thread-id", headers.thread_id),
        ("x-opencode-session", headers.opencode_session),
    ] {
        // 显式供应商配置优先，避免 reqwest 追加出两个同名头。
        if relay
            .custom_headers
            .iter()
            .any(|header| header.key.trim().eq_ignore_ascii_case(name))
        {
            continue;
        }
        let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
            continue;
        };
        if let Ok(value) = reqwest::header::HeaderValue::from_str(value) {
            builder = builder.header(name, value);
        }
    }
    builder
}

fn conversation_id_from_responses_request(body: &Value) -> Option<String> {
    for key in ["conversation", "conversation_id", "previous_response_id"] {
        if let Some(value) = body.get(key).and_then(Value::as_str) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn effective_user_agent(configured_user_agent: &str, original_user_agent: Option<&str>) -> String {
    let configured_user_agent = configured_user_agent.trim();
    if !configured_user_agent.is_empty() {
        return configured_user_agent.to_string();
    }
    original_user_agent
        .map(str::trim)
        .filter(|user_agent| !user_agent.is_empty())
        .unwrap_or("")
        .to_string()
}

pub async fn handle_responses_proxy_request(body: &str) -> anyhow::Result<ProxyHttpResponse> {
    let request_json: Value = serde_json::from_str(body)?;
    let mut upstream = open_responses_proxy_request(body, None).await?;
    let is_compaction = upstream.compaction;
    let status_code = upstream.status_code;
    let upstream_content_type = upstream.content_type.clone();
    let is_stream = upstream.is_stream;
    let wire_api = upstream.wire_api;
    let upstream_body = upstream.read_body().await?;

    if !(200..300).contains(&status_code) {
        let error =
            responses_error_from_upstream(status_code, &upstream_content_type, &upstream_body);
        return Ok(ProxyHttpResponse {
            status: http_status_line(status_code),
            content_type: "application/json; charset=utf-8".to_string(),
            body: serde_json::to_vec(&error)?,
        });
    }

    if upstream.native_compaction_passthrough {
        return Ok(ProxyHttpResponse {
            status: "200 OK".to_string(),
            content_type: if upstream_content_type.is_empty() {
                if is_stream {
                    "text/event-stream; charset=utf-8".to_string()
                } else {
                    "application/json; charset=utf-8".to_string()
                }
            } else {
                upstream_content_type
            },
            body: upstream_body,
        });
    }

    if is_compaction {
        // v2 压缩：无论上游协议/是否流式，都重组为单个 compaction 输出项。
        let model = request_json
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !is_stream {
            let body = crate::anthropic_bridge::normalize_non_stream_body_for_compaction(
                wire_api,
                &upstream_body,
            )?;
            return Ok(ProxyHttpResponse {
                status: "200 OK".to_string(),
                content_type: "text/event-stream; charset=utf-8".to_string(),
                body: wrap_non_stream_response_as_compaction(&body, model)?,
            });
        }
        let mut converter = CompactionSseConverter::new(model);
        if wire_api == UpstreamWireApi::AnthropicMessages {
            // Anthropic 事件流先落成 chat 事件流，再交给既有的 chat 压缩聚合器。
            let chat_sse =
                crate::anthropic_bridge::anthropic_sse_to_chat_sse(&String::from_utf8_lossy(
                    &upstream_body,
                ));
            converter = converter.with_chat_upstream();
            converter.push_upstream_bytes(chat_sse.as_bytes());
        } else if wire_api == UpstreamWireApi::Gemini {
            let chat_sse =
                crate::gemini_bridge::gemini_sse_to_chat_sse(&String::from_utf8_lossy(
                    &upstream_body,
                ));
            converter = converter.with_chat_upstream();
            converter.push_upstream_bytes(chat_sse.as_bytes());
        } else {
            if wire_api != UpstreamWireApi::Responses {
                converter = converter.with_chat_upstream();
            }
            // 整包已收齐，直接喂给有状态 SSE 解析器（与 launcher 逐 chunk 路径同逻辑）。
            converter.push_upstream_bytes(&upstream_body);
        }
        return Ok(ProxyHttpResponse {
            status: "200 OK".to_string(),
            content_type: "text/event-stream; charset=utf-8".to_string(),
            body: converter.finish(),
        });
    }

    if wire_api == UpstreamWireApi::Responses {
        let body = if upstream.exec_adapted {
            let (body, valid) = if is_stream {
                let mut converter =
                    crate::responses_exec_sse::ExecSseAdapter::for_adaptation(upstream.tool_adaptation());
                let mut bytes = match converter.push_bytes(&upstream_body) {
                    Ok(bytes) => bytes,
                    Err(_) => converter.fail(),
                };
                bytes.extend(converter.finish()?);
                (bytes, converter.succeeded())
            } else {
                crate::responses_exec_transport::adapted_json(
                    &upstream_body,
                    &upstream.tool_adaptation(),
                )
            };
            if let Some(outcome) = upstream.exec_outcome.as_mut() {
                outcome.finish(valid);
            }
            body
        } else {
            upstream_body.to_vec()
        };
        let body = if is_stream && inline_reasoning::should_normalize_model(request_json.get("model")) {
            let mut transformer = ResponsesSseTransformer::for_request(Some(&request_json));
            let mut bytes = transformer.push_bytes(&body);
            bytes.extend(transformer.flush_eof());
            bytes
        } else if is_stream {
            body
        } else {
            inline_reasoning::normalize_bytes(body)
        };
        let (body, invalid_native_web_search) =
            reject_invalid_native_web_search_response(&body, &upstream_content_type)?;
        return Ok(ProxyHttpResponse {
            status: if invalid_native_web_search {
                "502 Bad Gateway".to_string()
            } else {
                "200 OK".to_string()
            },
            content_type: if upstream_content_type.is_empty() {
                "application/json; charset=utf-8".to_string()
            } else {
                upstream_content_type
            },
            body,
        });
    }

    if wire_api == UpstreamWireApi::AnthropicMessages {
        // Anthropic → Chat → Responses：第二跳与 Chat 上游共用同一份映射。
        if is_stream {
            let text = String::from_utf8_lossy(&upstream_body);
            return Ok(ProxyHttpResponse {
                status: "200 OK".to_string(),
                content_type: "text/event-stream; charset=utf-8".to_string(),
                body: crate::anthropic_bridge::anthropic_sse_to_responses_sse(&text, &request_json),
            });
        }
        let message: Value = serde_json::from_slice(&upstream_body)?;
        let thinking_blocks = crate::anthropic_bridge::thinking_blocks_from_anthropic_message(&message);
        let chat_json = crate::anthropic_bridge::anthropic_message_to_chat_completion(message)?;
        let mut response_json = chat_completion_to_response_with_request(chat_json, &request_json)?;
        if !thinking_blocks.is_empty() {
            crate::anthropic_bridge::attach_thinking_to_responses(
                &mut response_json,
                &thinking_blocks,
            );
        }
        return Ok(ProxyHttpResponse {
            status: "200 OK".to_string(),
            content_type: "application/json; charset=utf-8".to_string(),
            body: serde_json::to_vec(&response_json)?,
        });
    }

    if wire_api == UpstreamWireApi::Gemini {
        // Gemini → Chat → Responses：与 Anthropic 同样复用 Chat → Responses 映射。
        if is_stream {
            let text = String::from_utf8_lossy(&upstream_body);
            return Ok(ProxyHttpResponse {
                status: "200 OK".to_string(),
                content_type: "text/event-stream; charset=utf-8".to_string(),
                body: crate::gemini_bridge::gemini_sse_to_responses_sse(&text, &request_json),
            });
        }
        let message: Value = serde_json::from_slice(&upstream_body)?;
        let chat_json = crate::gemini_bridge::gemini_response_to_chat_completion(message)?;
        let response_json = chat_completion_to_response_with_request(chat_json, &request_json)?;
        return Ok(ProxyHttpResponse {
            status: "200 OK".to_string(),
            content_type: "application/json; charset=utf-8".to_string(),
            body: serde_json::to_vec(&response_json)?,
        });
    }

    if is_stream {
        let text = String::from_utf8_lossy(&upstream_body);
        return Ok(ProxyHttpResponse {
            status: "200 OK".to_string(),
            content_type: "text/event-stream; charset=utf-8".to_string(),
            body: chat_sse_to_responses_sse_with_request(&text, &request_json).into_bytes(),
        });
    }

    let chat_json: Value = serde_json::from_slice(&upstream_body)?;
    let response_json = chat_completion_to_response_with_request(chat_json, &request_json)?;
    Ok(ProxyHttpResponse {
        status: "200 OK".to_string(),
        content_type: "application/json; charset=utf-8".to_string(),
        body: serde_json::to_vec(&response_json)?,
    })
}

pub fn chat_completions_url(base_url: &str) -> String {
    let skip_version_prefix = base_url.trim().ends_with('#');
    let base = base_url.trim().trim_end_matches('#').trim_end_matches('/');
    if base.to_ascii_lowercase().ends_with("/chat/completions") {
        return base.to_string();
    }
    let origin_only = base
        .split_once("://")
        .map_or(!base.contains('/'), |(_, rest)| !rest.contains('/'));
    let mut url = if skip_version_prefix || has_version_suffix(base) || !origin_only {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    };
    while url.contains("/v1/v1") {
        url = url.replace("/v1/v1", "/v1");
    }
    url
}

pub fn responses_url(base_url: &str) -> String {
    let skip_version_prefix = base_url.trim().ends_with('#');
    let base = base_url.trim().trim_end_matches('#').trim_end_matches('/');
    if base.to_ascii_lowercase().ends_with("/responses") {
        return base.to_string();
    }
    let origin_only = base
        .split_once("://")
        .map_or(!base.contains('/'), |(_, rest)| !rest.contains('/'));
    let mut url = if skip_version_prefix || has_version_suffix(base) || !origin_only {
        format!("{base}/responses")
    } else {
        format!("{base}/v1/responses")
    };
    while url.contains("/v1/v1") {
        url = url.replace("/v1/v1", "/v1");
    }
    url
}

pub fn responses_compact_url(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('#').trim_end_matches('/');
    if base.to_ascii_lowercase().ends_with("/responses/compact") {
        return base.to_string();
    }
    format!("{}/compact", responses_url(base_url).trim_end_matches('/'))
}

pub fn audio_transcriptions_url(base_url: &str) -> String {
    let skip_version_prefix = base_url.trim().ends_with('#');
    let base = base_url.trim().trim_end_matches('#').trim_end_matches('/');
    if base.to_ascii_lowercase().ends_with("/audio/transcriptions") {
        return base.to_string();
    }
    let origin_only = base
        .split_once("://")
        .map_or(!base.contains('/'), |(_, rest)| !rest.contains('/'));
    let mut url = if skip_version_prefix || has_version_suffix(base) || !origin_only {
        format!("{base}/audio/transcriptions")
    } else {
        format!("{base}/v1/audio/transcriptions")
    };
    while url.contains("/v1/v1") {
        url = url.replace("/v1/v1", "/v1");
    }
    url
}

pub fn image_generations_url(base_url: &str) -> String {
    image_endpoint_url(base_url, "generations")
}

pub fn image_edits_url(base_url: &str) -> String {
    image_endpoint_url(base_url, "edits")
}

fn image_endpoint_url(base_url: &str, endpoint: &str) -> String {
    let skip_version_prefix = base_url.trim().ends_with('#');
    let base = base_url.trim().trim_end_matches('#').trim_end_matches('/');
    if base
        .to_ascii_lowercase()
        .ends_with(&format!("/images/{endpoint}"))
    {
        return base.to_string();
    }
    let origin_only = base
        .split_once("://")
        .map_or(!base.contains('/'), |(_, rest)| !rest.contains('/'));
    let mut url = if skip_version_prefix || has_version_suffix(base) || !origin_only {
        format!("{base}/images/{endpoint}")
    } else {
        format!("{base}/v1/images/{endpoint}")
    };
    while url.contains("/v1/v1") {
        url = url.replace("/v1/v1", "/v1");
    }
    url
}

fn is_local_protocol_proxy_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    if !url.scheme().eq_ignore_ascii_case("http") || url.port() != Some(protocol_proxy_port()) {
        return false;
    }
    matches!(
        url.host_str(),
        Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
    )
}

#[cfg(test)]
mod image_proxy_tests {
    use super::UPSTREAM_IMAGE_HEADER_TIMEOUT;
    use super::is_local_protocol_proxy_base_url;
    use std::time::Duration;

    #[test]
    fn image_requests_allow_ten_minutes_for_response_headers() {
        assert_eq!(UPSTREAM_IMAGE_HEADER_TIMEOUT, Duration::from_secs(600));
    }

    #[test]
    fn non_stream_model_requests_wait_for_the_whole_generation() {
        // 非流式请求整段生成完才回响应头，不能按探测类请求的 30 秒等（#3164）。
        assert_eq!(
            super::resolve_response_header_timeout(None, false),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            super::resolve_responses_request_header_timeout(None, false, false, false),
            Some(Duration::from_secs(600))
        );
        assert_eq!(super::upstream_header_timeout(), Duration::from_secs(30));
    }

    #[test]
    fn custom_and_disabled_model_header_timeouts_cover_stream_and_non_stream() {
        // 显式设为 0：流式、非流式、压缩、网关跳与图片请求均关闭响应头超时（#3637）。
        assert_eq!(super::resolve_response_header_timeout(Some(0), true), None);
        assert_eq!(super::resolve_response_header_timeout(Some(0), false), None);
        assert_eq!(
            super::resolve_responses_request_header_timeout(Some(0), true, false, false),
            None
        );
        assert_eq!(
            super::resolve_responses_request_header_timeout(Some(0), false, false, false),
            None
        );
        assert_eq!(
            super::resolve_responses_request_header_timeout(Some(0), false, true, false),
            None
        );
        assert_eq!(
            super::resolve_responses_request_header_timeout(Some(0), true, false, true),
            None
        );
        assert_eq!(super::resolve_image_header_timeout(Some(0)), None);

        // 自定义正数（如 300s / 7200s）：同时覆盖流式与非流式模型请求；
        // 压缩、网关跳与图片请求至少保留 600s 下限，配置超过 600s 时同步放宽。
        assert_eq!(
            super::resolve_response_header_timeout(Some(300), true),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            super::resolve_response_header_timeout(Some(300), false),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            super::resolve_responses_request_header_timeout(Some(300), false, false, false),
            Some(Duration::from_secs(300))
        );
        assert_eq!(
            super::resolve_responses_request_header_timeout(Some(300), false, true, false),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            super::resolve_responses_request_header_timeout(Some(300), true, false, true),
            Some(Duration::from_secs(600))
        );
        assert_eq!(
            super::resolve_response_header_timeout(Some(7200), true),
            Some(Duration::from_secs(7200))
        );
        assert_eq!(
            super::resolve_response_header_timeout(Some(7200), false),
            Some(Duration::from_secs(7200))
        );
        assert_eq!(
            super::resolve_responses_request_header_timeout(Some(7200), false, true, false),
            Some(Duration::from_secs(7200))
        );
        assert_eq!(
            super::resolve_image_header_timeout(Some(7200)),
            Some(Duration::from_secs(7200))
        );
    }

    #[test]
    fn local_protocol_proxy_detection_covers_common_loopback_forms() {
        for base_url in [
            "http://127.0.0.1:57321",
            "http://127.0.0.1:57321/",
            "http://127.0.0.1:57321/v1",
            "http://localhost:57321/v1/",
            "http://[::1]:57321/v1",
        ] {
            assert!(is_local_protocol_proxy_base_url(base_url), "{base_url}");
        }

        for base_url in [
            "https://127.0.0.1:57321/v1",
            "http://127.0.0.1:57322/v1",
            "http://api.example.test:57321/v1",
            "not-a-url",
        ] {
            assert!(!is_local_protocol_proxy_base_url(base_url), "{base_url}");
        }
    }
}

pub fn models_url(base_url: &str) -> String {
    let skip_version_prefix = base_url.trim().ends_with('#');
    let mut base = base_url
        .trim()
        .trim_end_matches('#')
        .trim_end_matches('/')
        .to_string();
    if base.to_ascii_lowercase().ends_with("/chat/completions") {
        base.truncate(base.len() - "/chat/completions".len());
    }
    if base.to_ascii_lowercase().ends_with("/models") {
        return base;
    }
    let origin_only = base
        .split_once("://")
        .map_or(!base.contains('/'), |(_, rest)| !rest.contains('/'));
    let mut url = if skip_version_prefix || has_version_suffix(&base) || !origin_only {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    };
    while url.contains("/v1/v1") {
        url = url.replace("/v1/v1", "/v1");
    }
    url
}

pub(crate) fn has_version_suffix(base_url: &str) -> bool {
    let segment = base_url.rsplit('/').next().unwrap_or(base_url);
    let Some(rest) = segment.strip_prefix('v') else {
        return false;
    };
    rest.chars().next().is_some_and(|ch| ch.is_ascii_digit())
}

pub fn chat_sse_to_responses_sse(input: &str) -> String {
    let mut converter = ChatSseToResponsesConverter::default();
    let mut output = converter.push_bytes(input.as_bytes());
    output.extend(converter.finish());
    String::from_utf8(output).unwrap_or_default()
}

pub fn chat_sse_to_responses_sse_with_request(input: &str, original_request: &Value) -> String {
    let mut converter = ChatSseToResponsesConverter::with_request(original_request);
    let mut output = converter.push_bytes(input.as_bytes());
    output.extend(converter.finish());
    String::from_utf8(output).unwrap_or_default()
}

pub fn response_id_from_chat_id(id: Option<&str>) -> String {
    let id = id.unwrap_or("compat");
    if id.starts_with("resp_") {
        id.to_string()
    } else {
        format!("resp_{id}")
    }
}

/// `resp_xxx` → `xxx`。message item 的 id 必须以 `msg_` 开头，
/// 直接拼在 `response_id` 后面会得到上游拒收的 `resp_xxx_msg`（#1431）。
fn response_id_body(response_id: &str) -> &str {
    response_id
        .strip_prefix("resp_")
        .filter(|value| !value.is_empty())
        .unwrap_or(response_id)
}

fn push_sse(output: &mut String, event: &str, data: Value) {
    output.push_str("event: ");
    output.push_str(event);
    output.push_str("\ndata: ");
    output.push_str(&serde_json::to_string(&data).unwrap_or_default());
    output.push_str("\n\n");
}

#[derive(Debug, Default)]
struct TextItemState {
    output_index: Option<u32>,
    item_id: String,
    text: String,
    added: bool,
    done: bool,
}

#[derive(Debug, Default)]
struct ReasoningItemState {
    output_index: Option<u32>,
    item_id: String,
    text: String,
    added: bool,
    done: bool,
}

type InlineThinkState = inline_reasoning::Prefix;

#[derive(Debug, Default)]
struct ToolCallState {
    output_index: Option<u32>,
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
    added: bool,
    done: bool,
    final_input_event_sent: bool,
    pending_extra_content: Option<Value>,
}

#[derive(Debug)]
struct ChatSseState {
    response_started: bool,
    completed: bool,
    response_id: String,
    final_response_id: Option<String>,
    model: String,
    created_at: u64,
    next_output_index: u32,
    text: TextItemState,
    reasoning: ReasoningItemState,
    inline_think: InlineThinkState,
    tools: BTreeMap<usize, ToolCallState>,
    /// 整段缓冲时等全批校验通过再分配 ID、发布工具事件和写入签名缓存。
    hold_tools: bool,
    conflicting_tool_fragments: bool,
    output_items: Vec<(u32, Value)>,
    latest_usage: Option<Value>,
    /// 上游原始 usage，逐块合并：Anthropic 的输入在 message_start、输出在 message_delta 里分开到。
    upstream_usage: Option<Value>,
    final_response_usage: Option<crate::request_log::FinalResponseUsage>,
    /// 进行 web search 后再请求模型时，二段 usage 需要累加到这一段之上。
    usage_baseline: Option<Value>,
    turn_usage: Option<Value>,
    finish_reason: Option<String>,
    /// 上游拒绝说明（delta.refusal），issue #3301：结束时透给用户。
    refusal: Option<String>,
    tool_context: CodexToolContext,
    original_request: Option<Value>,
    /// 上游响应正常结束后附加到 completed response 对象的机器可读元数据。
    response_metadata: Option<Value>,
    /// 是否为缺 `phase` 的助手消息补阶段标记（#2659），构造时固定，避免并发请求互相污染。
    fill_message_phase: bool,
}

impl Default for ChatSseState {
    fn default() -> Self {
        Self {
            response_started: false,
            completed: false,
            response_id: "resp_compat".to_string(),
            final_response_id: None,
            model: String::new(),
            created_at: 0,
            next_output_index: 0,
            text: TextItemState::default(),
            reasoning: ReasoningItemState::default(),
            inline_think: InlineThinkState::default(),
            tools: BTreeMap::new(),
            hold_tools: false,
            conflicting_tool_fragments: false,
            output_items: Vec::new(),
            latest_usage: None,
            upstream_usage: None,
            final_response_usage: None,
            usage_baseline: None,
            turn_usage: None,
            finish_reason: None,
            refusal: None,
            tool_context: CodexToolContext::default(),
            original_request: None,
            response_metadata: None,
            fill_message_phase: message_phase_fill_enabled(),
        }
    }
}

impl ChatSseState {
    fn with_request(original_request: &Value) -> Self {
        Self::with_request_and_web_search(original_request, false)
    }

    fn with_request_and_web_search(
        original_request: &Value,
        execute_web_search: bool,
    ) -> Self {
        let tool_context = chat_tool_projection(original_request, execute_web_search).context;
        // 工具投影完成后，流式转换只需在响应里回填这些字段。
        let mut fields = json!({});
        copy_response_request_fields(&mut fields, Some(original_request));
        Self {
            tool_context,
            original_request: Some(fields),
            ..Self::default()
        }
    }

    fn handle_chat_chunk_into(&mut self, chunk: &Value, output: &mut String) {
        if let Some(id) = chunk.get("id").and_then(Value::as_str) {
            self.response_id = response_id_from_chat_id(Some(id));
        }
        if let Some(model) = chunk.get("model").and_then(Value::as_str) {
            if !model.is_empty() {
                self.model = model.to_string();
            }
        }
        if let Some(created) = chunk.get("created").and_then(Value::as_u64) {
            self.created_at = created;
        }
        self.ensure_response_started_into(output);

        if let Some(usage) = chunk.get("usage").filter(|value| !value.is_null()) {
            // 先把增量 usage 合并到 upstream_usage，再据此计算 current_usage：
            // Anthropic 流式在 message_start 给 input/cache、message_delta 只给 output，
            // 合并后去掉陈旧的局部 total_tokens 重新计算，避免 response.completed 的 input/cached 被清零。
            match (self.upstream_usage.as_mut(), usage.as_object()) {
                (Some(Value::Object(merged)), Some(fields)) => {
                    merged.extend(fields.iter().map(|(key, value)| (key.clone(), value.clone())));
                    merged.remove("total_tokens");
                }
                _ => self.upstream_usage = Some(usage.clone()),
            }
            let current_usage = chat_usage_to_responses_usage(self.upstream_usage.as_ref());
            if let Some(Value::Object(merged)) = self.upstream_usage.as_mut()
                && merged.get("total_tokens").is_none()
                && let Some(total) = current_usage.get("total_tokens")
            {
                merged.insert("total_tokens".to_string(), total.clone());
            }
            // latest_usage 只保留最近一轮上游请求：response.completed 与
            // context_usage 锚点都把它当作“当前上下文”解读。跨轮真实累计
            // 单独记录到 turn_usage，供计费诊断观测。
            self.latest_usage = Some(current_usage.clone());
            self.turn_usage = Some(match self.usage_baseline.as_ref() {
                Some(base_usage) => merge_responses_usage(base_usage, &current_usage),
                None => current_usage,
            });
        }

        let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            return;
        };

        if let Some(delta) = choice.get("delta") {
            if let Some(reasoning) = chat_delta_reasoning_text(delta) {
                self.push_reasoning_delta_into(&reasoning, output);
            }

            if let Some(content) = delta.get("content") {
                if let Some(text) = content.as_str() {
                    if !text.is_empty() {
                        self.push_content_delta_into(text, output);
                    }
                } else if let Some(parts) = content.as_array() {
                    for part in parts {
                        if let Some(thought) = chat_content_part_thought_text(part) {
                            self.push_reasoning_delta_into(&thought, output);
                        } else if let Some(text) = part.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            self.push_content_delta_into(text, output);
                        }
                    }
                }
            }

            if let Some(refusal) = delta.get("refusal").and_then(Value::as_str) {
                if !refusal.is_empty() {
                    self.refusal
                        .get_or_insert_with(String::new)
                        .push_str(refusal);
                }
            }

            if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array)
                && !tool_calls.is_empty()
            {
                self.flush_inline_think_at_boundary_into(output);
                self.finalize_reasoning_into(output);
                for (position, tool_call) in tool_calls.iter().enumerate() {
                    self.push_tool_call_delta_into(tool_call, position, output);
                }
                // 遇到工具后的正文属于新的消息，不能复用已结束的文本项或推理项。
                self.finalize_text_into(output);
            } else if self.hold_tools
                && let Some(function) = delta.get("function_call").filter(|value| value.is_object())
            {
                let call = json!({"id": function["id"], "function": function});
                self.push_tool_call_delta_into(&call, 0, output);
            }
        }

        if let Some(finish_reason) = choice.get("finish_reason").and_then(Value::as_str)
            && !finish_reason.trim().is_empty()
        {
            self.finish_reason = Some(finish_reason.to_string());
        }
    }

    fn push_content_delta_into(&mut self, delta: &str, output: &mut String) {
        if self.inline_think.plain {
            self.finalize_reasoning_into(output);
            self.push_text_delta_into(delta, output);
            return;
        }
        self.inline_think.push(delta);
        for text in std::mem::take(&mut self.inline_think.blocks) {
            self.finalize_reasoning_into(output);
            self.push_reasoning_delta_into(&text, output);
            self.finalize_reasoning_into(output);
        }
        if self.inline_think.plain {
            let text = self.inline_think.remainder().to_string();
            self.inline_think.buffer.clear();
            if !text.is_empty() {
                self.finalize_reasoning_into(output);
                self.push_text_delta_into(&text, output);
            }
        }
    }

    fn flush_inline_think_at_boundary_into(&mut self, output: &mut String) {
        let prefix = std::mem::take(&mut self.inline_think);
        let text = prefix.remainder();
        if text.is_empty() { return; }
        // 沿用 Chat 对截断思考的处理，不能把未完成的推理误报成答案。
        if prefix.unclosed() {
            let reasoning = inline_reasoning::strip_open_tag(text).trim();
            if !reasoning.is_empty() {
                self.push_reasoning_delta_into(reasoning, output);
                self.finalize_reasoning_into(output);
            }
        } else {
            self.finalize_reasoning_into(output);
            self.push_text_delta_into(text, output);
        }
    }

    fn ensure_response_started_into(&mut self, output: &mut String) {
        if self.response_started {
            return;
        }
        self.response_started = true;
        push_sse(
            output,
            "response.created",
            json!({
                "type": "response.created",
                "response": self.base_response("in_progress", Vec::new())
            }),
        );
        push_sse(
            output,
            "response.in_progress",
            json!({
                "type": "response.in_progress",
                "response": self.base_response("in_progress", Vec::new())
            }),
        );
    }

    fn push_reasoning_delta_into(&mut self, delta: &str, output: &mut String) {
        if !self.reasoning.added || self.reasoning.done {
            // 流式响应里正文后再次穿插思考（Gemini 3.8 等混合分片）时，先收尾当前文本项，
            // 避免后续思考项与未闭合文本项交错输出。
            self.finalize_text_into(output);
            let output_index = self.next_output_index();
            let item_id = if self.reasoning.done {
                self.reasoning = ReasoningItemState::default();
                format!("rs_{}_{output_index}", self.response_id)
            } else {
                format!("rs_{}", self.response_id)
            };
            self.reasoning.output_index = Some(output_index);
            self.reasoning.item_id = item_id.clone();
            self.reasoning.added = true;

            push_sse(
                output,
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": output_index,
                    "item": {
                        "id": item_id,
                        "type": "reasoning",
                        "status": "in_progress",
                        "reasoning_content": "",
                        "summary": []
                    }
                }),
            );
            push_sse(
                output,
                "response.reasoning_summary_part.added",
                json!({
                    "type": "response.reasoning_summary_part.added",
                    "item_id": self.reasoning.item_id,
                    "output_index": output_index,
                    "summary_index": 0,
                    "part": { "type": "summary_text", "text": "" }
                }),
            );
        }

        self.reasoning.text.push_str(delta);
        let output_index = self.reasoning.output_index.unwrap_or(0);
        push_sse(
            output,
            "response.reasoning_summary_text.delta",
            json!({
                "type": "response.reasoning_summary_text.delta",
                "item_id": self.reasoning.item_id,
                "output_index": output_index,
                "summary_index": 0,
                "delta": delta
            }),
        );
    }

    fn push_text_delta_into(&mut self, delta: &str, output: &mut String) {
        if !self.text.added || self.text.done {
            let output_index = self.next_output_index();
            let item_id = if self.text.done {
                self.text = TextItemState::default();
                format!("msg_{}_{output_index}", response_id_body(&self.response_id))
            } else {
                format!("msg_{}", response_id_body(&self.response_id))
            };
            self.text.output_index = Some(output_index);
            self.text.item_id = item_id.clone();
            self.text.added = true;
            push_sse(
                output,
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": output_index,
                    "item": {
                        "id": item_id,
                        "type": "message",
                        "status": "in_progress",
                        "role": "assistant",
                        "content": []
                    }
                }),
            );
            push_sse(
                output,
                "response.content_part.added",
                json!({
                    "type": "response.content_part.added",
                    "item_id": self.text.item_id,
                    "output_index": output_index,
                    "content_index": 0,
                    "part": { "type": "output_text", "text": "", "annotations": [] }
                }),
            );
        }

        self.text.text.push_str(delta);
        let output_index = self.text.output_index.unwrap_or(0);
        push_sse(
            output,
            "response.output_text.delta",
            json!({
                "type": "response.output_text.delta",
                "item_id": self.text.item_id,
                "output_index": output_index,
                "content_index": 0,
                "delta": delta
            }),
        );
    }

    fn push_tool_call_delta_into(&mut self, tool_call: &Value, position: usize, output: &mut String) {
        let fallback = if self.hold_tools { position } else { 0 };
        let chat_index = tool_call.get("index").and_then(Value::as_u64)
            .map(|index| index as usize).unwrap_or(fallback);
        let id_delta = tool_call
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let function = tool_call.get("function").unwrap_or(&Value::Null);
        let name_delta = function
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string);
        let args_delta = match function.get("arguments") {
            Some(Value::String(text)) => text.clone(),
            Some(value) if self.hold_tools && !value.is_null() => value.to_string(),
            _ => String::new(),
        };

        let mut should_add = false;
        let mut output_index = None;
        let mut item_id = String::new();
        let mut pending_arguments = String::new();

        {
            let state = self.tools.entry(chat_index).or_default();
            // 同一个 index 的不同工具不能拼成一个可执行调用。空值和相同的重发片段仍可继续。
            if self.hold_tools && (
                id_delta.as_ref().is_some_and(|id| !id.trim().is_empty() && !state.call_id.is_empty() && id != &state.call_id)
                || name_delta.as_ref().is_some_and(|name| !name.is_empty() && !state.name.is_empty() && name != &state.name)
            ) {
                self.conflicting_tool_fragments = true;
                return;
            }
            if state.call_id.is_empty()
                && let Some(id) = id_delta.as_deref().filter(|id| !id.trim().is_empty())
            {
                // Some providers repeat a streamed tool call with an empty id.
                // The first non-empty id is the stable identity for this call.
                state.call_id = id.to_string();
            }
            // 流式场景下 thought_signature/extra_content 通常随首个分片到达，
            // 此时 call_id 已就位；按 call_id 记住，供下一轮回传（issue #332/#1012）。
            if self.hold_tools {
                if let Some(extra) = tool_call_extra_content(tool_call) {
                    state.pending_extra_content = Some(extra);
                }
            } else if !state.call_id.is_empty() {
                remember_tool_call_extra_content(&state.call_id, tool_call);
            }
            if let Some(name) = name_delta {
                if !name.is_empty() {
                    state.name = name;
                }
            }
            if !args_delta.is_empty() {
                state.arguments.push_str(&args_delta);
            }
            if self.hold_tools {
                return;
            }

            // Custom tool output items must use the `ctc_` ID namespace. Some
            // Chat Completions providers send the call ID before the function
            // name, so wait for the name when the request includes custom tools
            // instead of emitting a provisional `function_call` with an `fc_`
            // ID that cannot later be replayed as a `custom_tool_call`.
            let waiting_for_custom_tool_name =
                self.tool_context.has_custom_tools && state.name.is_empty();
            if !state.added
                && (!state.call_id.is_empty() || !state.name.is_empty())
                && !waiting_for_custom_tool_name
            {
                should_add = true;
                pending_arguments = state.arguments.clone();
            } else if state.added {
                output_index = state.output_index;
                item_id = state.item_id.clone();
            }
        }

        if should_add {
            let assigned = self.next_output_index();
            let state = self.tools.get_mut(&chat_index).expect("tool state exists");
            state.added = true;
            if state.call_id.is_empty() {
                state.call_id = format!("call_{chat_index}");
            }
            if state.name.is_empty() {
                state.name = "unknown_tool".to_string();
            }
            state.output_index = Some(assigned);
            state.item_id = tool_call_item_id(&state.call_id, &state.name, &self.tool_context);
            let added_item = tool_call_added_item(state, assigned, &self.tool_context);
            push_sse(output, "response.output_item.added", added_item);
            if !pending_arguments.is_empty() {
                push_tool_call_delta_sse(
                    output,
                    state,
                    assigned,
                    &pending_arguments,
                    &self.tool_context,
                );
            }
        } else if !args_delta.is_empty() {
            if let Some(output_index) = output_index {
                let state = ToolCallState {
                    output_index: Some(output_index),
                    item_id,
                    name: self
                        .tools
                        .get(&chat_index)
                        .map(|state| state.name.clone())
                        .unwrap_or_default(),
                    call_id: self
                        .tools
                        .get(&chat_index)
                        .map(|state| state.call_id.clone())
                        .unwrap_or_default(),
                    ..ToolCallState::default()
                };
                push_tool_call_delta_sse(
                    output,
                    &state,
                    output_index,
                    &args_delta,
                    &self.tool_context,
                );
            }
        }
    }

    fn finalize_into(&mut self, output: &mut String) {
        if self.completed {
            return;
        }
        self.ensure_response_started_into(output);
        self.flush_inline_think_at_boundary_into(output);
        self.finalize_reasoning_into(output);
        self.finalize_text_into(output);
        self.finalize_tools_into(output);

        if self
            .output_items
            .iter()
            .any(|(_, item)| invalid_web_search_output_item(item))
        {
            let mut response = self.base_response("failed", self.completed_output_items());
            response["error"] = json!({
                "type": "invalid_upstream_tool_call",
                "message": "Chat 上游返回了未执行的原生 web_search 调用，请使用客户端搜索工具"
            });
            copy_response_request_fields(&mut response, self.original_request.as_ref());
            push_sse(
                output,
                "response.failed",
                json!({
                    "type": "response.failed",
                    "response": response
                }),
            );
            self.completed = true;
            return;
        }

        let finish_reason = self.finish_reason.as_deref();
        let output_items = self.completed_output_items();
        // issue #3301：上游拒绝、或只输出了思考就用满输出上限时，发 completed 会被 Codex
        // 当正常结束，这一轮静默无输出。改发 response.failed + invalid_prompt：Codex 原样显示
        // message 且不重试。不用 response.incomplete：Codex 把它当可重试的流错误，会重放这一轮。
        // 截断但已有正文或工具调用时照旧 completed（status incomplete），已产出的内容照常显示。
        let produced_answer = output_items
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) != Some("reasoning"));
        let failure_message = match finish_reason {
            Some("content_filter") => Some(content_filter_message(self.refusal.as_deref())),
            Some("length") if !produced_answer => Some(LENGTH_WITHOUT_ANSWER_MESSAGE.to_string()),
            _ => None,
        };
        let status = if failure_message.is_some() {
            "failed"
        } else {
            response_status(finish_reason)
        };
        let mut response = self.base_response(status, output_items);
        if status == "incomplete" {
            response["incomplete_details"] = json!({ "reason": "max_output_tokens" });
        }
        if let Some(message) = failure_message {
            response["error"] = json!({ "code": "invalid_prompt", "message": message });
        }
        copy_response_request_fields(&mut response, self.original_request.as_ref());
        if let Some(metadata) = self.response_metadata.take() {
            append_response_metadata(&mut response, metadata);
        }
        self.final_response_usage = crate::request_log::converted_final_response_usage(
            &response,
            self.upstream_usage.as_ref().and_then(crate::request_log::usage_from_usage_value),
        );
        let event_name = if status == "failed" {
            "response.failed"
        } else {
            "response.completed"
        };
        push_sse(
            output,
            event_name,
            json!({
                "type": event_name,
                "response": response
            }),
        );
        output.push_str("data: [DONE]\n\n");
        self.completed = true;
    }

    fn complete_web_search_calls_into(&mut self, output: &mut String, status: &str) {
        self.complete_web_search_calls_with_error_into(output, status, None);
    }

    fn complete_web_search_calls_with_error_into(
        &mut self,
        output: &mut String,
        status: &str,
        error: Option<&Value>,
    ) {
        let keys: Vec<usize> = self.tools.keys().copied().collect();
        for key in keys {
            if self.tools.get(&key).map(|state| state.done).unwrap_or(true) {
                continue;
            }
            // 混合调用场景下 self.tools 同时持有 web_search 与客户端工具
            // （apply_patch 等）。这里只收敛服务端 web_search_call；客户端工具
            // 保持未完成状态，由 finish()/fail() 里的 finalize_tools_into /
            // complete_streamed_tool_calls_into 按原类型（custom_tool_call /
            // function_call）收敛，避免被错误序列化成 web_search_call 后客户端
            // 丢失可执行的工具项。判定必须与 tool_call_added_item /
            // response_tool_call_item 使用同一谓词，保证 added 与 done 的 item
            // 类型一致。
            let is_web_search = self
                .tools
                .get(&key)
                .map(|state| self.tool_context.is_builtin_web_search_proxy(&state.name))
                .unwrap_or(false);
            if !is_web_search {
                continue;
            }
            let output_index = match self.tools.get(&key).and_then(|state| state.output_index) {
                Some(index) => index,
                None => self.next_output_index(),
            };
            let state = self.tools.get_mut(&key).expect("tool state exists");
            if state.output_index.is_none() {
                state.output_index = Some(output_index);
            }
            let mut item = json!({
                "id": web_search_item_id(&state.call_id),
                "type": "web_search_call",
                "status": status,
                "call_id": state.call_id,
                "action": web_search_action_from_arguments(&state.arguments)
            });
            if let Some(error) = error {
                item["error"] = error.clone();
            }
            state.done = true;
            self.output_items.push((output_index, item.clone()));
            push_sse(
                output,
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": item
                }),
            );
        }
    }

    fn push_web_search_results_into(
        &mut self,
        output: &mut String,
        outputs: &[crate::web_search::WebSearchToolOutput],
    ) {
        self.ensure_response_started_into(output);
        self.flush_inline_think_at_boundary_into(output);
        self.finalize_reasoning_into(output);
        self.finalize_text_into(output);

        let text = outputs
            .iter()
            .map(|search_output| search_output.summary.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let output_index = self.next_output_index();
        let item_id = format!(
            "rs_{}_web_search_results",
            response_id_body(&self.response_id)
        );
        let item = json!({
            "id": item_id,
            "type": "reasoning",
            "reasoning_content": text,
            "summary": [{ "type": "summary_text", "text": text }]
        });

        push_sse(
            output,
            "response.output_item.added",
            json!({
                "type": "response.output_item.added",
                "output_index": output_index,
                "item": {
                    "id": item_id,
                    "type": "reasoning",
                    "status": "in_progress",
                    "reasoning_content": "",
                    "summary": []
                }
            }),
        );
        push_sse(
            output,
            "response.reasoning_summary_part.added",
            json!({
                "type": "response.reasoning_summary_part.added",
                "item_id": item_id,
                "output_index": output_index,
                "summary_index": 0,
                "part": { "type": "summary_text", "text": "" }
            }),
        );
        push_sse(
            output,
            "response.reasoning_summary_text.delta",
            json!({
                "type": "response.reasoning_summary_text.delta",
                "item_id": item_id,
                "output_index": output_index,
                "summary_index": 0,
                "delta": text
            }),
        );
        push_sse(
            output,
            "response.reasoning_summary_text.done",
            json!({
                "type": "response.reasoning_summary_text.done",
                "item_id": item_id,
                "output_index": output_index,
                "summary_index": 0,
                "text": text
            }),
        );
        push_sse(
            output,
            "response.reasoning_summary_part.done",
            json!({
                "type": "response.reasoning_summary_part.done",
                "item_id": item_id,
                "output_index": output_index,
                "summary_index": 0,
                "part": { "type": "summary_text", "text": text }
            }),
        );
        push_sse(
            output,
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": output_index,
                "item": item
            }),
        );
        self.output_items.push((output_index, item));
    }

    fn finalize_reasoning_into(&mut self, output: &mut String) {
        if !self.reasoning.added || self.reasoning.done {
            return;
        }
        let output_index = self.reasoning.output_index.unwrap_or(0);
        let item = json!({
            "id": self.reasoning.item_id,
            "type": "reasoning",
            "reasoning_content": self.reasoning.text,
            "summary": [{ "type": "summary_text", "text": self.reasoning.text }]
        });
        self.output_items.push((output_index, item.clone()));
        self.reasoning.done = true;
        push_sse(
            output,
            "response.reasoning_summary_text.done",
            json!({
                "type": "response.reasoning_summary_text.done",
                "item_id": self.reasoning.item_id,
                "output_index": output_index,
                "summary_index": 0,
                "text": self.reasoning.text
            }),
        );
        push_sse(
            output,
            "response.reasoning_summary_part.done",
            json!({
                "type": "response.reasoning_summary_part.done",
                "item_id": self.reasoning.item_id,
                "output_index": output_index,
                "summary_index": 0,
                "part": { "type": "summary_text", "text": self.reasoning.text }
            }),
        );
        push_sse(
            output,
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": output_index,
                "item": item
            }),
        );
    }

    fn finalize_text_into(&mut self, output: &mut String) {
        if !self.text.added || self.text.done {
            return;
        }
        let output_index = self.text.output_index.unwrap_or(0);
        // 文本在整段流结束时才收尾，此时已知本响应有没有工具调用：没有工具调用时
        // 它就是本轮最终回答，Codex 桌面端据此折叠前面的过程（issue #2659）。
        let mut item = json!({
            "id": self.text.item_id,
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": self.text.text, "annotations": [] }]
        });
        if self.fill_message_phase {
            item["phase"] = json!(filled_message_phase(&self.text.text, !self.tools.is_empty()));
        }
        self.output_items.push((output_index, item.clone()));
        self.text.done = true;
        push_sse(
            output,
            "response.output_text.done",
            json!({
                "type": "response.output_text.done",
                "item_id": self.text.item_id,
                "output_index": output_index,
                "content_index": 0,
                "text": self.text.text
            }),
        );
        push_sse(
            output,
            "response.content_part.done",
            json!({
                "type": "response.content_part.done",
                "item_id": self.text.item_id,
                "output_index": output_index,
                "content_index": 0,
                "part": { "type": "output_text", "text": self.text.text, "annotations": [] }
            }),
        );
        push_sse(
            output,
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": output_index,
                "item": item
            }),
        );
    }

    fn finalize_tools_into(&mut self, output: &mut String) {
        let keys: Vec<usize> = self.tools.keys().copied().collect();
        for key in keys {
            if self.tools.get(&key).map(|state| state.done).unwrap_or(true) {
                continue;
            }
            if self
                .tools
                .get(&key)
                .map(|state| !state.added && !state.done)
                .unwrap_or(false)
            {
                let assigned = self.next_output_index();
                let state = self.tools.get_mut(&key).expect("tool state exists");
                state.added = true;
                if state.call_id.is_empty() {
                    state.call_id = format!("call_{key}");
                }
                if state.name.is_empty() {
                    state.name = "unknown_tool".to_string();
                }
                state.output_index = Some(assigned);
                state.item_id = tool_call_item_id(&state.call_id, &state.name, &self.tool_context);
                let added_item = tool_call_added_item(state, assigned, &self.tool_context);
                push_sse(output, "response.output_item.added", added_item);
                if self.hold_tools {
                    if let Some(extra) = state.pending_extra_content.take()
                        && let Ok(mut cache) = tool_call_extra_content_cache().lock()
                    {
                        cache.remember(&state.call_id, extra);
                    }
                    push_tool_call_delta_sse(output, state, assigned, &state.arguments, &self.tool_context);
                }
            }

            let state = self.tools.get_mut(&key).expect("tool state exists");
            let output_index = state.output_index.unwrap_or(0);
            let item = tool_call_done_item(state, &self.tool_context);
            state.done = true;
            self.output_items.push((output_index, item.clone()));
            if !state.final_input_event_sent {
                push_tool_call_done_sse(output, state, output_index, &self.tool_context);
                state.final_input_event_sent = true;
            }
            push_sse(
                output,
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": item
                }),
            );
        }
    }

    fn complete_streamed_tool_calls_into(&mut self, output: &mut String, status: &str) {
        self.ensure_response_started_into(output);
        let keys: Vec<usize> = self.tools.keys().copied().collect();
        for key in keys {
            if self.tools.get(&key).map(|state| state.done).unwrap_or(true) {
                continue;
            }
            if self
                .tools
                .get(&key)
                .map(|state| !state.added && !state.done)
                .unwrap_or(false)
            {
                let assigned = self.next_output_index();
                let state = self.tools.get_mut(&key).expect("tool state exists");
                state.added = true;
                if state.call_id.is_empty() {
                    state.call_id = format!("call_{key}");
                }
                if state.name.is_empty() {
                    state.name = "unknown_tool".to_string();
                }
                state.output_index = Some(assigned);
                state.item_id = tool_call_item_id(&state.call_id, &state.name, &self.tool_context);
                let added_item = tool_call_added_item(state, assigned, &self.tool_context);
                push_sse(output, "response.output_item.added", added_item);
            }

            let state = self.tools.get_mut(&key).expect("tool state exists");
            let output_index = state.output_index.unwrap_or(0);
            if !state.final_input_event_sent {
                push_tool_call_done_sse(output, state, output_index, &self.tool_context);
                state.final_input_event_sent = true;
            }
            let item = if status == "failed" {
                tool_call_failed_item(state, &self.tool_context)
            } else {
                tool_call_done_item(state, &self.tool_context)
            };
            state.done = true;
            self.output_items.push((output_index, item.clone()));
            push_sse(
                output,
                "response.output_item.done",
                json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": item
                }),
            );
        }
    }

    fn failed_into(&mut self, output: &mut String, message: String, error_type: Option<String>) {
        self.failed_with_code(output, message, error_type, None);
    }

    fn failed_with_code(&mut self, output: &mut String, message: String, error_type: Option<String>, code: Option<&str>) {
        if self.hold_tools {
            self.tools.clear();
            self.conflicting_tool_fragments = false;
            self.flush_inline_think_at_boundary_into(output);
            self.finalize_reasoning_into(output);
            self.finalize_text_into(output);
        }
        if !self.completed {
            self.complete_streamed_tool_calls_into(output, "failed");
        }
        self.completed = true;
        let mut error = json!({ "message": message });
        if let Some(error_type) = error_type.filter(|value| !value.is_empty()) {
            // Responses 客户端按 code 读取断流原因，保留旧的 type 供兼容客户端使用。
            if matches!(error_type.as_str(), STREAM_INCOMPLETE_CODE | "stream_error" | "insufficient_system_resource") {
                error["code"] = json!(error_type);
            }
            error["type"] = json!(error_type);
        }
        if let Some(code) = code {
            error["code"] = json!(code);
        }
        let mut response = self.base_response("failed", self.completed_output_items());
        response["error"] = error;
        push_sse(
            output,
            "response.failed",
            json!({
                "type": "response.failed",
                "response": response
            }),
        );
    }

    fn parsed_chat_response(&self) -> crate::web_search::ParsedChatResponse {
        let mut message = json!({
            "role": "assistant",
            "content": self.text.text
        });
        if !self.reasoning.text.is_empty() {
            message["reasoning_content"] = json!(self.reasoning.text);
        }
        if !self.tools.is_empty() {
            let tool_calls = self
                .tools
                .values()
                .map(|state| {
                    json!({
                        "id": state.call_id,
                        "type": "function",
                        "function": {
                            "name": state.name,
                            "arguments": state.arguments
                        }
                    })
                })
                .collect::<Vec<_>>();
            message["tool_calls"] = json!(tool_calls);
        }
        crate::web_search::ParsedChatResponse {
            id: self.response_id.clone(),
            model: self.model.clone(),
            message,
            finish_reason: self.finish_reason.clone(),
            usage: self.latest_usage.clone(),
        }
    }

    fn pause_for_web_search_into(&mut self, output: &mut String) {
        self.ensure_response_started_into(output);
        self.flush_inline_think_at_boundary_into(output);
        self.finalize_reasoning_into(output);
        self.finalize_text_into(output);
        let keys: Vec<usize> = self.tools.keys().copied().collect();
        for key in keys {
            if let Some(state) = self.tools.get_mut(&key) {
                if state.added && !state.done {
                    let output_index = state.output_index.unwrap_or(0);
                    push_tool_call_done_sse(output, state, output_index, &self.tool_context);
                    state.final_input_event_sent = true;
                }
            }
        }
    }

    fn resume_after_web_search(&mut self, first_response_id: &str) {
        self.final_response_id = Some(first_response_id.to_string());
        self.response_id = format!("{first_response_id}_followup");
        self.completed = false;
        self.text = TextItemState::default();
        self.reasoning = ReasoningItemState::default();
        self.inline_think = InlineThinkState::default();
        self.tools.clear();
        self.finish_reason = None;
        self.usage_baseline = self.turn_usage.clone();
        self.latest_usage = None;
        self.upstream_usage = None;
    }

    fn completed_output_items(&self) -> Vec<Value> {
        let mut output_items = self.output_items.clone();
        output_items.sort_by_key(|(output_index, _)| *output_index);
        output_items.into_iter().map(|(_, item)| item).collect()
    }

    fn base_response(&self, status: &str, output: Vec<Value>) -> Value {
        json!({
            "id": self.final_response_id.as_deref().unwrap_or(&self.response_id),
            "object": "response",
            "created_at": self.created_at,
            "status": status,
            "model": self.model,
            "output": output,
            "usage": self.latest_usage.clone().unwrap_or_else(default_responses_usage)
        })
    }

    fn next_output_index(&mut self) -> u32 {
        let index = self.next_output_index;
        self.next_output_index += 1;
        index
    }
}

/// 旧缓冲区已经检查过，只回看可能跨块的 LF / CRLF 分隔符（最长 \n\r\n）。
/// 用字节偏移查找，切字符串只在换行后进行。整批处理后一次移走前缀，避免每帧搬运余下正文。
fn consume_sse_blocks(buffer: &mut String, previous: usize, mut visit: impl FnMut(&str) -> bool) {
    let mut start = 0;
    let resume = previous.saturating_sub(2);
    while let Some(end) = next_sse_boundary(buffer.as_bytes(), start.max(resume)) {
        let block = buffer[start..end].trim_end_matches(['\r', '\n']);
        start = end;
        if !block.trim().is_empty() && !visit(block) { break; }
    }
    if start > 0 { buffer.drain(..start); }
}

fn chat_delta_reasoning_text(delta: &Value) -> Option<String> {
    extract_reasoning_field_text(delta)
}

fn extract_chat_sse_error(value: &Value) -> (String, Option<String>) {
    let error = value.get("error").unwrap_or(value);
    let message = error
        .as_str()
        .map(ToString::to_string)
        .or_else(|| {
            error
                .get("message")
                .or_else(|| error.get("detail"))
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| error.to_string());
    let error_type = error
        .get("type")
        .or_else(|| error.get("code"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    (message, error_type)
}

pub(crate) fn http_status_line(status: u16) -> String {
    match status {
        200 => "200 OK".to_string(),
        400 => "400 Bad Request".to_string(),
        401 => "401 Unauthorized".to_string(),
        403 => "403 Forbidden".to_string(),
        404 => "404 Not Found".to_string(),
        429 => "429 Too Many Requests".to_string(),
        500 => "500 Internal Server Error".to_string(),
        502 => "502 Bad Gateway".to_string(),
        503 => "503 Service Unavailable".to_string(),
        _ => format!("{status} Upstream"),
    }
}

/// 网关里的上游失败（#2741）：Codex 只显示错误消息，池里有好几家时看不出是哪一家、
/// 哪个模型、什么状态码出的错。在消息末尾补上这些；`type` / `code` 不动——Codex 按它们
/// 判断重试与提示文案。没有路由信息（请求没发到任何上游）时不改。
pub fn annotate_gateway_upstream_error(
    error: &mut Value,
    status_code: u16,
    trace: Option<&crate::request_log::RequestTrace>,
) {
    let Some(trace) = trace else {
        return;
    };
    let relay = if trace.relay_name.trim().is_empty() {
        trace.relay_id.trim()
    } else {
        trace.relay_name.trim()
    };
    if relay.is_empty() {
        return;
    }
    let mut origin = format!("网关上游：{relay}");
    if !trace.upstream_model.trim().is_empty() {
        origin.push_str(&format!(" · 模型 {}", trace.upstream_model.trim()));
    }
    if !trace.wire_api.trim().is_empty() {
        origin.push_str(&format!(" · {}", trace.wire_api.trim()));
    }
    origin.push_str(&format!(" · HTTP {status_code}"));
    let Some(object) = error.get_mut("error").and_then(Value::as_object_mut) else {
        return;
    };
    let message = object
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let annotated = if message.is_empty() {
        origin
    } else {
        format!("{message}（{origin}）")
    };
    object.insert("message".to_string(), Value::String(annotated));
}

/// 请求日志里记的上游错误：状态码、类型 / code、提取出的消息，外加响应体原文预览（#2741）。
/// 提取出的消息可能只是一句概括（Google 系错误的 details、中转附带的说明都在别的字段里），
/// 日志里留一份原文才能定位；只进本地请求日志，不发给客户端。
pub fn upstream_error_log_text(status_code: u16, error: &Value, body: &[u8]) -> String {
    let inner = error.get("error").unwrap_or(error);
    let mut text = format!("HTTP {status_code}");
    for key in ["type", "code"] {
        if let Some(value) = inner.get(key).and_then(Value::as_str).filter(|value| !value.is_empty()) {
            text.push_str(&format!(" · {key}={value}"));
        }
    }
    let message = inner.get("message").and_then(Value::as_str).unwrap_or_default().trim();
    if !message.is_empty() {
        text.push_str(&format!("：{message}"));
    }
    let raw = truncate_error_preview(String::from_utf8_lossy(body).trim());
    if !raw.is_empty() && !message.contains(raw.as_str()) {
        text.push_str(&format!("\n上游原文：{raw}"));
    }
    text
}

pub fn responses_error_from_upstream(status_code: u16, content_type: &str, body: &[u8]) -> Value {
    let (message, error_type, code, param) = upstream_error_parts(status_code, content_type, body);
    let mut error = json!({
        "message": message,
        "type": error_type.unwrap_or_else(|| "upstream_error".to_string()),
    });
    if let Some(code) = code {
        error["code"] = json!(code);
    }
    if let Some(param) = param {
        error["param"] = json!(param);
    }
    json!({ "error": error })
}

pub(crate) fn upstream_error_parts(
    status_code: u16,
    content_type: &str,
    body: &[u8],
) -> (String, Option<String>, Option<String>, Option<String>) {
    if content_type.to_ascii_lowercase().contains("json") {
        if let Ok(value) = serde_json::from_slice::<Value>(body) {
            // Gemini 的 OpenAI 兼容端点把错误包在单元素数组里：`[{"error":{...}}]`（#2741）。
            // 不拆开时整段数组被当成消息、类型与状态码都丢了，看不出是哪种错误。
            let value = match value {
                Value::Array(mut items) if items.len() == 1 && items[0].is_object() => {
                    items.remove(0)
                }
                other => other,
            };
            let wrapped = value.get("error").is_some_and(Value::is_object);
            let error = value.get("error").unwrap_or(&value);
            let message = error
                .get("message")
                .or_else(|| error.get("detail"))
                .or_else(|| error.get("error"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| truncate_error_preview(&value.to_string()));
            // Google 系错误没有 type，用 `status`（如 INVALID_ARGUMENT）补上；
            // 只认 `error` 对象里的，免得把顶层 `{"status":"failed"}` 这类包装误当类型。
            let error_type = error
                .get("type")
                .or_else(|| error.get("error_type"))
                .or_else(|| wrapped.then(|| error.get("status")).flatten())
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let code = error.get("code").and_then(|value| {
                value
                    .as_str()
                    .map(ToString::to_string)
                    .or_else(|| value.as_i64().map(|number| number.to_string()))
            });
            let param = error
                .get("param")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            return (message, error_type, code, param);
        }
    }

    // #3879：只对 413 把 nginx / openresty 一类的 HTML 错误页摘成一句话（如
    // `413 Request Entity Too Large (openresty)`），其它状态码的 HTML 原样保留。
    if status_code == 413
        && let Some(summary) = payload_too_large_html_summary(content_type, body)
    {
        return (summary, None, Some(status_code.to_string()), None);
    }

    let preview = truncate_error_preview(&String::from_utf8_lossy(body));
    let message = if preview.trim().is_empty() {
        format!("Upstream returned HTTP {status_code}")
    } else {
        preview
    };
    (message, None, Some(status_code.to_string()), None)
}

/// 从 HTML 错误页里取 `<title>`（没有就 `<h1>`）和最后一个纯文本 `<center>`（nginx 的服务器标识）。
/// 不是 HTML 或什么都取不到时返回 None。
fn payload_too_large_html_summary(content_type: &str, body: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(&body[..body.len().min(PAYLOAD_TOO_LARGE_BODY_LIMIT)]);
    let lower = text.to_ascii_lowercase();
    let head = lower.trim_start();
    let is_html = content_type.to_ascii_lowercase().contains("text/html")
        || head.starts_with("<html")
        || head.starts_with("<!doctype");
    if !is_html {
        return None;
    }
    // 转小写只改 ASCII，字节偏移与原文一一对应。
    let inner_texts = |tag: &str| -> Vec<String> {
        let open = format!("<{tag}");
        let close = format!("</{tag}>");
        let mut found = Vec::new();
        let mut cursor = 0;
        while let Some(start) = lower[cursor..].find(&open).map(|offset| cursor + offset) {
            let Some(content_start) = lower[start..].find('>').map(|offset| start + offset + 1) else {
                break;
            };
            let Some(end) = lower[content_start..].find(&close).map(|offset| content_start + offset) else {
                break;
            };
            found.push(strip_html_tags(&text[content_start..end]));
            cursor = end + close.len();
        }
        found
    };
    let title = inner_texts("title")
        .into_iter()
        .chain(inner_texts("h1"))
        .find(|value| !value.is_empty())?;
    let server = inner_texts("center")
        .into_iter()
        .rev()
        .find(|value| !value.is_empty() && *value != title);
    Some(match server {
        Some(server) => format!("{title} ({server})"),
        None => title,
    })
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 413 错误里给用户看的字节数：≥ 1 MiB 用 MiB，否则 KiB。
fn format_payload_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MIB {
        format!("约 {:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("约 {:.1} KiB", bytes as f64 / 1024.0)
    }
}

/// 上游 413 Payload Too Large 的错误补上可行动的说明（#3879）：请求体多大、内联图片多少、
/// 是否已自动缩小重发，以及接下来怎么做。只改 `error.message`；`code` / `type` 保持不变
/// （绝不改成 `context_length_exceeded`，那会让 Codex 误触发自动压缩）。
///
/// 调用方仅在 HTTP 413 时调用；当 `code` 缺失且 `type` 为通用错误类型（或缺失）时也允许补充，
/// 只跳过明确带有其他非 413 `code`（如 `rate_limit_exceeded` / `context_length_exceeded` / `500`）
/// 或已经补充过的错误，重复调用不会叠加。
pub(crate) fn annotate_payload_too_large(
    error: &mut Value,
    trace: &crate::request_log::RequestTrace,
) {
    let Some(object) = error.get_mut("error").and_then(Value::as_object_mut) else {
        return;
    };
    let field = |key: &str| {
        object.get(key).and_then(|value| {
            value
                .as_str()
                .map(|text| text.trim().to_ascii_lowercase())
                .filter(|text| !text.is_empty())
                .or_else(|| value.as_i64().map(|number| number.to_string()))
        })
    };
    let code = field("code");
    let error_type = field("type");
    let is_payload_kind = |value: &str| {
        matches!(
            value,
            "payload_too_large" | "request_entity_too_large" | "request_too_large"
        )
    };
    let payload_error = match code.as_deref() {
        Some("413") => true,
        Some(other) => is_payload_kind(other),
        None => {
            error_type.as_deref().is_some_and(is_payload_kind)
                || matches!(
                    error_type.as_deref(),
                    None | Some("invalid_request_error" | "upstream_error" | "api_error")
                )
        }
    };
    if !payload_error {
        return;
    }
    let message = object
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if message.contains("client_max_body_size") {
        return;
    }
    let mut details = Vec::new();
    if let Some(bytes) = trace.request_body_bytes {
        details.push(format!("请求体{}", format_payload_bytes(bytes)));
    }
    if let Some(count) = trace.inline_image_count.filter(|count| *count > 0) {
        let size = trace
            .inline_image_bytes
            .map(|bytes| format!("，{}", format_payload_bytes(bytes)))
            .unwrap_or_default();
        details.push(format!("含内联图片 {count} 张{size}"));
    }
    match trace.payload_shrunk {
        Some(true) => details.push("已自动压缩图片后重发，仍超出上游限制".to_string()),
        Some(false) => details.push("已自动尝试缩小请求体重发，仍超出上游限制".to_string()),
        None => {}
    }
    let mut annotated = if message.is_empty() {
        "上游拒收：请求体超过中转站允许的大小（HTTP 413）".to_string()
    } else {
        message
    };
    if !details.is_empty() {
        annotated.push_str(&format!("（{}）", details.join("，")));
    }
    annotated.push_str(
        "。可以：在供应商「高级兼容选项」开启大图压缩或上游 Zstd 压缩；在 Codex 中执行 /compact 或新开会话；\
         或联系中转站调大 client_max_body_size。",
    );
    object.insert("message".to_string(), Value::String(annotated));
}

pub(crate) fn upstream_error_message(
    status_code: u16,
    content_type: &str,
    body: &[u8],
) -> String {
    upstream_error_parts(status_code, content_type, body).0
}

fn truncate_error_preview(input: &str) -> String {
    input.chars().take(ERROR_BODY_PREVIEW_LIMIT).collect()
}

/// Responses 协议要求每个 input item 的 `id` 前缀与它的 `type` 对应，
/// 例如 `message` 必须是 `msg_`、`function_call` 必须是 `fc_`。
/// 前缀不匹配时上游直接以 `[ApiIdParam] [input[N].id] [invalid_id_prefix]` 拒绝**整份**请求，
/// 于是这段历史被反复重放、会话永久不可用（#1431 / #1781 / #1796）。
///
/// 前缀表取自 Codex 自己的 rollout 记录（`~/.codex/sessions/**/rollout-*.jsonl`），
/// 不是猜测：`message`/`reasoning`/`custom_tool_call`/`custom_tool_call_output`/
/// `function_call`/`function_call_output` 分别对应 msg_/rs_/ctc_/ctco_/fc_/fco_。
const RESPONSES_ITEM_ID_PREFIXES: &[(&str, &str)] = &[
    ("message", "msg_"),
    ("reasoning", "rs_"),
    ("compaction", "cmp_"),
    ("function_call", "fc_"),
    ("function_call_output", "fco_"),
    ("custom_tool_call", "ctc_"),
    ("custom_tool_call_output", "ctco_"),
];

/// 供集成测试直接验证前缀归一结果：`upstream_request_parts` 需要真实网络，
/// 用它测不方便。
#[doc(hidden)]
pub fn normalize_responses_item_ids_for_test(body: &mut Value) {
    normalize_responses_item_ids(body);
}

/// 出站前把所有已知 item 的 id 前缀修正到与 `type` 一致。
///
/// 只认前缀表里的类型，未知类型原样通过——宁可放过，也不要把看不出类型语义的 id 改坏。
fn normalize_responses_item_ids(body: &mut Value) {
    let Some(input) = body.get_mut("input") else {
        return;
    };
    match input {
        Value::Array(items) => {
            for item in items {
                normalize_responses_item_id(item);
            }
        }
        Value::Object(_) => normalize_responses_item_id(input),
        _ => {}
    }
}

/// Responses 上游（包括内部再把 Responses 转成 Chat Completions 的中转站）要求
/// 每个 `function_call` 都有对应 `function_call_output`，否则按
/// 「an assistant message with 'tool_calls' must be followed by tool messages」
/// 拒绝整轮请求。中断/回滚过的会话在历史**中段**留下没有 output 的
/// `function_call`（后面还有新一轮的 user 消息等条目），转发后就是 issue #3289。
/// Chat 转换路径已有 `enforce_tool_call_pairing` 兜底；Responses 直通路径此前没有。
///
/// input 末尾的未应答 `function_call` 是「刚发起、结果还没回来」的正常在途形态，
/// 必须保留；只降级中段的孤立 call —— 原位换成一条 user 消息，保留「模型曾试图
/// 调用某工具」的信息，与 Chat 路径的处理语义一致。
/// 返回降级条数。
fn downgrade_orphan_function_calls(body: &mut Value) -> usize {
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return 0;
    };
    if items.len() < 2 {
        return 0;
    }
    let answered: std::collections::BTreeSet<String> = items
        .iter()
        .filter_map(|item| {
            if item.get("type").and_then(Value::as_str) != Some("function_call_output") {
                return None;
            }
            item.get("call_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        })
        .collect();
    // 末尾连续的 function_call（并行调用时可能不止一个）都是在途形态，整段保留。
    let in_flight_start = items
        .iter()
        .rposition(|item| item.get("type").and_then(Value::as_str) != Some("function_call"))
        .map_or(0, |index| index + 1);
    let mut downgraded = 0;
    for index in 0..in_flight_start {
        let item = &items[index];
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            continue;
        }
        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if answered.contains(call_id) {
            continue;
        }
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        let note = if call_id.is_empty() {
            format!("Abandoned function call: {name}")
        } else {
            format!("Abandoned function call ({call_id}): {name}")
        };
        items[index] = json!({
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": note }]
        });
        downgraded += 1;
    }
    downgraded
}

/// Codex Desktop 在跨任务委派（`create_thread` / `send_message_to_thread`）和定时任务
/// （`automation_update`）时，会在 input 里注入一条**没有 `call_id`** 的
/// `function_call_output` 作为 bootstrap。HTTP 的 Responses 上游一律拒绝缺 call_id 的
/// function_call_output（「continuation via previous_response_id is only supported on
/// Responses WebSocket v2」，#2997 / #3000，参考 openai/codex#42014、#42088）。
/// 把这类条目原位降级成普通 user 消息——只命中上游必然拒绝的形态，不加开关。
/// 返回每条降级条目的原 `name`（缺失记 `""`），`.len()` 即降级条数。
fn downgrade_callless_function_outputs(body: &mut Value) -> Vec<String> {
    // WS 原生续接支持这种委派 bootstrap，不能照搬 HTTP 的降级修复。
    if crate::responses_websocket::active() { return Vec::new(); }
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for item in items.iter_mut() {
        if item.get("type").and_then(Value::as_str) != Some("function_call_output") {
            continue;
        }
        let has_call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.trim().is_empty());
        if has_call_id {
            continue;
        }
        names.push(
            item.get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        );
        // 不保留原 id / name / namespace 等字段，避免 fco_ 前缀与 message 类型冲突。
        let output = item.get("output").cloned().unwrap_or(Value::Null);
        let content = match output {
            Value::String(text) => vec![json!({"type": "input_text", "text": text})],
            Value::Array(parts) if !parts.is_empty() => parts,
            Value::Null => vec![json!({"type": "input_text", "text": ""})],
            Value::Array(_) => vec![json!({"type": "input_text", "text": ""})],
            other => vec![json!({
                "type": "input_text",
                "text": serde_json::to_string(&other).unwrap_or_default()
            })],
        };
        *item = json!({"type": "message", "role": "user", "content": content});
    }
    names
}

fn search_namespace_name(tool: &Value) -> Option<&str> {
    if tool.get("type").and_then(Value::as_str) != Some("namespace") {
        return None;
    }
    tool.get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
}

pub(crate) fn search_output_namespaces(body: &Value) -> impl Iterator<Item = (&str, &Value)> {
    body.get("input")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("tool_search_output"))
        .filter_map(|item| item.get("tools").and_then(Value::as_array))
        .flatten()
        .filter_map(|tool| search_namespace_name(tool).map(|name| (name, tool)))
}

fn has_duplicate_search_namespaces(body: &Value) -> bool {
    let mut seen = std::collections::HashSet::new();
    search_output_namespaces(body).any(|(name, _)| !seen.insert(name))
}

/// 仅在上游明确要求 namespace 唯一时重试（#2156 / #2166）。在首次声明处合并子工具，
/// 保留所有 output 与 call_id 的配对，普通函数和其它历史项不动。
fn dedupe_responses_tool_search_outputs(body: &mut Value) {
    let mut merged = Vec::new();
    for (_, tool) in search_output_namespaces(body) {
        merge_namespace_definition(&mut merged, tool);
    }
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return;
    };
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("tool_search_output") {
            continue;
        }
        let Some(tools) = item.get_mut("tools").and_then(Value::as_array_mut) else {
            continue;
        };
        tools.retain_mut(|tool| {
            let Some(name) = search_namespace_name(tool) else {
                return true;
            };
            let Some(index) = merged.iter().position(|entry| entry["name"] == name) else {
                return false;
            };
            *tool = merged.swap_remove(index);
            true
        });
    }
}

fn normalize_responses_item_id(item: &mut Value) {
    let Some(item_type) = item.get("type").and_then(Value::as_str) else {
        return;
    };
    let Some((_, prefix)) = RESPONSES_ITEM_ID_PREFIXES
        .iter()
        .find(|(kind, _)| *kind == item_type)
    else {
        return;
    };
    let Some(id) = item.get("id").and_then(Value::as_str) else {
        return;
    };
    // 只有「前缀 + 非空后缀」才算已经合规。id 恰好等于前缀本身（`fc_`）是空壳，
    // 放它过去会直接触发上游的 invalid_id_prefix，所以落到下面按 call_id 重建。
    if id.len() > prefix.len() && id.starts_with(prefix) {
        return;
    }
    // 剥掉 id 上现有的前缀再换新的。取**最长**匹配：`fc_` 是 `fco_` 的前缀，
    // 先撞上短的会把 `fco_call_a` 剥成 `call_a` 再换成 `fc_call_a`，
    // 把 function_call_output 错改成 function_call。
    // `item_` 是历史版本 Codex++ 自己造的前缀；`cp_` 来自压缩项错误使用
    // `cp_{response_id}` 的版本；`resp_` 来自历史版本把 message item 命名成
    // `{response_id}_msg`（#1431 / #1781），都要一并剥掉。
    let suffix = ["item_", "cp_", "resp_"]
        .into_iter()
        .chain(RESPONSES_ITEM_ID_PREFIXES.iter().map(|(_, known)| *known))
        .filter_map(|known| id.strip_prefix(known).map(|rest| (known.len(), rest)))
        .max_by_key(|(len, _)| *len)
        .map(|(_, rest)| rest)
        .unwrap_or(id);
    // 剥完是空串说明 id 恰好只由某个前缀组成，退回 call_id，再退回原 id。
    let suffix = if suffix.is_empty() {
        item.get("call_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or(id)
    } else {
        suffix
    };
    // 压缩条目的 id 可能是上游签发的不透明包装（不带任何已知前缀、长达数百字符），
    // 它只认原样回传；加前缀会超过 Responses 的 64 字符上限而整单 400（#2891）。
    if item_type == "compaction" && suffix == id {
        return;
    }
    let normalized = format!("{prefix}{suffix}");
    // 改写后超过 64 字符的一律不动：上游按长度拒绝比按前缀拒绝更确定。
    if normalized.len() > RESPONSES_ITEM_ID_MAX_LEN && normalized.len() > id.len() {
        return;
    }
    item["id"] = json!(normalized);
}

/// Responses 接口对 `input[N].id` 的长度上限。
const RESPONSES_ITEM_ID_MAX_LEN: usize = 64;

fn append_responses_input(input: &Value, messages: &mut Vec<Value>) -> anyhow::Result<()> {
    // encrypted_content 片段可能携带无法在 Chat 协议里表达的 opaque 内容，报错向上传播（fail loud）。
    // 错误最终在 launcher 层变成带可读 message 的失败响应，不会静默发空任务。
    match input {
        Value::String(text) => messages.push(json!({ "role": "user", "content": text })),
        Value::Array(items) => {
            let mut pending_tool_calls = Vec::new();
            let mut pending_reasoning = Vec::new();
            let mut seen_tool_call_ids = BTreeSet::new();
            // 同一次调用的输出在历史里出现多次时，Chat 上游会以
            // `duplicate tool output for call_id` 拒绝整轮请求（#1533）。
            // 只对「同一次调用」的重复输出去重：不返回 id 的上游每轮都由本代理生成
            // `call_0`，跨轮复用 id 是合法的，遇到新的同 id 调用时重新计数。
            let mut seen_tool_output_ids = BTreeSet::new();
            for item in items {
                append_responses_item(
                    item,
                    messages,
                    &mut pending_tool_calls,
                    &mut pending_reasoning,
                    &mut seen_tool_call_ids,
                    &mut seen_tool_output_ids,
                )?;
            }
            flush_tool_calls(messages, &mut pending_tool_calls, &mut pending_reasoning);
            flush_reasoning(messages, &mut pending_reasoning);
        }
        Value::Object(_) => {
            let mut pending_tool_calls = Vec::new();
            let mut pending_reasoning = Vec::new();
            let mut seen_tool_call_ids = BTreeSet::new();
            let mut seen_tool_output_ids = BTreeSet::new();
            append_responses_item(
                input,
                messages,
                &mut pending_tool_calls,
                &mut pending_reasoning,
                &mut seen_tool_call_ids,
                &mut seen_tool_output_ids,
            )?;
            flush_tool_calls(messages, &mut pending_tool_calls, &mut pending_reasoning);
            flush_reasoning(messages, &mut pending_reasoning);
        }
        _ => {}
    }
    Ok(())
}

fn append_responses_item(
    item: &Value,
    messages: &mut Vec<Value>,
    pending_tool_calls: &mut Vec<Value>,
    pending_reasoning: &mut Vec<String>,
    seen_tool_call_ids: &mut BTreeSet<String>,
    seen_tool_output_ids: &mut BTreeSet<String>,
) -> anyhow::Result<()> {
    match item.get("type").and_then(Value::as_str) {
        Some("function_call") => {
            let name = responses_history_function_name(item);
            if name.is_empty() {
                return Ok(());
            }
            let call_id = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if call_id.is_empty() {
                return Ok(());
            }
            seen_tool_call_ids.insert(call_id.to_string());
            seen_tool_output_ids.remove(call_id);
            pending_tool_calls.push(json!({
                "id": call_id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": responses_arguments_to_chat(item.get("arguments").unwrap_or(&json!({})))
                }
            }));
            // 把上一轮上游附带的透传数据挂回（Gemini thought_signature 等）。
            // 缺失时保持原样，不影响其它供应商。
            if let Some(extra) = recall_tool_call_extra_content(call_id) {
                if let Some(last) = pending_tool_calls.last_mut() {
                    last["extra_content"] = extra;
                }
            }
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
            if call_id.is_empty() {
                return Ok(());
            }
            if !seen_tool_output_ids.insert(call_id.to_string()) {
                // 重复的 tool output：保留第一次，避免上游 duplicate call_id 400。
                return Ok(());
            }
            if !seen_tool_call_ids.contains(call_id) {
                flush_tool_calls(messages, pending_tool_calls, pending_reasoning);
                flush_reasoning(messages, pending_reasoning);
                messages.push(orphan_tool_output_message(
                    call_id,
                    item.get("output").unwrap_or(&Value::Null),
                ));
                return Ok(());
            }
            flush_tool_calls(messages, pending_tool_calls, pending_reasoning);
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": tool_output_content(item.get("output").unwrap_or(&Value::Null))
            }));
        }
        Some("custom_tool_call") => {
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            let input = item
                .get("input")
                .or_else(|| item.get("arguments"))
                .unwrap_or(&Value::Null);
            let (name, arguments) = build_custom_tool_call_history(name, input);
            let call_id = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if call_id.is_empty() {
                return Ok(());
            }
            seen_tool_call_ids.insert(call_id.to_string());
            seen_tool_output_ids.remove(call_id);
            pending_tool_calls.push(json!({
                "id": call_id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": arguments
                }
            }));
        }
        Some("tool_search_call") => {
            // Codex 的 tool_search 是客户端执行的代理工具，历史回放时按
            // function tool_call 形态映射进 chat 消息流。
            let call_id = item
                .get("call_id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if call_id.is_empty() {
                return Ok(());
            }
            seen_tool_call_ids.insert(call_id.to_string());
            seen_tool_output_ids.remove(call_id);
            pending_tool_calls.push(json!({
                "id": call_id,
                "type": "function",
                "function": {
                    "name": "tool_search",
                    "arguments": responses_arguments_to_chat(
                        item.get("arguments").unwrap_or(&json!({}))
                    )
                }
            }));
        }
        Some("tool_search_output") => {
            let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
            if call_id.is_empty() {
                return Ok(());
            }
            if !seen_tool_output_ids.insert(call_id.to_string()) {
                return Ok(());
            }
            let output = item.get("tools").unwrap_or(&Value::Null);
            if !seen_tool_call_ids.contains(call_id) {
                flush_tool_calls(messages, pending_tool_calls, pending_reasoning);
                flush_reasoning(messages, pending_reasoning);
                messages.push(orphan_tool_output_message(call_id, output));
                return Ok(());
            }
            flush_tool_calls(messages, pending_tool_calls, pending_reasoning);
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": tool_output_content(output)
            }));
        }
        Some("tool_call") => {
            if let Some(tool_use) = item.get("tool_use") {
                let call_id = tool_use
                    .get("id")
                    .or_else(|| item.get("call_id"))
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if call_id.is_empty() {
                    return Ok(());
                }
                seen_tool_call_ids.insert(call_id.to_string());
                seen_tool_output_ids.remove(call_id);
                pending_tool_calls.push(json!({
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": tool_use.get("name").and_then(Value::as_str).unwrap_or(""),
                        "arguments": responses_arguments_to_chat(tool_use.get("input").unwrap_or(&json!({})))
                    }
                }));
            }
        }
        Some("tool_result") => {
            let content = item.get("content").unwrap_or(&Value::Null);
            let call_id = content
                .get("tool_use_id")
                .or_else(|| item.get("tool_call_id"))
                .or_else(|| item.get("call_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if call_id.is_empty() || !seen_tool_output_ids.insert(call_id.to_string()) {
                return Ok(());
            }
            flush_tool_calls(messages, pending_tool_calls, pending_reasoning);
            let output = content.get("content").unwrap_or(content);
            if !seen_tool_call_ids.contains(call_id) {
                flush_reasoning(messages, pending_reasoning);
                messages.push(orphan_tool_output_message(call_id, output));
                return Ok(());
            }
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": tool_output_content(output)
            }));
        }
        Some("reasoning") => {
            if let Some(text) = responses_reasoning_text(item) {
                if !text.is_empty() {
                    pending_reasoning.push(text);
                }
            }
        }
        Some("encrypted_content") => {
            return Err(UnsupportedEncryptedAgentContent.into());
        }
        Some(COMPACTION_TRIGGER_TYPE) => {
            // 控制项不进上游历史；正常请求不该出现，出现即忽略。
        }
        // 顶层裸图片项（如 `input: [{"type": "input_image", "image_url": ...}]`）保留为 user 图片消息，不静默丢弃（#3973）。
        Some("input_image" | "image_url" | "image") => {
            flush_tool_calls(messages, pending_tool_calls, pending_reasoning);
            flush_reasoning(messages, pending_reasoning);
            if let Some(image) = image_part_to_chat(item) {
                messages.push(json!({
                    "role": "user",
                    "content": [image]
                }));
            }
        }
        _ => {
            flush_tool_calls(messages, pending_tool_calls, pending_reasoning);
            let is_agent = item.get("type").and_then(Value::as_str) == Some("agent_message");
            // 顶层带 encrypted_content 的 agent_message 与 Gemini 路径一致 fail-closed，绝不透传其中片段（#3519）。
            if is_agent && item.get("encrypted_content").is_some() {
                return Err(UnsupportedEncryptedAgentContent.into());
            }
            if let Some(content) = item.get("content") {
                let role = responses_role_to_chat_role(item.get("role").and_then(Value::as_str));
                if content.is_null() && role != "assistant" {
                    return Ok(());
                }
                // Multi-Agent v2 回程（#3519）：纯文本 FINAL_ANSWER 的头和正文在同一个
                // input_text/output_text 片段里，没有 encrypted_content 载荷片段。
                // 兼容转换时把整条消息降成 user 消息，保留结果正文。
                let plaintext_return = (is_agent && agent_message_content_is_text_only(content))
                    .then(|| crate::xai_responses::agent_message_as_user(item))
                    .flatten();
                let (role, content) = match &plaintext_return {
                    Some(message) => ("user", &message["content"]),
                    None => (role, content),
                };
                let allow_plaintext_encrypted_content = is_agent
                    && agent_message_has_confirmed_plaintext_shape(content);
                let mut message = json!({
                    "role": role,
                    "content": responses_content_to_chat_content(
                        role,
                        content,
                        allow_plaintext_encrypted_content,
                    )?
                });
                if role == "assistant" {
                    if !pending_reasoning.is_empty() && pending_tool_calls.is_empty() {
                        message["reasoning_content"] =
                            json!(std::mem::take(pending_reasoning).join("\n"));
                    }
                } else if !pending_reasoning.is_empty() {
                    flush_tool_calls(messages, pending_tool_calls, pending_reasoning);
                    flush_reasoning(messages, pending_reasoning);
                }
                messages.push(message);
            }
        }
    }
    Ok(())
}

fn orphan_tool_output_message(call_id: &str, output: &Value) -> Value {
    // 这条已经是 user 消息，multi-part 图片可以直接内联，不必走 relocate。
    if let Value::Array(parts) = tool_output_content(output) {
        let mut content = vec![json!({
            "type": "text",
            "text": format!("Function call output ({call_id}):")
        })];
        content.extend(parts);
        return json!({ "role": "user", "content": content });
    }
    json!({
        "role": "user",
        "content": format!(
            "Function call output ({call_id}): {}",
            response_output_text(output)
        )
    })
}

/// Chat Completions 上游（DeepSeek thinking 模式尤其严格）要求带 `tool_calls` 的
/// assistant 消息后面必须紧跟每个 `tool_call_id` 对应的 `tool` 消息。中断/回滚过的
/// 一轮会话可能留下没有 output 的 `function_call`，直接转发会被上游 400
/// （insufficient tool messages following tool_calls message）。
///
/// 这里把没有配对 output 的 tool_call 从消息里摘掉，降级成文本保留在历史中，
/// 避免丢失「模型曾试图调用某工具」这一信息。
/// 把插在「连续 tool 结果」之间的非 tool 消息整体搬到该 tool 区之后
/// （issue #2275 / #2257）。
///
/// 上游 codex 会把 `<image_resize_notice>` 这类提示以 developer（映射成 system）
/// 或 user 消息的形式插在两条 tool 结果之间，形成夹心结构：
/// `assistant(tool_calls=[a,b]) → tool(a) → developer → tool(b)`。
/// `enforce_tool_call_pairing` 用 `take_while` 只收集「role 连续为 tool」的后续消息，
/// 数到夹心就停，于是 followers 只有 1 条、`b` 被误判 orphaned 并从 `tool_calls`
/// 摘掉，但 `b` 的 tool 消息还留在原地 —— 这正是「role 'tool' 无前置 tool_calls」
/// 与「No tool output found for tool call」的来源。
///
/// 这里在配对判定**之前**把夹心消息移到 tool 区之后，使 tool 结果重新连续。
/// 随后 `collapse_system_messages_to_head` 会把对话中段的 system 形态夹心原地降级为 user
/// （既保持严格上游不出现中段 system，也不污染首条 system 前缀缓存），user 形态则留在原位。
fn relocate_interleaved_non_tool_messages(messages: &mut [Value]) {
    let mut index = 0;
    while index < messages.len() {
        let Some(tool_calls) = messages[index].get("tool_calls").and_then(Value::as_array) else {
            index += 1;
            continue;
        };
        let mut unanswered: BTreeSet<String> = tool_calls
            .iter()
            .filter_map(|tool_call| tool_call.get("id").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        if unanswered.is_empty() {
            index += 1;
            continue;
        }

        // 首个结果之前也可能有图片或通知。只整理到本轮最后一个匹配结果，
        // 稳定排序保留两组各自的顺序，也避免克隆整张图片再重建消息区间。
        let start = index + 1;
        let mut end = start;
        let mut first_notice = None;
        for (pos, message) in messages.iter().enumerate().skip(start) {
            match message.get("role").and_then(Value::as_str) {
                Some("assistant") => break,
                Some("tool") => {
                    if let Some(id) = message.get("tool_call_id").and_then(Value::as_str)
                        && unanswered.remove(id)
                    {
                        end = pos + 1;
                        if unanswered.is_empty() {
                            break;
                        }
                    }
                }
                _ => {
                    first_notice.get_or_insert(pos);
                }
            }
        }
        if let Some(first) = first_notice.filter(|&first| first < end) {
            messages[first..end].sort_by_key(|message| message["role"] != "tool");
        }
        index = end;
    }
}

/// 把没有前置 `tool_calls` 的 tool 消息降级成 user（issue #2275 / #2257 的防线）。
///
/// `enforce_tool_call_pairing` 目前只清理 assistant 侧（把 orphaned 的 tool_call
/// 从 `tool_calls` 摘掉），被摘掉的那些 tool 消息本身仍留在原位，上游会直接
/// 400「No tool output found for tool call」。这里把它们降级成 user，保住内容
/// 且不再触发协议错误。
fn degrade_unpaired_tool_messages(messages: &mut [Value]) {
    let mut known: BTreeSet<String> = BTreeSet::new();
    for message in messages.iter() {
        if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
            for tool_call in tool_calls {
                if let Some(id) = tool_call.get("id").and_then(Value::as_str) {
                    known.insert(id.to_string());
                }
            }
        }
    }

    for message in messages.iter_mut() {
        if message.get("role").and_then(Value::as_str) != Some("tool") {
            continue;
        }
        let paired = message
            .get("tool_call_id")
            .and_then(Value::as_str)
            .is_some_and(|id| known.contains(id));
        if paired {
            continue;
        }
        let content = message.get("content").cloned().unwrap_or(Value::Null);
        *message = json!({
            "role": "user",
            "content": content
        });
    }
}

fn enforce_tool_call_pairing(messages: &mut [Value]) {
    let mut index = 0;
    while index < messages.len() {
        if messages[index].get("role").and_then(Value::as_str) != Some("assistant") {
            index += 1;
            continue;
        }
        let Some(tool_calls) = messages[index].get("tool_calls").and_then(Value::as_array) else {
            index += 1;
            continue;
        };
        if tool_calls.is_empty() {
            index += 1;
            continue;
        }

        // 收集紧跟其后的 tool 消息所应答的 id
        let mut answered = BTreeSet::new();
        let mut followers = 0;
        for message in messages[index + 1..]
            .iter()
            .take_while(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
        {
            followers += 1;
            if let Some(id) = message.get("tool_call_id").and_then(Value::as_str) {
                answered.insert(id.to_string());
            }
        }

        // 位于历史尾部的 tool_call 是「刚发起、output 还没回来」的正常形态，
        // 上游本就期待它；只有序列越过了它却没应答才是非法的。
        if index + 1 + followers >= messages.len() {
            index += 1;
            continue;
        }

        let (kept, orphaned): (Vec<Value>, Vec<Value>) =
            tool_calls.iter().cloned().partition(|tool_call| {
                tool_call
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| answered.contains(id))
            });
        if orphaned.is_empty() {
            index += 1;
            continue;
        }

        let notes = orphaned
            .iter()
            .map(|tool_call| {
                let name = tool_call
                    .get("function")
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let id = tool_call.get("id").and_then(Value::as_str).unwrap_or("");
                format!("Abandoned function call ({id}): {name}")
            })
            .collect::<Vec<_>>()
            .join("\n");

        if kept.is_empty() {
            if let Some(message) = messages[index].as_object_mut() {
                message.remove("tool_calls");
            }
        } else {
            messages[index]["tool_calls"] = json!(kept);
        }
        append_text_to_assistant_message(&mut messages[index], &notes);
        index += 1;
    }
}

/// `role:"tool"` 消息在多数 Chat Completions 上游（DeepSeek 在内）只接受字符串 content，
/// 塞 multi-part `image_url` 会被 400；而 `enforce_tool_call_pairing` 又要求 tool 消息
/// 紧跟在 assistant(tool_calls) 之后**连续**排列 —— 把图片消息插在两条 tool 消息中间，
/// 会让后面那条不再被计入 followers，对应的 tool_call 被误判成 orphaned 而摘掉。
///
/// 两个约束都要满足，所以这里的做法是：tool 消息本身降级成文本占位，图片一路收集到
/// 连续 tool 区结束，再作为一条 user 消息整体插在其后。
fn relocate_tool_output_images(messages: &mut Vec<Value>) {
    let mut index = 0;
    while index < messages.len() {
        if messages[index].get("role").and_then(Value::as_str) != Some("tool") {
            index += 1;
            continue;
        }
        let mut images = Vec::new();
        let mut end = index;
        while end < messages.len()
            && messages[end].get("role").and_then(Value::as_str) == Some("tool")
        {
            take_images_from_tool_message(&mut messages[end], &mut images);
            end += 1;
        }
        if !images.is_empty() {
            let mut content = vec![json!({
                "type": "text",
                "text": "Images returned by the tool call(s) above:"
            })];
            content.append(&mut images);
            messages.insert(end, json!({ "role": "user", "content": content }));
            end += 1;
        }
        index = end;
    }
}

/// 摘掉单条 tool 消息里的图片块，content 降级为纯文本。
/// 没有文本时补占位符 —— 空字符串 content 会被部分上游拒绝。
fn take_images_from_tool_message(message: &mut Value, images: &mut Vec<Value>) {
    let Some(parts) = message.get("content").and_then(Value::as_array) else {
        return;
    };

    let mut texts = Vec::new();
    let mut found = Vec::new();
    for part in parts {
        if is_image_part(part) {
            if let Some(image) = image_part_to_chat(part) {
                found.push(image);
            }
            continue;
        }
        if let Some(text) = part.get("text").and_then(Value::as_str)
            && !text.is_empty()
        {
            texts.push(text.to_string());
        }
    }
    if found.is_empty() {
        return;
    }

    let placeholder = if found.len() == 1 {
        "[image]".to_string()
    } else {
        format!("[{} images]", found.len())
    };
    message["content"] = json!(if texts.is_empty() {
        placeholder
    } else {
        format!("{}\n{placeholder}", texts.join("\n"))
    });
    images.append(&mut found);
}

fn append_text_to_assistant_message(message: &mut Value, text: &str) {
    if text.is_empty() {
        return;
    }
    let existing = match message.get("content") {
        Some(Value::String(content)) => content.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| part.as_str())
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    };
    message["content"] = if existing.trim().is_empty() {
        json!(text)
    } else {
        json!(format!("{existing}\n{text}"))
    };
}

/// DeepSeek thinking 模式要求带 `tool_calls` 的 assistant 消息回传 `reasoning_content`，
/// 否则报 400（The `reasoning_content` in the thinking mode must be passed back to the API）。
/// 历史里没有 reasoning 项时（例如上游没回传 summary，或被裁剪掉了）补一个占位说明，
/// 只补 content 和 reasoning_content 同时为空的情况，不覆盖真实 reasoning。
fn ensure_tool_call_reasoning_content(messages: &mut [Value]) {
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let has_tool_calls = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|tool_calls| !tool_calls.is_empty());
        if !has_tool_calls {
            continue;
        }
        let has_content = message
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| !content.trim().is_empty());
        let has_reasoning = message
            .get("reasoning_content")
            .and_then(Value::as_str)
            .is_some_and(|reasoning| !reasoning.trim().is_empty());
        if has_content || has_reasoning {
            continue;
        }
        message["reasoning_content"] = json!("Calling the requested tool.");
    }
}

fn normalize_chat_messages(messages: &mut [Value]) {
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let has_content = match message.get("content") {
            Some(Value::Null) | None => false,
            Some(Value::String(_)) => true,
            Some(Value::Array(parts)) => !parts.is_empty(),
            Some(_) => true,
        };
        if !has_content {
            message["content"] = json!("");
        }
    }
}

/// 把所有 system 消息折叠成一条、前置到数组头部。
///
/// 之前只处理 content 是字符串的 system 消息：数组形态（content parts）与 null
/// 的会原样留在**原位**，于是出现「system 不在最前」——MiniMax 这类上游会直接
/// 拒绝（issue #1394 / #410）；空内容的 system 也照样发出去。
/// 现在无论 content 是什么形态都统一收拢，空的直接丢弃。
/// 取出 system 消息的纯文本：字符串直接返回，content parts 数组把 text 段拼起来，
/// 其余形态（null / 对象）按空处理。
fn system_message_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| part.as_str())
            })
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// 仅把对话开头连续的 system 消息合并为 `messages[0]`；
/// 首条非 system 消息之后出现的 system（通常由 `developer` 映射而来）原地降级为 `role: "user"`，
/// 既满足 MiniMax 等严格上游不允许对话中段出现 system 的限制，又避免每轮新增/更新中段
/// developer 提示时改动 `messages[0]` 导致整段历史前缀缓存失效（#3933）。
fn collapse_system_messages_to_head(messages: Vec<Value>) -> Vec<Value> {
    let mut system_chunks = Vec::new();
    let mut rest = Vec::with_capacity(messages.len());
    let mut seen_non_system = false;

    for mut message in messages {
        if message.get("role").and_then(Value::as_str) == Some("system") {
            let text = system_message_text(message.get("content"));
            if !seen_non_system {
                if !text.trim().is_empty() {
                    system_chunks.push(text);
                }
            } else {
                let has_non_text_parts = message
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|parts| {
                        parts.iter().any(|part| {
                            part.get("type").and_then(Value::as_str) != Some("text")
                                && !part.is_string()
                        })
                    });
                if !text.trim().is_empty() || has_non_text_parts {
                    if let Some(object) = message.as_object_mut() {
                        object.insert("role".to_string(), json!("user"));
                        if !has_non_text_parts {
                            object.insert("content".to_string(), json!(text));
                        }
                    }
                    rest.push(message);
                }
            }
            continue;
        }
        seen_non_system = true;
        rest.push(message);
    }

    let mut output = Vec::with_capacity(rest.len() + usize::from(!system_chunks.is_empty()));
    if !system_chunks.is_empty() {
        output.push(json!({
            "role": "system",
            "content": system_chunks.join("\n\n")
        }));
    }
    output.extend(rest);
    output
}

fn responses_role_to_chat_role(role: Option<&str>) -> &'static str {
    match role {
        Some("developer") | Some("system") => "system",
        Some("assistant") => "assistant",
        Some("tool") => "tool",
        Some("latest_reminder") => "user",
        Some("user") | None => "user",
        Some(_) => "user",
    }
}

fn flush_tool_calls(
    messages: &mut Vec<Value>,
    pending_tool_calls: &mut Vec<Value>,
    pending_reasoning: &mut Vec<String>,
) {
    if pending_tool_calls.is_empty() {
        return;
    }

    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some("assistant") {
            merge_tool_calls_into_message(last, std::mem::take(pending_tool_calls));
            // 合并路径同样要消费 pending_reasoning（issue #2210）。
            // 触发时序：reasoning item → 不带 tool_calls 的 assistant 文本消息
            // （pending_tool_calls 为空，reasoning 被附加到该文本消息并 take）→
            // function_call。此时最后一条已是 assistant，走本分支提前 return，
            // 若这里不追加，随后的 reasoning 就随函数返回被静默丢弃；
            // 而 ensure_tool_call_reasoning_content 只补 content 与
            // reasoning_content 同时为空的占位，content 非空时补不上。
            if !pending_reasoning.is_empty() {
                append_reasoning_to_assistant_message(
                    last,
                    &std::mem::take(pending_reasoning).join("\n"),
                );
            }
            return;
        }
    }

    let mut message = json!({
        "role": "assistant",
        "content": "",
        "tool_calls": std::mem::take(pending_tool_calls)
    });
    if !pending_reasoning.is_empty() {
        message["reasoning_content"] = json!(std::mem::take(pending_reasoning).join("\n"));
    }
    messages.push(message);
}

fn flush_reasoning(messages: &mut Vec<Value>, pending_reasoning: &mut Vec<String>) {
    if pending_reasoning.is_empty() {
        return;
    }
    let reasoning = std::mem::take(pending_reasoning).join("\n");
    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some("assistant") {
            append_reasoning_to_assistant_message(last, &reasoning);
            return;
        }
    }
    messages.push(json!({
        "role": "assistant",
        "content": "",
        "reasoning_content": reasoning
    }));
}

fn append_reasoning_to_assistant_message(message: &mut Value, reasoning: &str) {
    if reasoning.is_empty() {
        return;
    }
    let existing = message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    message["reasoning_content"] = if existing.is_empty() {
        json!(reasoning)
    } else {
        json!(format!("{existing}\n{reasoning}"))
    };
    if message.get("content").is_none() || message.get("content") == Some(&Value::Null) {
        message["content"] = json!("");
    }
}

fn merge_tool_calls_into_message(message: &mut Value, incoming: Vec<Value>) {
    let Some(object) = message.as_object_mut() else {
        return;
    };
    let existing = object
        .entry("tool_calls".to_string())
        .or_insert_with(|| json!([]));
    let Some(existing_array) = existing.as_array_mut() else {
        *existing = json!(incoming);
        return;
    };
    for tool_call in incoming {
        let id = tool_call.get("id").and_then(Value::as_str).unwrap_or("");
        if !id.is_empty()
            && existing_array
                .iter()
                .any(|item| item.get("id").and_then(Value::as_str) == Some(id))
        {
            continue;
        }
        existing_array.push(tool_call);
    }
    if message.get("content").is_none() || message.get("content") == Some(&Value::Null) {
        message["content"] = json!("");
    }
}

fn responses_reasoning_text(item: &Value) -> Option<String> {
    extract_reasoning_summary_text(item).or_else(|| extract_reasoning_field_text(item))
}

fn is_image_part(part: &Value) -> bool {
    matches!(
        part.get("type").and_then(Value::as_str),
        Some("input_image") | Some("image_url") | Some("image")
    )
}

/// 把 Responses 的 `input_image`（`image_url` 可能是裸字符串）、Anthropic 的 `image` 块
/// 与已经是 Chat 形态的 `image_url` 统一成 Chat Completions 的 `{"type":"image_url","image_url":{"url":…}}`。
///
/// 返回 `None` 表示这不是图片块、或 url 为空不值得转发。
fn image_part_to_chat(part: &Value) -> Option<Value> {
    if !is_image_part(part) {
        return None;
    }
    if part.get("type").and_then(Value::as_str) == Some("image") {
        let source = part.get("source")?;
        let url = match source.get("type").and_then(Value::as_str) {
            Some("base64") => {
                let media = source
                    .get("media_type")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or("image/png");
                let data = source
                    .get("data")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())?;
                format!("data:{media};base64,{data}")
            }
            Some("url") => source
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())?
                .to_string(),
            _ => return None,
        };
        return Some(json!({ "type": "image_url", "image_url": { "url": url } }));
    }
    let mut image_url = match part.get("image_url") {
        Some(raw) if raw.is_object() => raw.clone(),
        Some(raw) => json!({ "url": raw.as_str().unwrap_or_default() }),
        None => json!({ "url": part.get("url").and_then(Value::as_str).unwrap_or_default() }),
    };
    // Chat Completions 只接受 auto / low / high；遇到 Responses 独有的 original 时规范化为 high（#3878）。
    if image_url
        .get("detail")
        .and_then(Value::as_str)
        .is_some_and(|detail| detail.eq_ignore_ascii_case("original"))
    {
        image_url["detail"] = json!("high");
    }
    if image_url
        .get("url")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return None;
    }
    Some(json!({ "type": "image_url", "image_url": image_url }))
}

/// Multi-Agent v2 回程的纯文本形态（#3519）：全部为无 `encrypted_content` 的文本片段。
pub(crate) fn agent_message_content_is_text_only(content: &Value) -> bool {
    content.as_array().is_some_and(|parts| {
        !parts.is_empty()
            && parts.iter().all(|part| {
                matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("input_text" | "output_text")
                ) && part.get("text").is_some_and(Value::is_string)
                    && part.get("encrypted_content").is_none()
            })
    })
}

/// 在已确认明文形态内取可透传的载荷文本：空值或 opaque 密文都不可读。
pub(crate) fn readable_agent_payload(part: &Value) -> Option<&str> {
    part.get("encrypted_content")
        .or_else(|| part.get("text"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && !encrypted_content_value_is_opaque(value))
}

/// 已确认的 multi_agent v2 agent_message 明文形态：
/// 去程同时包含以 `Payload:` 结尾的 input_text 头部和可读的 encrypted_content 明文载荷片段，
/// 回程则只包含纯文本片段（#3519）。顶层 `encrypted_content` 由调用方单独 fail-closed 拦截。
pub(crate) fn agent_message_has_confirmed_plaintext_shape(content: &Value) -> bool {
    if agent_message_content_is_text_only(content) {
        return true;
    }
    let Some(parts) = content.as_array() else {
        return false;
    };
    let has_payload_header = parts.iter().any(|part| {
        part.get("type").and_then(Value::as_str) == Some("input_text")
            && part.get("encrypted_content").is_none()
            && part
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.trim_end().ends_with("Payload:"))
    });
    if !has_payload_header {
        return false;
    }
    let mut has_payload_fragment = false;
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("encrypted_content") if readable_agent_payload(part).is_some() => {
                has_payload_fragment = true;
            }
            Some("input_text" | "output_text")
                if part.get("text").is_some_and(Value::is_string)
                    && part.get("encrypted_content").is_none() => {}
            Some("input_image")
                if part.get("image_url").is_some_and(Value::is_string)
                    && part.get("encrypted_content").is_none() => {}
            _ => return false,
        }
    }
    has_payload_fragment
}

fn responses_content_to_chat_content(
    _role: &str,
    content: &Value,
    allow_plaintext_encrypted_content: bool,
) -> anyhow::Result<Value> {
    if content.is_null() || content.is_string() {
        return Ok(content.clone());
    }

    let Some(parts) = content.as_array() else {
        // 本 PR 删除了原来的全局 encrypted preflight，对象形态的 content 必须在这里
        // 自己守住防线，否则 {"type":"encrypted_content",...} 会原样发给 Chat 上游。
        // 已确认的 agent_message 明文形态要求 content 是数组，因此对象形态没有合法
        // 透传路径，一律 fail closed。
        if content.get("type").and_then(Value::as_str) == Some("encrypted_content") {
            return Err(UnsupportedEncryptedAgentContent.into());
        }
        return Ok(content.clone());
    };
    let mut chat_parts = Vec::new();
    let mut has_non_text_part = false;

    for part in parts {
        match part.get("type").and_then(Value::as_str).unwrap_or("") {
            "input_text" | "output_text" | "text" => {
                if let Some(value) = part.get("text").and_then(Value::as_str) {
                    if !value.is_empty() {
                        chat_parts.push(json!({ "type": "text", "text": value }));
                    }
                }
            }
            "refusal" => {
                if let Some(value) = part.get("refusal").and_then(Value::as_str) {
                    if !value.is_empty() {
                        chat_parts.push(json!({ "type": "text", "text": value }));
                    }
                }
            }
            "input_image" | "image_url" | "image" => {
                if let Some(image) = image_part_to_chat(part) {
                    chat_parts.push(image);
                    has_non_text_part = true;
                }
            }
            "encrypted_content" => {
                // 只有已确认的 agent_message 明文形态才允许透传。普通 message、
                // 缺少 Payload: 头部的 agent_message 及其它来源一律 fail closed，
                // 不能依赖内容启发式来决定是否绕过旧的拒绝防线。
                // 这里若吞掉，接收方模型只会看到空消息；值判定为 opaque 时也返回
                // 明确的不支持错误（fail loud），绝不静默删除。
                if !allow_plaintext_encrypted_content {
                    return Err(UnsupportedEncryptedAgentContent.into());
                }
                let value = readable_agent_payload(part).ok_or(UnsupportedEncryptedAgentContent)?;
                chat_parts.push(json!({ "type": "text", "text": value }));
            }
            _ => {}
        }
    }

    if !has_non_text_part {
        return Ok(Value::String(
            chat_parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
        ));
    }

    Ok(Value::Array(chat_parts))
}

/// 在已确认的 agent_message 明文形态内，判定 encrypted_content 片段值是否为
/// 无法在 Chat 协议中表达的 opaque 密文（二级防线，不承担来源范围判定）。
///
/// 实证依据：Codex Desktop（cli_version 0.162.0-alpha.2 / multi_agent_version v2）
/// 的 120 个真实 rollout 会话里，agent_message 的 encrypted_content 片段共 216 处，
/// 216/216 都是可打印明文（含中文、常规空格换行），0 处是纯 base64 高熵形态：
/// 当前客户端在这条路径上的构造事实就是明文字符串，名义协议里的「加密」未在
/// 该字段启用。但守卫不依赖这一点，只把最典型的密文形态判为 opaque，
/// 两条路径都不静默丢内容——
/// 1. 含 \t \n \r 之外的控制字符：明文文本不会携带，判为二进制；
/// 2. 无空白的纯 base64 字母表（去填充后 ≥32 字符）且可解码，解出字节的
///    可打印 ASCII 占比明显偏低（<60%）：分块加密输出的编码形态。
///    明文句子 base64 后通常带空格，不命中前半段；单 token 明文解码回来仍是
///    ASCII 文本，可打印占比高，不命中后半段。
///
/// 两个条件都不满足即按明文透传。
pub(crate) fn encrypted_content_value_is_opaque(value: &str) -> bool {
    if value
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return true;
    }
    let body = value.trim_end_matches('=');
    if body.len() < 32
        || !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_' | b'='))
    {
        return false;
    }
    // base64url 与标准字母表在字符集层面无法区分，解码前逐字符映射到标准表。
    // 这里不能写成 replace(['-', '_'], "+/")：str::replace 会把每个匹配字符替换成
    // 完整的 "+/" 两个字符，长度改变后解码必然失败，opaque 载荷会被误判为明文。
    let canonical: String = body
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    let padded = format!("{canonical}{}", "=".repeat((4 - canonical.len() % 4) % 4));
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(&padded) else {
        // 长度不满足编码约束（解码失败）就不是合法的密文编码，按明文处理；
        // 真实密文的编码必然满足长度约束。
        // （len % 4 == 1 的输入也在这里被排除。）
        return false;
    };
    if decoded.is_empty() {
        return false;
    }
    // 明文（ASCII 文本再 base64）解码回来仍是高可打印文本；密文解码字节接近
    // 均匀分布，可打印 ASCII 占比仅约 37%。阈值取 60%。
    let printable = decoded
        .iter()
        .filter(|b| matches!(**b, 0x20..0x7f | b'\t' | b'\n' | b'\r'))
        .count();
    printable * 5 < decoded.len() * 3
}

fn responses_history_function_name(item: &Value) -> String {
    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
    let namespace = item.get("namespace").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        String::new()
    } else if namespace.is_empty() {
        name.to_string()
    } else {
        flatten_namespace_tool_name(namespace, name)
    }
}

fn build_codex_tool_context(
    tools: Option<&Value>,
    _execute_web_search: bool,
) -> CodexToolContext {
    let mut context = CodexToolContext::default();
    let Some(tools) = tools.and_then(Value::as_array) else {
        return context;
    };

    for tool in tools {
        if let Some(name) = tool.as_str().filter(|name| !name.is_empty()) {
            context.custom_tools.insert(
                name.to_string(),
                CodexCustomToolSpec {
                    openai_name: name.to_string(),
                    kind: detect_codex_custom_tool_kind(tool, name),
                },
            );
            context.has_custom_tools = true;
            continue;
        }
        let tool_type = tool.get("type").and_then(Value::as_str).unwrap_or("");
        match tool_type {
            "custom" => {
                let Some(name) = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                else {
                    continue;
                };
                let kind = detect_codex_custom_tool_kind(tool, name);
                context.custom_tools.insert(
                    name.to_string(),
                    CodexCustomToolSpec {
                        openai_name: name.to_string(),
                        kind,
                    },
                );
                context.has_custom_tools = true;
            }
            "function" => {
                if let Some(name) = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                {
                    context.function_tools.insert(
                        name.to_string(),
                        CodexFunctionToolSpec {
                            name: name.to_string(),
                            namespace: String::new(),
                        },
                    );
                }
            }
            "namespace" => add_namespace_tools_to_context(&mut context, tool),
            // Codex 的 tool_search（MCP 延迟加载检索）是客户端执行的代理工具：
            // 转发层把它当作 custom 代理工具登记，模型调用回来时还原成
            // tool_search_call item，检索本身仍由 Codex 客户端执行。
            "tool_search" => {
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                    .unwrap_or("tool_search");
                context.custom_tools.insert(
                    name.to_string(),
                    CodexCustomToolSpec {
                        openai_name: name.to_string(),
                        kind: CodexCustomToolKind::ToolSearch,
                    },
                );
                context.has_custom_tools = true;
            }
            "web_search" | "local_shell" | "computer_use" => {
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                    .unwrap_or(tool_type);
                context.custom_tools.insert(
                    name.to_string(),
                    CodexCustomToolSpec {
                        openai_name: name.to_string(),
                        kind: CodexCustomToolKind::BuiltIn,
                    },
                );
                context.has_custom_tools = true;
            }
            _ => {}
        }
    }

    context
}

fn add_namespace_tools_to_context(context: &mut CodexToolContext, namespace_tool: &Value) {
    let namespace = namespace_tool
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(children) = namespace_tool.get("tools").and_then(Value::as_array) else {
        return;
    };
    for child in children {
        if child.get("type").and_then(Value::as_str) != Some("function") {
            continue;
        }
        let Some(name) = child
            .get("name")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        else {
            continue;
        };
        let flat = flatten_namespace_tool_name(namespace, name);
        if namespace.is_empty() {
            context.function_tools.insert(
                flat,
                CodexFunctionToolSpec {
                    namespace: namespace.to_string(),
                    name: name.to_string(),
                },
            );
        } else if context
            .function_tools
            .get(&flat)
            .is_none_or(|spec| !spec.namespace.is_empty())
        {
            context.function_tools.insert(
                flat,
                CodexFunctionToolSpec {
                    namespace: namespace.to_string(),
                    name: name.to_string(),
                },
            );
            context.has_namespace_tools = true;
        }
    }
}

fn responses_tools_to_chat_tools(
    tools: &[Value],
    context: &CodexToolContext,
    execute_web_search: bool,
) -> Vec<Value> {
    let mut converted = Vec::new();
    for tool in tools {
        if let Some(name) = tool.as_str().filter(|name| !name.is_empty()) {
            converted.push(generic_custom_proxy_tool(name, ""));
            continue;
        }
        match tool.get("type").and_then(Value::as_str).unwrap_or("") {
            "function" => {
                if let Some(tool) = responses_function_tool_to_chat_tool(tool) {
                    converted.push(tool);
                }
            }
            "custom" | "web_search" | "local_shell" | "computer_use" => {
                let tool_type = tool.get("type").and_then(Value::as_str).unwrap_or("");
                if tool_type == "web_search" && execute_web_search {
                    converted.push(web_search_chat_tool());
                    continue;
                }
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                    .unwrap_or(tool_type);
                let description = tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if detect_codex_custom_tool_kind(tool, name) == CodexCustomToolKind::ApplyPatch {
                    converted.push(custom_proxy_tool_with_original_definition(
                        tool,
                        name,
                        description,
                    ));
                } else {
                    converted.push(generic_custom_proxy_tool(name, description));
                }
            }
            "namespace" => converted.extend(namespace_tool_to_chat_tools(tool, context)),
            // tool_search 透传为 chat 的 function 工具，名字保持 tool_search，
            // 检索由 Codex 客户端执行（execution: client），转发层只做搬运。
            "tool_search" => {
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                    .unwrap_or("tool_search");
                let description = tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let parameters = tool.get("parameters").cloned().unwrap_or_else(|| json!({}));
                converted.push(json!({
                    "type": "function",
                    "function": {
                        "name": name,
                        "description": description,
                        "parameters": parameters
                    }
                }));
            }
            _ => {}
        }
    }
    converted
}

fn web_search_chat_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "web_search",
            "description": "Search the web for current information. Use this tool whenever the answer depends on recent facts or needs source verification. If you need multiple searches, call it once per query, inspect the result, and then decide whether another focused search is needed. Do not combine it with other tool calls in the same assistant message.",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "The search query." }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }
    })
}

fn detect_codex_custom_tool_kind(tool: &Value, name: &str) -> CodexCustomToolKind {
    if name == "apply_patch" {
        return CodexCustomToolKind::ApplyPatch;
    }
    if let Some(definition) = tool.pointer("/format/definition").and_then(Value::as_str) {
        if definition.contains("begin_patch")
            && definition.contains("end_patch")
            && definition.contains("add_hunk")
        {
            return CodexCustomToolKind::ApplyPatch;
        }
    }
    if matches!(
        tool.get("type").and_then(Value::as_str),
        Some("web_search" | "local_shell" | "computer_use")
    ) {
        CodexCustomToolKind::BuiltIn
    } else {
        CodexCustomToolKind::Raw
    }
}

fn responses_function_tool_to_chat_tool(tool: &Value) -> Option<Value> {
    if tool.get("type").and_then(Value::as_str) != Some("function") {
        return None;
    }
    if tool.get("function").is_some() {
        let mut chat_tool = tool.clone();
        if let Some(strict) = tool.get("strict").cloned() {
            if let Some(function) = chat_tool.get_mut("function").and_then(Value::as_object_mut) {
                function.entry("strict".to_string()).or_insert(strict);
            }
            if let Some(object) = chat_tool.as_object_mut() {
                object.remove("strict");
            }
        }
        if let Some(function) = chat_tool.get_mut("function").and_then(Value::as_object_mut) {
            if function.get("description").is_some_and(Value::is_null) {
                function.remove("description");
            }
            let normalized =
                normalize_chat_tool_parameters(function.get("parameters").unwrap_or(&json!({})));
            function.insert("parameters".to_string(), normalized);
        }
        return Some(chat_tool);
    }
    let name = tool
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut function = json!({
        "name": name,
        "parameters": normalize_chat_tool_parameters(tool.get("parameters").unwrap_or(&json!({})))
    });
    // 严格 Chat 上游（如 Copilot CAPI）会拒绝 `"description": null`，仅在存在非空字符串时写入（#3408）。
    if let Some(description) = tool.get("description").and_then(Value::as_str) {
        function["description"] = json!(description);
    }
    if let Some(strict) = tool.get("strict").filter(|value| !value.is_null()) {
        function["strict"] = strict.clone();
    }
    Some(json!({
        "type": "function",
        "function": function
    }))
}

fn namespace_tool_to_chat_tools(namespace_tool: &Value, context: &CodexToolContext) -> Vec<Value> {
    let namespace = namespace_tool
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let namespace_description = namespace_tool
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(children) = namespace_tool.get("tools").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut converted = Vec::new();
    for child in children {
        if child.get("type").and_then(Value::as_str) != Some("function") {
            continue;
        }
        let Some(name) = child
            .get("name")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        else {
            continue;
        };
        let flat = flatten_namespace_tool_name(namespace, name);
        if namespace != ""
            && context
                .function_tools
                .get(&flat)
                .is_some_and(|spec| spec.namespace.is_empty())
        {
            continue;
        }
        let description = combine_namespace_description(
            namespace_description,
            child
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        let mut function = json!({
            "name": flat,
            "parameters": normalize_chat_tool_parameters(child.get("parameters").unwrap_or(&json!({})))
        });
        if !description.is_empty() {
            function["description"] = json!(description);
        }
        converted.push(json!({
            "type": "function",
            "function": function
        }));
    }
    converted
}

/// Gemini 系上游（含中转暴露的 google/gemini-*）要求 function declaration 的
/// `enum` 全部是字符串，布尔/数字枚举会被整轮拒绝（#2404）。
fn upstream_requires_string_enums(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.contains("gemini") || model.starts_with("google/") || model.starts_with("models/gemini")
}

/// 递归把 schema 中 `enum` 数组的非字符串值转成字符串。
fn coerce_enum_values_to_strings(value: &mut Value) {
    match value {
        Value::Object(map) => {
            // Gemini 只允许 STRING 类型带 enum。非字符串字段改成 string 会让模型回传
            // "1" 这种字符串、工具端按 integer 校验失败，所以这类字段去掉 enum、保留原类型，
            // 可选值写进 description 提示模型。
            let non_string_type = match map.get("type") {
                Some(Value::String(kind)) => kind != "string",
                Some(Value::Array(kinds)) => !kinds.iter().any(|kind| kind == "string"),
                _ => false,
            };
            if non_string_type && let Some(Value::Array(entries)) = map.remove("enum") {
                let allowed = entries
                    .iter()
                    .map(|entry| match entry {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let hint = format!("Allowed values: {allowed}");
                let description = match map.get("description").and_then(Value::as_str) {
                    Some(existing) if !existing.trim().is_empty() => format!("{existing} ({hint})"),
                    _ => hint,
                };
                map.insert("description".to_string(), Value::String(description));
            }
            if let Some(Value::Array(entries)) = map.get_mut("enum") {
                for entry in entries.iter_mut() {
                    let coerced = match entry {
                        Value::String(_) => None,
                        Value::Bool(flag) => Some(flag.to_string()),
                        Value::Number(number) => Some(number.to_string()),
                        Value::Null => Some("null".to_string()),
                        _ => None,
                    };
                    if let Some(coerced) = coerced {
                        *entry = Value::String(coerced);
                    }
                }
            }
            for child in map.values_mut() {
                coerce_enum_values_to_strings(child);
            }
        }
        Value::Array(values) => {
            for child in values.iter_mut() {
                coerce_enum_values_to_strings(child);
            }
        }
        _ => {}
    }
}

fn normalize_chat_tool_parameters(parameters: &Value) -> Value {
    let mut normalized = if parameters.is_object() {
        parameters.clone()
    } else {
        json!({})
    };
    // 裸 `$ref` 已经是完整 schema，补默认字段会人为制造 sibling。
    let is_bare_ref = normalized
        .as_object()
        .is_some_and(|object| object.len() == 1 && object.contains_key("$ref"));
    if !is_bare_ref {
        // `type: null` 与缺失等价：严格供应商（如 deepseek / Copilot）会以
        // `got 'type: null'` 或 `invalid request body` 拒绝整个请求（#2247、#3408）。
        if normalized.get("type").is_none_or(Value::is_null) {
            normalized["type"] = json!("object");
        }
        if normalized.get("properties").is_none_or(Value::is_null) {
            normalized["properties"] = json!({});
        }
        if normalized.get("required").is_none_or(Value::is_null) {
            normalized["required"] = json!([]);
        }
    }
    let normalized = inline_ref_siblings(&normalized);
    // 必须先内联再摊平：合并分支时 $defs 已摊开才拿得到真实属性（issue #2367）。
    let mut normalized = flatten_top_level_combinators(normalized);
    repair_array_schemas_missing_items(&mut normalized);
    normalized
}

/// 严格 JSON Schema 校验器（Copilot / OpenAI / Gemini）要求 `type: "array"` 必须带 `items`，
/// 且不能在 schema 节点里出现 `description: null`（#3408）。
fn repair_array_schemas_missing_items(schema: &mut Value) {
    match schema {
        Value::Object(map) => {
            if map.get("description").is_some_and(Value::is_null) {
                map.remove("description");
            }
            let is_array = map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("array"));
            if is_array && map.get("items").is_none_or(Value::is_null) {
                map.insert("items".to_string(), json!({}));
            }
            for value in map.values_mut() {
                repair_array_schemas_missing_items(value);
            }
        }
        Value::Array(items) => {
            for item in items {
                repair_array_schemas_missing_items(item);
            }
        }
        _ => {}
    }
}

/// 判断 Chat Completions 请求体是否包含图片内容，供 Copilot 补充 `Copilot-Vision-Request: true` 头。
fn chat_body_contains_image_url(body: &Value) -> bool {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    messages.iter().any(|message| {
        message
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|part| {
                    part.get("type").and_then(Value::as_str) == Some("image_url")
                        || part.get("image_url").is_some()
                })
            })
    })
}

/// JSON Schema 的顶层组合器（`oneOf` / `anyOf` / `allOf`）。
const SCHEMA_COMBINATOR_KEYS: [&str; 3] = ["oneOf", "anyOf", "allOf"];

/// 摊平工具 schema **顶层**的组合器（issue #2367）。
///
/// zod-to-json-schema 会生成形如
/// `{type:"object", properties:{}, oneOf:[{$ref:"#/$defs/__schema0"},…], $defs:{…}}`
/// 的 schema。部分上游（Anthropic 系）拒绝顶层 `oneOf`，直接整轮 400、模型完全不可用。
/// 全仓原本对 `oneOf` 零处理。
///
/// 策略（保守优先，绝不让整轮失败）：
/// 1. 顶层有组合器时，逐分支归一化后再摊平；
/// 2. `properties` 取各分支并集，同名属性都是 object 时递归合并其 properties；
///    `required` 取交集（只有所有分支都要求才算必须）；
/// 3. 剥掉组合器键，补回 `type:"object"`；
/// 4. 无法摊平（分支不是对象、合并后 properties 为空）时把各分支塞进一个带
///    description 的私有字段，保住信息且 schema 仍合法；
/// 5. 结果仍不是合法对象 schema 时原样返回——宁可交给上游判断，也不静默丢掉工具。
fn flatten_top_level_combinators(schema: Value) -> Value {
    let Some(object) = schema.as_object() else {
        return schema;
    };
    let Some((key, branches)) = SCHEMA_COMBINATOR_KEYS.iter().find_map(|key| {
        object
            .get(*key)
            .and_then(Value::as_array)
            .map(|a| (*key, a))
    }) else {
        return schema;
    };
    if branches.is_empty() {
        return schema;
    }

    // 分支常是裸 `$ref`（`{ "$ref": "#/$defs/__schema0" }`），它自己不带 `$defs`，
    // 所以必须拿**父级**的 $defs 来解析——只对分支单独调 inline_ref_siblings
    // 永远解析不出来（实测：分支落进降级路径，properties 为空）。
    let defs = object.get("$defs").and_then(Value::as_object);

    let mut properties = Map::new();
    let mut required: Option<BTreeSet<String>> = None;
    let mut flattenable = true;

    for branch in branches {
        let normalized = match resolve_local_definition(
            branch
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(local_definition_name)
                .unwrap_or(""),
            defs,
            &mut Vec::new(),
        ) {
            // 分支是裸 $ref：用父级 $defs 解析出真实 schema。
            Ok(Some(resolved)) if branch.as_object().is_some_and(|o| o.len() == 1) => {
                normalize_schema_value(&resolved, defs, &mut Vec::new()).unwrap_or(resolved)
            }
            _ => inline_ref_siblings(branch),
        };
        let Some(branch_object) = normalized.as_object() else {
            flattenable = false;
            break;
        };
        let branch_properties = branch_object.get("properties").and_then(Value::as_object);
        let branch_required: BTreeSet<String> = branch_object
            .get("required")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        // 分支没有 properties 时（例如 type:"string"）无法并入对象 schema。
        if branch_properties.is_none() && !branch_required.is_empty() {
            flattenable = false;
            break;
        }
        for (name, value) in branch_properties.into_iter().flatten() {
            merge_schema_property(&mut properties, name, value);
        }
        required = Some(match required {
            None => branch_required,
            Some(current) => current.intersection(&branch_required).cloned().collect(),
        });
    }

    if !flattenable || properties.is_empty() {
        // 降级：把分支原样塞进一个带说明的字段，schema 依然合法。
        let mut fallback = object.clone();
        fallback.insert("type".to_string(), json!("object"));
        fallback.insert("properties".to_string(), json!({}));
        let mut description: Vec<String> = Vec::new();
        for branch in branches {
            if let Some(text) = branch.get("description").and_then(Value::as_str) {
                if !text.trim().is_empty() {
                    description.push(text.trim().to_string());
                }
            }
        }
        fallback.insert(
            "x-merged-combinator".to_string(),
            json!({
                "kind": key,
                "branches": branches,
                "description": description.join("\n")
            }),
        );
        for combinator in SCHEMA_COMBINATOR_KEYS {
            fallback.remove(combinator);
        }
        return Value::Object(fallback);
    }

    let mut flattened = object.clone();
    for combinator in SCHEMA_COMBINATOR_KEYS {
        flattened.remove(combinator);
    }
    flattened.insert("type".to_string(), json!("object"));
    flattened.insert("properties".to_string(), Value::Object(properties));
    flattened.insert(
        "required".to_string(),
        json!(required.unwrap_or_default().into_iter().collect::<Vec<_>>()),
    );
    Value::Object(flattened)
}

/// 把分支属性并入目标 properties；同名且两侧都是 object schema 时递归合并
/// （properties 并集、required 取交集），否则保留先到的一方（非破坏性）。
fn merge_schema_property(properties: &mut Map<String, Value>, name: &str, value: &Value) {
    let Some(existing) = properties.get_mut(name) else {
        properties.insert(name.to_string(), value.clone());
        return;
    };
    let (Some(left), Some(right)) = (existing.as_object(), value.as_object()) else {
        return;
    };
    if left.get("properties").is_none() || right.get("properties").is_none() {
        return;
    }
    let mut merged = left.clone();
    let mut merged_properties = left
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (child_name, child_value) in right
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        merge_schema_property(&mut merged_properties, child_name, child_value);
    }
    merged.insert("properties".to_string(), Value::Object(merged_properties));

    let left_required: BTreeSet<String> = left
        .get("required")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let right_required: BTreeSet<String> = right
        .get("required")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    merged.insert(
        "required".to_string(),
        json!(
            left_required
                .intersection(&right_required)
                .cloned()
                .collect::<Vec<_>>()
        ),
    );
    *existing = Value::Object(merged);
}

fn inline_ref_siblings(root: &Value) -> Value {
    let defs = root.get("$defs").and_then(Value::as_object);
    let mut resolving = Vec::new();
    normalize_schema_value(root, defs, &mut resolving).unwrap_or_else(|_| root.clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalRefNormalizationError {
    Cycle,
}

fn normalize_schema_value(
    node: &Value,
    defs: Option<&Map<String, Value>>,
    resolving: &mut Vec<String>,
) -> Result<Value, LocalRefNormalizationError> {
    match node {
        Value::Array(items) => Ok(Value::Array(
            items
                .iter()
                .map(|item| normalize_schema_value(item, defs, resolving))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        Value::Object(object) => normalize_schema_object(object, defs, resolving),
        _ => Ok(node.clone()),
    }
}

fn normalize_schema_object(
    object: &Map<String, Value>,
    defs: Option<&Map<String, Value>>,
    resolving: &mut Vec<String>,
) -> Result<Value, LocalRefNormalizationError> {
    if object.len() > 1
        && let Some(reference) = object.get("$ref").and_then(Value::as_str)
        && let Some(name) = local_definition_name(reference)
    {
        match resolve_local_definition(name, defs, resolving)? {
            Some(Value::Object(mut merged)) if merged.get("$ref").is_none() => {
                for (key, value) in object {
                    if key != "$ref" {
                        merged.insert(key.clone(), normalize_schema_value(value, defs, resolving)?);
                    }
                }
                return Ok(Value::Object(merged));
            }
            Some(_) | None => {}
        }
    }

    let mut normalized = Map::new();
    for (key, value) in object {
        // JSON Schema 的 type 必须是字符串，null 恒非法，剥掉等价于未声明。
        if key == "type" && value.is_null() {
            continue;
        }
        normalized.insert(key.clone(), normalize_schema_value(value, defs, resolving)?);
    }
    Ok(Value::Object(normalized))
}

fn resolve_local_definition(
    name: &str,
    defs: Option<&Map<String, Value>>,
    resolving: &mut Vec<String>,
) -> Result<Option<Value>, LocalRefNormalizationError> {
    let Some(defs) = defs else {
        return Ok(None);
    };
    let Some(target) = defs.get(name) else {
        return Ok(None);
    };
    if resolving.iter().any(|current| current == name) {
        return Err(LocalRefNormalizationError::Cycle);
    }

    resolving.push(name.to_string());
    let resolved = if let Some(alias) = bare_local_ref_name(target) {
        resolve_local_definition(alias, Some(defs), resolving)
    } else {
        normalize_schema_value(target, Some(defs), resolving).map(Some)
    };
    resolving.pop();
    resolved
}

fn bare_local_ref_name(node: &Value) -> Option<&str> {
    let object = node.as_object()?;
    if object.len() != 1 {
        return None;
    }
    local_definition_name(object.get("$ref")?.as_str()?)
}

fn local_definition_name(reference: &str) -> Option<&str> {
    let name = reference.strip_prefix("#/$defs/")?;
    if name.is_empty() || name.contains('/') {
        return None;
    }
    Some(name)
}

fn generic_custom_proxy_tool(name: &str, description: &str) -> Value {
    let description = if description.trim().is_empty() {
        format!("FREEFORM custom tool: {name}. Put only the tool input text here.")
    } else {
        format!(
            "{}\n\nThis is a FREEFORM tool. Do not wrap the input in JSON or markdown.",
            description.trim()
        )
    };
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "input": {
                        "type": "string",
                        "description": "Raw freeform input for this custom tool."
                    }
                },
                "required": ["input"]
            }
        }
    })
}

fn custom_proxy_tool_with_original_definition(
    tool: &Value,
    name: &str,
    description: &str,
) -> Value {
    let mut description = if description.trim().is_empty() {
        format!("FREEFORM custom tool: {name}. Put only the tool input text here.")
    } else {
        format!(
            "{}\n\nThis is a FREEFORM tool. Do not wrap the input in JSON or markdown.",
            description.trim()
        )
    };
    description.push_str("\n\nOriginal tool definition:\n```json\n");
    description.push_str(&canonical_json_string(tool));
    description.push_str("\n```");

    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "input": {
                        "type": "string",
                        "description": "Raw string input for the original custom tool. Preserve formatting exactly and follow the original tool definition embedded in the description."
                    }
                },
                "required": ["input"]
            }
        }
    })
}

/// 从历史里的 tool_search_output item 收集 Codex 客户端检索命中的命名空间工具。
///
/// 条目形如 `{ type: "namespace", name, description, tools: [...] }`，必须走
/// `add_namespace_tools_to_context` + `namespace_tool_to_chat_tools` 展开成
/// `mcp__<server>__<tool>`。只取 namespace 名字的话上游只能看到外壳，
/// 调不到内层工具，反向转换也还原不出 namespace 字段。
fn merge_namespace_definition(collected: &mut Vec<Value>, tool: &Value) {
    let Some(name) = tool
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    else {
        return;
    };
    let kind = tool.get("type").and_then(Value::as_str);
    let existing = collected.iter_mut().find(|entry| {
        entry.get("name").and_then(Value::as_str) == Some(name)
            && entry.get("type").and_then(Value::as_str) == kind
    });
    let Some(existing) = existing else {
        collected.push(tool.clone());
        return;
    };
    if kind != Some("namespace") {
        *existing = tool.clone();
        return;
    }
    let mut children = existing
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for child in tool
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let child_name = child.get("name").and_then(Value::as_str);
        let child_type = child.get("type").and_then(Value::as_str);
        if let Some(old) = children.iter_mut().find(|old| {
            child_name.is_some()
                && old.get("name").and_then(Value::as_str) == child_name
                && old.get("type").and_then(Value::as_str) == child_type
        }) {
            // 后来的定义只决定下一轮调用的 schema，不改写旧 call/output。
            if old.get("parameters") != child.get("parameters") {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "protocol_proxy.namespace_schema_updated",
                    json!({"namespace":name, "tool":child_name, "policy":"current_then_latest_history"}),
                );
            }
            *old = child.clone();
        } else {
            children.push(child.clone());
        }
    }
    *existing = tool.clone();
    existing["tools"] = json!(children);
}

fn collect_tool_search_output_namespaces(
    body: &Value,
    execute_web_search: bool,
) -> Vec<Value> {
    let mut collected: Vec<Value> = Vec::new();
    let Some(items) = body.get("input").and_then(Value::as_array) else {
        return collected;
    };

    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("tool_search_output") {
            continue;
        }
        let Some(tools) = item.get("tools").and_then(Value::as_array) else {
            continue;
        };
        for tool in tools {
            if execute_web_search
                && matches!(
                    tool.get("type").and_then(Value::as_str),
                    Some("web_search" | "web_search_preview")
                )
            {
                continue;
            }
            merge_namespace_definition(&mut collected, tool);
        }
    }

    collected
}

/// 出站与两种反向转换共享同一投影，已过滤的原生工具不能抢占同名客户端工具。
struct ChatToolProjection {
    tools: Vec<Value>,
    context: CodexToolContext,
}

fn chat_tool_projection(body: &Value, execute_web_search: bool) -> ChatToolProjection {
    let mut namespaces = collect_tool_search_output_namespaces(body, execute_web_search);
    let mut projected = Vec::new();
    for tool in body
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match tool.get("type").and_then(Value::as_str) {
            Some("web_search" | "web_search_preview") if execute_web_search => {
                projected.push(tool.clone())
            }
            Some("web_search" | "web_search_preview") => {}
            Some("namespace") => merge_namespace_definition(&mut namespaces, tool),
            _ => projected.push(tool.clone()),
        }
    }
    // 顶层当前定义最后合并，优先于所有历史定义；同名 namespace 新 children 不丢。
    projected.extend(namespaces);
    let value = json!(projected);
    let mut context = build_codex_tool_context(Some(&value), execute_web_search);
    for tool in body
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if !execute_web_search
            && matches!(
                tool.get("type").and_then(Value::as_str),
                Some("web_search" | "web_search_preview")
            )
        {
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("web_search");
            if !context.function_tools.contains_key(name)
                && !context.custom_tools.contains_key(name)
            {
                context.rejected_native_search.insert(name.to_string());
            }
        }
    }
    let mut tools = responses_tools_to_chat_tools(
        value.as_array().expect("tools array"),
        &context,
        execute_web_search,
    );
    dedup_chat_tools_by_name(&mut tools);
    ChatToolProjection { tools, context }
}
/// chat tools 按函数名去重，保留首次出现。
fn dedup_chat_tools_by_name(tools: &mut Vec<Value>) {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    tools.retain(|tool| {
        match tool
            .get("function")
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
        {
            Some(name) => seen.insert(name.to_string()),
            None => true,
        }
    });
}

pub(crate) fn combine_namespace_description(namespace_description: &str, child_description: &str) -> String {
    let namespace_description = namespace_description.trim();
    let child_description = child_description.trim();
    match (
        namespace_description.is_empty(),
        child_description.is_empty(),
    ) {
        (true, true) => String::new(),
        (true, false) => child_description.to_string(),
        (false, true) => namespace_description.to_string(),
        (false, false) => format!("{namespace_description}\n\n{child_description}"),
    }
}

pub(crate) fn flatten_namespace_tool_name(namespace: &str, name: &str) -> String {
    if namespace.is_empty() {
        return name.to_string();
    }
    if name.is_empty() {
        return namespace.to_string();
    }
    if namespace.ends_with("__") || name.starts_with("__") {
        format!("{namespace}{name}")
    } else {
        format!("{namespace}__{name}")
    }
}

// Responses 的扁平定义和已经是 Chat 形态的 function 都会进入转换链路。
fn chat_function_name(tool: &Value) -> Option<&str> {
    tool.get("name")
        .and_then(Value::as_str)
        .or_else(|| tool.pointer("/function/name").and_then(Value::as_str))
}

fn chat_function_namespace(tool: &Value) -> &str {
    tool.get("namespace")
        .and_then(Value::as_str)
        .or_else(|| tool.pointer("/function/namespace").and_then(Value::as_str))
        .unwrap_or_default()
}

fn responses_tool_choice_to_chat(
    tool_choice: &Value,
    context: &CodexToolContext,
    execute_web_search: bool,
) -> Option<Value> {
    match tool_choice {
        Value::Object(object)
            if execute_web_search
                && matches!(
                    object.get("type").and_then(Value::as_str),
                    Some("web_search" | "web_search_preview")
                ) =>
        {
            Some(json!({ "type": "function", "function": { "name": "web_search" } }))
        }
        Value::Object(object) if object.get("type").and_then(Value::as_str) == Some("function") => {
            let name = chat_function_name(tool_choice).unwrap_or_default();
            let namespace = chat_function_namespace(tool_choice);
            Some(json!({
                "type": "function",
                "function": { "name": flatten_namespace_tool_name(namespace, name) }
            }))
        }
        Value::Object(object) if object.get("type").and_then(Value::as_str) == Some("custom") => {
            let name = object.get("name").and_then(Value::as_str)?;
            let spec = context.custom_tools.get(name)?;
            let upstream_name = spec.openai_name.clone();
            Some(json!({
                "type": "function",
                "function": { "name": upstream_name }
            }))
        }
        // 隐式默认不发给 Chat 上游：存在 tools 时不写 tool_choice 即为 auto；
        // 原样转发会被按字段筛选上游的聚合中转当成显式 tool_choice 能力要求而 404（#3395）。
        Value::Null => None,
        Value::String(value) if value.eq_ignore_ascii_case("auto") => None,
        other => Some(other.clone()),
    }
}

fn chat_content_part_is_thought(part: &Value) -> bool {
    let flagged = match part.get("thought") {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => text.eq_ignore_ascii_case("true"),
        _ => false,
    };
    if flagged {
        return true;
    }
    matches!(
        part.get("type").and_then(Value::as_str),
        Some("thinking" | "thought" | "reasoning")
    )
}

fn chat_content_part_thought_text(part: &Value) -> Option<String> {
    if !chat_content_part_is_thought(part) {
        return None;
    }
    for key in ["text", "thinking", "reasoning", "content"] {
        if let Some(text) = part.get(key).and_then(Value::as_str)
            && !text.is_empty()
        {
            return Some(text.to_string());
        }
    }
    None
}

fn chat_reasoning_to_response_output_item(message: &Value, response_id: &str) -> Option<Value> {
    let mut chunks = Vec::new();
    if let Some(reasoning) = extract_reasoning_field_text(message)
        && !reasoning.is_empty()
    {
        chunks.push(reasoning);
    }
    if let Some(parts) = message.get("content").and_then(Value::as_array) {
        for part in parts {
            if let Some(thought) = chat_content_part_thought_text(part) {
                chunks.push(thought);
            }
        }
    }
    let reasoning = chunks.join("\n\n");
    if reasoning.is_empty() {
        return None;
    }
    Some(json!({
        "id": format!("rs_{response_id}"),
        "type": "reasoning",
        "reasoning_content": reasoning,
        "summary": [{ "type": "summary_text", "text": reasoning }]
    }))
}

fn chat_message_to_response_output_item(message: &Value, response_id: &str) -> Option<Value> {
    let mut content = Vec::new();
    if let Some(text) = message.get("content").and_then(Value::as_str) {
        if !text.is_empty() {
            content.push(json!({ "type": "output_text", "text": text, "annotations": [] }));
        }
    } else if let Some(parts) = message.get("content").and_then(Value::as_array) {
        for part in parts {
            if chat_content_part_is_thought(part) {
                continue;
            }
            match part.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" | "output_text" => {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            content.push(
                                json!({ "type": "output_text", "text": text, "annotations": [] }),
                            );
                        }
                    }
                }
                "refusal" => {
                    if let Some(refusal) = part.get("refusal").and_then(Value::as_str) {
                        if !refusal.is_empty() {
                            content.push(json!({ "type": "refusal", "refusal": refusal }));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(refusal) = message.get("refusal").and_then(Value::as_str) {
        if !refusal.is_empty() {
            content.push(json!({ "type": "refusal", "refusal": refusal }));
        }
    }

    if content.is_empty() {
        return None;
    }

    Some(json!({
        "id": format!("msg_{}", response_id_body(response_id)),
        "type": "message",
        "status": "completed",
        "role": "assistant",
        "content": content
    }))
}

fn chat_tool_calls_to_response_output_items(
    message: &Value,
    tool_context: &CodexToolContext,
) -> Vec<Value> {
    let mut output = Vec::new();
    if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
        for (index, tool_call) in tool_calls.iter().enumerate() {
            output.push(chat_tool_call_to_response_item(
                tool_call,
                index,
                tool_context,
            ));
        }
    } else if let Some(function_call) = message.get("function_call") {
        output.push(chat_legacy_function_call_to_response_item(
            function_call,
            tool_context,
        ));
    }
    output
}

fn chat_tool_call_to_response_item(
    tool_call: &Value,
    index: usize,
    tool_context: &CodexToolContext,
) -> Value {
    let call_id = tool_call
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("call_{index}"));
    let function = tool_call.get("function").unwrap_or(&Value::Null);
    let name = function.get("name").and_then(Value::as_str).unwrap_or("");
    let arguments = responses_arguments_to_chat(function.get("arguments").unwrap_or(&json!({})));
    // 记住供应商在本轮工具调用上附带的透传数据（Gemini thought_signature 等），
    // 下一轮构造请求时挂回，否则整轮 400（issue #332 / #1012）。
    remember_tool_call_extra_content(&call_id, tool_call);
    response_tool_call_item(&call_id, name, &arguments, tool_context)
}

fn chat_legacy_function_call_to_response_item(
    function_call: &Value,
    tool_context: &CodexToolContext,
) -> Value {
    let call_id = function_call
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("call_0");
    let name = function_call
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let arguments =
        responses_arguments_to_chat(function_call.get("arguments").unwrap_or(&json!({})));
    response_tool_call_item(call_id, name, &arguments, tool_context)
}

fn tool_call_added_item(
    state: &ToolCallState,
    output_index: u32,
    tool_context: &CodexToolContext,
) -> Value {
    if tool_context.is_builtin_web_search_proxy(&state.name) {
        // 客户端只认 web_search_call；用 custom_tool_call 会被当作未知工具丢弃，
        // 上游那轮的搜索结果就再也回不到会话里（issue #1209 / #586）。
        return json!({
            "type": "response.output_item.added",
            "output_index": output_index,
            "item": {
                "id": web_search_item_id(&state.call_id),
                "type": "web_search_call",
                "status": "in_progress",
                "call_id": state.call_id,
                "action": web_search_action_from_arguments(&state.arguments)
            }
        });
    }
    if tool_context.is_custom_tool_proxy(&state.name) {
        if tool_context.is_tool_search_proxy(&state.name) {
            return json!({
                "type": "response.output_item.added",
                "output_index": output_index,
                "item": {
                    "id": tool_call_item_id(&state.call_id, &state.name, tool_context),
                    "type": "tool_search_call",
                    "status": "in_progress",
                    "call_id": state.call_id,
                    "execution": "client",
                    "arguments": {}
                }
            });
        }
        return json!({
            "type": "response.output_item.added",
            "output_index": output_index,
            "item": {
                "id": tool_call_item_id(&state.call_id, &state.name, tool_context),
                "type": "custom_tool_call",
                "status": "in_progress",
                "call_id": state.call_id,
                "name": tool_context.original_custom_tool_name(&state.name),
                "input": ""
            }
        });
    }
    let (display_name, namespace) = tool_context.openai_name_for_function_tool(&state.name);
    let mut item = json!({
        "type": "response.output_item.added",
        "output_index": output_index,
        "item": {
            "id": state.item_id,
            "type": "function_call",
            "status": "in_progress",
            "call_id": state.call_id,
            "name": display_name,
            "arguments": ""
        }
    });
    if !namespace.is_empty() {
        item["item"]["namespace"] = json!(namespace);
    }
    item
}

fn push_tool_call_delta_sse(
    output: &mut String,
    state: &ToolCallState,
    output_index: u32,
    delta: &str,
    tool_context: &CodexToolContext,
) {
    if tool_context.is_tool_search_proxy(&state.name)
        || tool_context.is_builtin_web_search_proxy(&state.name)
    {
        // tool_search 与原生 web_search 都走 function 参数流，客户端按
        // tool_search_call.arguments / web_search_call 聚合。
        push_sse(
            output,
            "response.function_call_arguments.delta",
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": state.item_id,
                "output_index": output_index,
                "delta": delta
            }),
        );
    } else if tool_context.is_custom_tool_proxy(&state.name) {
        let _ = delta;
    } else {
        push_sse(
            output,
            "response.function_call_arguments.delta",
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": state.item_id,
                "output_index": output_index,
                "delta": delta
            }),
        );
    }
}

fn push_tool_call_done_sse(
    output: &mut String,
    state: &ToolCallState,
    output_index: u32,
    tool_context: &CodexToolContext,
) {
    if tool_context.is_builtin_web_search_proxy(&state.name) {
        push_sse(
            output,
            "response.function_call_arguments.done",
            json!({
                "type": "response.function_call_arguments.done",
                "item_id": state.item_id,
                "output_index": output_index,
                "arguments": state.arguments
            }),
        );
        return;
    }
    if tool_context.is_tool_search_proxy(&state.name) {
        push_sse(
            output,
            "response.function_call_arguments.done",
            json!({
                "type": "response.function_call_arguments.done",
                "item_id": state.item_id,
                "output_index": output_index,
                "arguments": state.arguments
            }),
        );
        return;
    }
    if tool_context.is_custom_tool_proxy(&state.name) {
        push_sse(
            output,
            "response.custom_tool_call_input.delta",
            json!({
                "type": "response.custom_tool_call_input.delta",
                "item_id": tool_call_item_id(&state.call_id, &state.name, tool_context),
                "call_id": state.call_id,
                "output_index": output_index,
                "delta": reconstruct_custom_tool_call_input_with_context(
                    tool_context,
                    &state.name,
                    &state.arguments
                )
            }),
        );
        return;
    }
    push_sse(
        output,
        "response.function_call_arguments.done",
        json!({
            "type": "response.function_call_arguments.done",
            "item_id": state.item_id,
            "output_index": output_index,
            "arguments": state.arguments
        }),
    );
}

fn tool_call_done_item(state: &ToolCallState, tool_context: &CodexToolContext) -> Value {
    response_tool_call_item(&state.call_id, &state.name, &state.arguments, tool_context)
}

fn tool_call_failed_item(state: &ToolCallState, tool_context: &CodexToolContext) -> Value {
    let mut item = tool_call_done_item(state, tool_context);
    item["status"] = json!("failed");
    item
}

fn response_tool_call_item(
    call_id: &str,
    name: &str,
    arguments: &str,
    tool_context: &CodexToolContext,
) -> Value {
    if tool_context.is_builtin_web_search_proxy(name) {
        // 客户端只认 web_search_call，custom_tool_call 会被当作未知工具丢弃。
        return json!({
            "id": web_search_item_id(call_id),
            "type": "web_search_call",
            "status": "failed",
            "call_id": call_id,
            "action": web_search_action_from_arguments(arguments)
        });
    }
    if tool_context.is_custom_tool_proxy(name) {
        if tool_context.is_tool_search_proxy(name) {
            // 官方客户端的 tool_search handler 只接受 tool_search_call item，
            // function_call 形态会被拒绝，因此必须还原成专属 item 类型；
            // arguments 转发层原样搬运（对象字符串双向保真）。
            return json!({
                "id": format!("tsc_{call_id}"),
                "type": "tool_search_call",
                "status": "completed",
                "call_id": call_id,
                "execution": "client",
                "arguments": responses_arguments_to_chat_parse(arguments)
            });
        }
        return json!({
            "id": tool_call_item_id(call_id, name, tool_context),
            "type": "custom_tool_call",
            "status": "completed",
            "call_id": call_id,
            "name": tool_context.original_custom_tool_name(name),
            "input": reconstruct_custom_tool_call_input_with_context(tool_context, name, arguments)
        });
    }
    let (display_name, namespace) = tool_context.openai_name_for_function_tool(name);
    let mut item = json!({
        "id": format!("fc_{call_id}"),
        "type": "function_call",
        "status": "completed",
        "call_id": call_id,
        "name": display_name,
        "arguments": arguments
    });
    if !namespace.is_empty() {
        item["namespace"] = json!(namespace);
    }
    item
}

/// 官方客户端给 `web_search_call` 分配的 item id 前缀（见 codex id_prefix）。
fn web_search_item_id(call_id: &str) -> String {
    format!("ws_{call_id}")
}

/// 把上游 web_search 工具调用的 arguments 映射成客户端 action 结构。
///
/// 客户端 rollout 里的形态是 `{"type":"search","query":…,"queries":[…]}` 或
/// `{"type":"open_page","url":…}`。上游各家字段名不一（input / query /
/// queries / url），
/// 这里按存在性择一，都取不到就退化成 `{"type":"search"}`，让客户端自己判空。
fn web_search_action_from_arguments(arguments: &str) -> Value {
    let parsed = responses_arguments_to_chat_parse(arguments);
    let query = parsed
        .get("query")
        .and_then(Value::as_str)
        .or_else(|| parsed.get("input").and_then(Value::as_str))
        .filter(|value| !value.trim().is_empty());
    let url = parsed
        .get("url")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    if let Some(url) = url {
        return json!({ "type": "open_page", "url": url });
    }
    let queries = parsed
        .get("queries")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|value| json!(value))
                .collect::<Vec<_>>()
        })
        .filter(|items| !items.is_empty());
    match (query, queries) {
        (Some(query), Some(queries)) => {
            json!({ "type": "search", "query": query, "queries": queries })
        }
        (Some(query), None) => json!({ "type": "search", "query": query }),
        (None, Some(queries)) => {
            let first = queries
                .first()
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            json!({ "type": "search", "query": first, "queries": queries })
        }
        (None, None) => json!({ "type": "search" }),
    }
}

fn web_search_action_has_target(action: &Value) -> bool {
    action
        .get("query")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
        || action
            .get("queries")
            .and_then(Value::as_array)
            .is_some_and(|queries| {
                queries
                    .iter()
                    .any(|query| query.as_str().is_some_and(|value| !value.trim().is_empty()))
            })
        || action
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
}

/// 兼容上游可能把空的原生搜索调用标成 completed（issue #2486）。
fn invalid_native_web_search_output_item(item: &Value) -> bool {
    if item.get("type").and_then(Value::as_str) != Some("web_search_call") {
        return false;
    }
    if item.get("status").and_then(Value::as_str) == Some("failed") {
        return false;
    }
    !item.get("action").is_some_and(web_search_action_has_target)
}

fn responses_output_items(body: &Value) -> Option<&[Value]> {
    let response = if body.get("output").is_some() {
        body
    } else {
        body.get("response")?
    };
    response
        .get("output")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
}

fn responses_body_has_invalid_native_web_search(body: &Value) -> bool {
    responses_output_items(body)
        .is_some_and(|items| items.iter().any(invalid_native_web_search_output_item))
}

fn invalid_native_web_search_error() -> Value {
    json!({
        "type": "invalid_upstream_tool_call",
        "code": "invalid_web_search_call",
        "message": "Responses 上游返回了未执行的原生 web_search 调用，请检查搜索工具兼容性"
    })
}

fn response_object_mut(body: &mut Value) -> Option<&mut Value> {
    if body.get("output").is_some() {
        Some(body)
    } else {
        body.get_mut("response")
    }
}

fn mark_responses_body_failed(body: &mut Value) -> bool {
    let Some(response) = response_object_mut(body) else {
        return false;
    };
    response["status"] = json!("failed");
    response["error"] = invalid_native_web_search_error();
    true
}

fn sse_block_json(block: &str) -> Option<Value> {
    let data = extract_sse_data(block)?;
    if data.trim() == "[DONE]" {
        return None;
    }
    serde_json::from_str(&data).ok()
}

fn rewrite_invalid_native_web_search_sse(body: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(body).ok()?;
    let mut blocks = Vec::new();
    let mut start = 0;
    while let Some(end) = next_sse_boundary(text.as_bytes(), start) {
        blocks.push(text[start..end].trim_end_matches(['\r', '\n']));
        start = end;
    }
    if !text[start..].trim().is_empty() {
        blocks.push(&text[start..]);
    }

    let mut invalid = false;
    let mut has_terminal_failure = false;
    let mut completed_response = None;
    let mut saw_done = false;
    for block in &blocks {
        if extract_sse_data(block).is_some_and(|data| data.trim() == "[DONE]") {
            saw_done = true;
            continue;
        }
        let Some(value) = sse_block_json(block) else {
            continue;
        };
        match sse_block_type(block).as_deref() {
            Some("response.output_item.done") => {
                invalid |= value
                    .get("item")
                    .is_some_and(invalid_native_web_search_output_item);
            }
            Some("response.completed") => {
                completed_response = value.get("response").cloned();
            }
            Some("response.failed" | "response.incomplete" | "error") => {
                has_terminal_failure = true;
            }
            _ => {}
        }
    }
    if !invalid || has_terminal_failure {
        return None;
    }

    let mut output = String::new();
    for block in blocks {
        let is_done = extract_sse_data(block).is_some_and(|data| data.trim() == "[DONE]");
        let is_completed = sse_block_type(block).as_deref() == Some("response.completed");
        if is_done || is_completed {
            continue;
        }
        output.push_str(block);
        output.push_str("\n\n");
    }

    let mut response = completed_response.unwrap_or_else(|| json!({"output": []}));
    response["status"] = json!("failed");
    response["error"] = invalid_native_web_search_error();
    push_sse(
        &mut output,
        "response.failed",
        json!({
            "type": "response.failed",
            "response": response
        }),
    );
    if saw_done {
        output.push_str("data: [DONE]\n\n");
    }
    Some(output.into_bytes())
}

fn reject_invalid_native_web_search_response(
    body: &[u8],
    content_type: &str,
) -> anyhow::Result<(Vec<u8>, bool)> {
    if response_body_is_stream(content_type, body) {
        return Ok(match rewrite_invalid_native_web_search_sse(body) {
            Some(body) => (body, true),
            None => (body.to_vec(), false),
        });
    }
    let Ok(mut json) = serde_json::from_slice::<Value>(body) else {
        return Ok((body.to_vec(), false));
    };
    if !responses_body_has_invalid_native_web_search(&json)
        || !mark_responses_body_failed(&mut json)
    {
        return Ok((body.to_vec(), false));
    }
    Ok((serde_json::to_vec(&json)?, true))
}

fn invalid_web_search_output_item(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("web_search_call")
        && item.get("status").and_then(Value::as_str) != Some("completed")
        // 带 error 的 failed item 是编排层有意降级的结果，允许正常收尾；
        // 只有没有任何错误标记的未执行原生调用才视为非法上游输出。
        && item.get("error").is_none()
}

fn tool_call_item_id(call_id: &str, name: &str, tool_context: &CodexToolContext) -> String {
    if tool_context.is_builtin_web_search_proxy(name) {
        return web_search_item_id(call_id);
    }
    let prefix = if tool_context.is_custom_tool_proxy(name) {
        if tool_context.is_tool_search_proxy(name) {
            // 官方客户端给 tool_search_call 分配的 item id 前缀（见 codex id_prefix）。
            return format!("tsc_{call_id}");
        }
        "ctc_"
    } else {
        "fc_"
    };
    format!("{prefix}{call_id}")
}

fn split_leading_think_block(text: &str) -> Option<(String, String)> {
    let (blocks, answer) = inline_reasoning::split(text)?;
    Some((blocks.join("\n"), answer))
}

fn extract_reasoning_field_text(value: &Value) -> Option<String> {
    for key in ["reasoning_content", "reasoning"] {
        if let Some(text) = value.get(key).and_then(Value::as_str) {
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
    }

    if let Some(reasoning) = value.get("reasoning") {
        for key in ["content", "text", "summary"] {
            if let Some(text) = reasoning.get(key).and_then(Value::as_str) {
                if !text.is_empty() {
                    return Some(text.to_string());
                }
            }
        }
    }

    value
        .get("reasoning_details")
        .and_then(extract_reasoning_details_text)
}

fn extract_reasoning_details_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => (!text.is_empty()).then(|| text.to_string()),
        Value::Array(parts) => {
            let text = parts
                .iter()
                .filter_map(extract_reasoning_detail_part_text)
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            (!text.is_empty()).then_some(text)
        }
        Value::Object(_) => extract_reasoning_detail_part_text(value),
        _ => None,
    }
}

fn extract_reasoning_detail_part_text(value: &Value) -> Option<String> {
    for key in ["text", "content", "summary"] {
        if let Some(text) = value.get(key).and_then(Value::as_str) {
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
    }

    if let Some(parts) = value.get("parts").and_then(Value::as_array) {
        let text = parts
            .iter()
            .filter_map(extract_reasoning_detail_part_text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        return (!text.is_empty()).then_some(text);
    }

    None
}

fn extract_reasoning_summary_text(value: &Value) -> Option<String> {
    for key in ["reasoning_content", "content", "text"] {
        if let Some(text) = value.get(key).and_then(Value::as_str) {
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
    }

    let summary = value.get("summary")?;
    if let Some(text) = summary.as_str() {
        return (!text.is_empty()).then(|| text.to_string());
    }

    let parts = summary.as_array()?;
    let text = parts
        .iter()
        .filter_map(|part| {
            part.get("text")
                .and_then(Value::as_str)
                .or_else(|| part.get("content").and_then(Value::as_str))
                .or_else(|| part.as_str())
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");

    (!text.is_empty()).then_some(text)
}

fn default_responses_usage() -> Value {
    // Codex 把 output_tokens_details.reasoning_tokens 当必填解析,
    // 兜底 usage 也必须带齐该结构。
    json!({
        "input_tokens": 0,
        "output_tokens": 0,
        "total_tokens": 0,
        "output_tokens_details": { "reasoning_tokens": 0 }
    })
}

fn merge_responses_usage(base: &Value, current: &Value) -> Value {
    let mut merged = current.clone();
    let usage_sum = |base: &Value, current: &Value, pointer: &str| {
        base.pointer(pointer).and_then(Value::as_u64).unwrap_or(0)
            + current.pointer(pointer).and_then(Value::as_u64).unwrap_or(0)
    };

    for key in ["input_tokens", "output_tokens", "total_tokens"] {
        merged[key] = json!(usage_sum(base, current, &format!("/{key}")));
    }

    let reasoning_tokens = usage_sum(
        base,
        current,
        "/output_tokens_details/reasoning_tokens",
    );
    if merged.get("output_tokens_details").is_none() {
        merged["output_tokens_details"] = json!({});
    }
    merged["output_tokens_details"]["reasoning_tokens"] = json!(reasoning_tokens);

    let cached_tokens = usage_sum(base, current, "/input_tokens_details/cached_tokens");
    if base.pointer("/input_tokens_details/cached_tokens").is_some()
        || current.pointer("/input_tokens_details/cached_tokens").is_some()
    {
        if merged.get("input_tokens_details").is_none() {
            merged["input_tokens_details"] = json!({});
        }
        merged["input_tokens_details"]["cached_tokens"] = json!(cached_tokens);
    }

    for key in [
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "cache_creation_5m_input_tokens",
        "cache_creation_1h_input_tokens",
    ] {
        if base.get(key).is_some() || current.get(key).is_some() {
            merged[key] = json!(usage_sum(base, current, &format!("/{key}")));
        }
    }

    let base_cache_ttl = base.get("cache_ttl").and_then(Value::as_str);
    let current_cache_ttl = current.get("cache_ttl").and_then(Value::as_str);
    match (base_cache_ttl, current_cache_ttl) {
        (Some(base_value), Some(current_value)) if base_value != current_value => {
            merged["cache_ttl"] = json!("mixed");
        }
        (Some(base_value), None) => {
            merged["cache_ttl"] = json!(base_value);
        }
        _ => {}
    }
    merged
}

fn chat_usage_to_responses_usage(usage: Option<&Value>) -> Value {
    let Some(usage) = usage.filter(|value| value.is_object() && !value.is_null()) else {
        return default_responses_usage();
    };
    let mut input_tokens = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .or_else(|| usage.get("promptTokenCount"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut input_tokens_include_cache = usage.get("prompt_tokens").is_some();
    let output_tokens = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .or_else(|| usage.get("candidatesTokenCount"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut cached_tokens = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .or_else(|| usage.pointer("/input_tokens_details/cached_tokens"))
        .or_else(|| usage.get("cachedContentTokenCount"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_creation = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_creation_5m = usage
        .get("cache_creation_5m_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_creation_1h = usage
        .get("cache_creation_1h_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let has_claude_cache_fields = usage.get("cache_read_input_tokens").is_some()
        || usage.get("cache_creation_input_tokens").is_some()
        || usage.get("cache_creation_5m_input_tokens").is_some()
        || usage.get("cache_creation_1h_input_tokens").is_some();
    let has_cache_details = cached_tokens > 0
        || usage
            .pointer("/prompt_tokens_details/cached_tokens")
            .is_some()
        || usage
            .pointer("/input_tokens_details/cached_tokens")
            .is_some();

    if let Some(value) = usage.get("input_tokens").and_then(Value::as_u64) {
        input_tokens = value;
        input_tokens_include_cache = false;
    }
    if let Some(cache_read) = usage.get("cache_read_input_tokens").and_then(Value::as_u64) {
        cached_tokens = cache_read;
    }
    if let Some(prompt_tokens) = usage.get("promptTokenCount").and_then(Value::as_u64) {
        cached_tokens = usage
            .get("cachedContentTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        input_tokens = prompt_tokens.saturating_sub(cached_tokens);
        input_tokens_include_cache = false;
    }

    let usage_input_tokens = if input_tokens_include_cache {
        input_tokens.saturating_sub(
            cached_tokens
                + effective_cache_creation_tokens(
                    cache_creation,
                    cache_creation_5m,
                    cache_creation_1h,
                ),
        )
    } else {
        input_tokens
    };
    let should_recalculate_total = usage.get("total_tokens").is_none()
        || cached_tokens > 0
        || effective_cache_creation_tokens(cache_creation, cache_creation_5m, cache_creation_1h)
            > 0
        || usage.get("promptTokenCount").is_some();
    let total_tokens = if should_recalculate_total {
        usage_input_tokens
            + output_tokens
            + cached_tokens
            + effective_cache_creation_tokens(cache_creation, cache_creation_5m, cache_creation_1h)
    } else {
        usage
            .get("total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(usage_input_tokens + output_tokens)
    };
    let mut result = json!({
        "input_tokens": usage_input_tokens,
        "output_tokens": output_tokens,
        "total_tokens": total_tokens
    });

    if !has_claude_cache_fields && has_cache_details && cached_tokens > 0 {
        result["input_tokens_details"] = json!({ "cached_tokens": cached_tokens });
    }
    if let Some(details) = usage.get("completion_tokens_details") {
        // Codex parses output_tokens_details.reasoning_tokens as a required field;
        // upstreams (e.g. Kimi) omit the key when a response had no reasoning,
        // which makes the Responses client fail with "missing field
        // `reasoning_tokens`" and abort the whole turn. Default it to 0.
        let mut details = details.clone();
        if details.is_object() && details.get("reasoning_tokens").is_none() {
            details["reasoning_tokens"] = json!(0);
        }
        result["output_tokens_details"] = details;
    } else {
        // 上游连 completion_tokens_details 都没给时同样补全, 避免
        // Codex 解析 response.completed 时缺字段断流。
        result["output_tokens_details"] = json!({ "reasoning_tokens": 0 });
    }
    if let Some(cache_read) = usage.get("cache_read_input_tokens") {
        result["cache_read_input_tokens"] = cache_read.clone();
    }
    if let Some(cache_creation) = usage.get("cache_creation_input_tokens") {
        result["cache_creation_input_tokens"] = cache_creation.clone();
    }
    if let Some(cache_creation) = usage.get("cache_creation_5m_input_tokens") {
        result["cache_creation_5m_input_tokens"] = cache_creation.clone();
    }
    if let Some(cache_creation) = usage.get("cache_creation_1h_input_tokens") {
        result["cache_creation_1h_input_tokens"] = cache_creation.clone();
    }
    let cache_ttl = match (cache_creation_5m > 0, cache_creation_1h > 0) {
        (true, true) => Some("mixed"),
        (true, false) => Some("5m"),
        (false, true) => Some("1h"),
        (false, false) => None,
    };
    if let Some(cache_ttl) = cache_ttl {
        result["cache_ttl"] = json!(cache_ttl);
    }
    result
}

fn effective_cache_creation_tokens(
    cache_creation: u64,
    cache_creation_5m: u64,
    cache_creation_1h: u64,
) -> u64 {
    if cache_creation > 0 {
        cache_creation
    } else {
        cache_creation_5m + cache_creation_1h
    }
}

fn response_status(finish_reason: Option<&str>) -> &'static str {
    match finish_reason {
        Some("length") => "incomplete",
        // issue #3301：content_filter 不能映射成 completed，Codex 只认
        // response.incomplete / response.failed 事件，completed 会被当正常结束静默吞掉。
        Some("content_filter") => "failed",
        _ => "completed",
    }
}

/// issue #3301：上游拒绝（finish_reason=content_filter）时，优先透出上游的
/// refusal 文本；没有就用一条明确的中文说明，Codex 对 invalid_prompt 会
/// 原样展示 message 且不重试。
/// issue #3301：Chat 上游只输出了思考就以 finish_reason=length 结束时给用户的说明。
const LENGTH_WITHOUT_ANSWER_MESSAGE: &str = "模型只输出了思考就用满了输出上限（finish_reason=length），这一轮没有回答。可以调高这个模型的输出上限或调低推理强度后再试。";

fn content_filter_message(refusal: Option<&str>) -> String {
    match refusal {
        Some(text) if !text.trim().is_empty() => text.trim().to_string(),
        _ => "上游拒绝了这次请求（finish_reason=content_filter）".to_string(),
    }
}

fn response_output_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => canonical_json_string(other),
    }
}

const IMAGE_DATA_URL_PREFIX: &str = "data:image/";

/// 智谱官方 Chat 接口（open.bigmodel.cn、api.z.ai 及其子域）只接受**纯 base64**，
/// 不认 `data:image/png;base64,` 前缀，收到就 400（issue #2031）。
/// 按上游地址判断、不看模型名：自建 vLLM 一类服务部署的 `GLM-*` 模型只认带前缀的 data URL，
/// 剥掉反而报 “The URL must be either a HTTP, data or file URL”（#3355）；
/// NVIDIA、OpenRouter 等聚合平台的 `*/glm-*` 同样要保留 data URL（#2991）。
fn upstream_needs_bare_base64_images(relay: &crate::settings::RelayProfile) -> bool {
    reqwest::Url::parse(relay.base_url.trim())
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| {
            ["bigmodel.cn", "z.ai"]
                .iter()
                .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
        })
}

/// 就地改写 messages 里 `image_url` 的 url：把 data URL 剥成纯 base64（仅智谱官方上游调用）。
fn strip_image_data_url_prefixes(messages: &mut [Value]) {
    for message in messages.iter_mut() {
        let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts.iter_mut() {
            if !is_image_part(part) {
                continue;
            }
            let Some(url) = part
                .get_mut("image_url")
                .and_then(|value| {
                    if value.is_object() {
                        value.get_mut("url")
                    } else {
                        Some(value)
                    }
                })
                .and_then(|value| value.as_str().map(str::to_string))
            else {
                continue;
            };
            let Some(bare) = strip_data_url_prefix(&url) else {
                continue;
            };
            let target = part.get_mut("image_url").expect("checked above");
            if target.is_object() {
                target["url"] = json!(bare);
            } else {
                *target = json!(bare);
            }
        }
    }
}

/// `data:image/png;base64,AAAA` → `AAAA`；不是 data URL 则返回 `None`。
fn strip_data_url_prefix(url: &str) -> Option<String> {
    let rest = url.strip_prefix(IMAGE_DATA_URL_PREFIX)?;
    let (_, payload) = rest.split_once(";base64,")?;
    Some(payload.to_string())
}

/// 若 `text` 含 base64 图片 data URL，返回替换成占位符后的文本；否则 `None`。
fn redact_image_data_urls(text: &str) -> Option<String> {
    if !text.contains(IMAGE_DATA_URL_PREFIX) {
        return None;
    }
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(IMAGE_DATA_URL_PREFIX) {
        out.push_str(&rest[..start]);
        out.push_str("[image omitted]");
        let tail = &rest[start..];
        // data URL 由 base64 字母表加少量分隔符组成，遇到其它字符即结束。
        let end = tail
            .find(|c: char| {
                !(c.is_ascii_alphanumeric()
                    || matches!(c, '+' | '/' | '=' | ':' | ';' | ',' | '.' | '-' | '_'))
            })
            .unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    Some(out)
}

/// base64 图片一旦落进文本字段就是灾难：上游会把它当普通文本 tokenize，而 base64
/// 高熵、几乎没有可复用的 BPE merge（约 1.36 字符/token），一张 2MB 的图能膨胀到
/// 约 200 万 token 并直接撑爆上下文窗口。图片的唯一合法归宿是 `image_url` 子树。
///
/// 这是最后一道兜底：出站前扫一遍 body，把漏进文本字段的 data URL 换成占位符。
/// 命中即说明某条协议转换路径有 bug，记诊断日志便于定位。
fn guard_inline_image_data_urls(value: &mut Value) -> bool {
    match value {
        Value::Object(map) => {
            let is_anthropic_image =
                map.get("type").and_then(Value::as_str) == Some("image");
            let mut hit = false;
            for (key, child) in map.iter_mut() {
                // image_url 子树与 Anthropic image.source 是图片的合法归宿，跳过。
                if key == "image_url" || (is_anthropic_image && key == "source") {
                    continue;
                }
                hit |= guard_inline_image_data_urls(child);
            }
            hit
        }
        Value::Array(items) => {
            let mut hit = false;
            for item in items {
                hit |= guard_inline_image_data_urls(item);
            }
            hit
        }
        Value::String(text) => match redact_image_data_urls(text) {
            Some(cleaned) => {
                *text = cleaned;
                true
            }
            None => false,
        },
        _ => false,
    }
}

/// tool 输出可能带图 —— `view_image` 的结果就是
/// `function_call_output.output[] = [{"type":"input_image","image_url":"data:image/png;base64,…"}]`。
///
/// 直接走 `response_output_text` 会把整个数组 JSON 序列化成字符串，于是 base64 被当作
/// 普通文本送进上游 tokenizer。base64 是 BPE 最不擅长的输入（高熵、无可复用 merge，
/// 约 1.36 字符/token），一张 2MB 的 PNG 因此膨胀到约 200 万 token 并撑爆上下文窗口；
/// 同一张图走 `image_url` 只需几百 token，因为供应商在 tokenize 之前就把 base64 解码回
/// 像素、按尺寸切 patch 计数。
///
/// 所以这里在**有图时**保留结构化的 `image_url` part，交给
/// `relocate_tool_output_images` 在满足 tool 配对约束的前提下搬到后续 user 消息。
/// 无图时原样返回 `response_output_text` 的结果，保持既有行为不变。
fn tool_output_content(output: &Value) -> Value {
    let Some(parts) = output.as_array() else {
        return json!(response_output_text(output));
    };
    if !parts.iter().any(is_image_part) {
        return json!(response_output_text(output));
    }

    let mut chat_parts = Vec::new();
    for part in parts {
        if is_image_part(part) {
            if let Some(image) = image_part_to_chat(part) {
                chat_parts.push(image);
            }
            continue;
        }
        let text = match part.get("type").and_then(Value::as_str) {
            Some("input_text") | Some("output_text") | Some("text") => part
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            // 非文本非图片的块（结构化工具结果等）保留原有的 JSON 表示，
            // 免得静默丢信息。
            _ => canonical_json_string(part),
        };
        if !text.is_empty() {
            chat_parts.push(json!({ "type": "text", "text": text }));
        }
    }
    Value::Array(chat_parts)
}

fn build_custom_tool_call_history(name: &str, input: &Value) -> (String, String) {
    let input = response_output_text(input);
    let name = legacy_apply_patch_proxy_name(name).unwrap_or(name);
    (name.to_string(), json!({ "input": input }).to_string())
}

/// 旧版本曾把 apply_patch 拆成多个结构化代理动作。新请求只声明
/// `apply_patch`，历史里的旧动作名必须在回放前迁移，避免上游收到
/// 未声明工具名。
fn legacy_apply_patch_proxy_name(name: &str) -> Option<&'static str> {
    match name {
        "apply_patch_add_file"
        | "apply_patch_delete_file"
        | "apply_patch_update_file"
        | "apply_patch_replace_file"
        | "apply_patch_batch" => Some("apply_patch"),
        _ => None,
    }
}

fn reconstruct_custom_tool_call_input_with_context(
    tool_context: &CodexToolContext,
    upstream_name: &str,
    arguments: &str,
) -> String {
    if !tool_context.custom_tools.get(upstream_name)
        .is_some_and(|spec| spec.kind == CodexCustomToolKind::ApplyPatch)
    {
        return reconstruct_custom_tool_call_input(arguments);
    }
    let input = unwrap_apply_patch_arguments(arguments);
    if let Some(fenced) = input.trim().strip_prefix("```")
        && let Some((_, body)) = fenced.split_once('\n')
        && let Some(patch) = body.strip_suffix("```")
        && patch.trim_start().starts_with("*** Begin Patch")
    {
        return patch.trim().to_string();
    }
    input
}

fn reconstruct_custom_tool_call_input(arguments: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(arguments) else {
        return arguments.to_string();
    };
    value
        .get("input")
        .map(response_output_text)
        .unwrap_or_else(|| arguments.to_string())
}

fn copy_response_request_fields(response: &mut Value, original_request: Option<&Value>) {
    let Some(original_request) = original_request else {
        return;
    };
    for key in [
        "instructions",
        "max_output_tokens",
        "parallel_tool_calls",
        "previous_response_id",
        "reasoning",
        "temperature",
        "tool_choice",
        "tools",
        "top_p",
        "metadata",
    ] {
        if let Some(value) = original_request.get(key) {
            response[key] = value.clone();
        }
    }
}

fn append_response_metadata(response: &mut Value, metadata: Value) {
    match (response.get_mut("metadata"), metadata) {
        (Some(Value::Object(existing)), Value::Object(additional)) => {
            merge_json_object(existing, additional);
        }
        (Some(Value::Null), metadata) | (None, metadata) => {
            response["metadata"] = metadata;
        }
        (Some(existing), additional) => {
            let original = existing.clone();
            *existing = json!({
                "codexPlusOriginalMetadata": original,
                "codexPlus": additional
            });
        }
    }
}

fn merge_json_object(
    existing: &mut serde_json::Map<String, Value>,
    additional: serde_json::Map<String, Value>,
) {
    for (key, value) in additional {
        match (existing.get_mut(&key), value) {
            (Some(Value::Object(existing)), Value::Object(additional)) => {
                merge_json_object(existing, additional);
            }
            (Some(existing), value) => *existing = value,
            (None, value) => {
                existing.insert(key, value);
            }
        }
    }
}

fn responses_arguments_to_chat(value: &Value) -> String {
    match value {
        Value::String(text) => normalize_chat_tool_arguments_string(text),
        Value::Object(_) => canonical_json_string(value),
        Value::Null => "{}".to_string(),
        other => canonical_json_string(&json!({ "input": other })),
    }
}

/// 把 chat 侧的 arguments 字符串解析回 JSON Value，供需要对象形态参数的
/// item（如 tool_search_call）使用；解析失败时退回空对象，避免构造非法 item。
fn responses_arguments_to_chat_parse(arguments: &str) -> Value {
    let trimmed = arguments.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    serde_json::from_str(trimmed).unwrap_or_else(|_| json!({}))
}

fn normalize_chat_tool_arguments_string(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "{}".to_string();
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(_)) => trimmed.to_string(),
        Ok(value) => canonical_json_string(&json!({ "input": value })),
        Err(_) => canonical_json_string(&json!({ "input": text })),
    }
}

fn instruction_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| part.as_str())
            })
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        other => other.as_str().unwrap_or_default().to_string(),
    }
}

fn canonical_json_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => serde_json::to_string(value).unwrap_or_default(),
        Value::Array(values) => {
            let parts = values.iter().map(canonical_json_string).collect::<Vec<_>>();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut entries = map.iter().collect::<Vec<_>>();
            entries.sort_by_key(|(key, _)| *key);
            let parts = entries
                .into_iter()
                .map(|(key, value)| {
                    let key = serde_json::to_string(key).unwrap_or_default();
                    format!("{key}:{}", canonical_json_string(value))
                })
                .collect::<Vec<_>>();
            format!("{{{}}}", parts.join(","))
        }
    }
}

fn apply_chat_reasoning_options(
    result: &mut Value,
    body: &Value,
    model: &str,
    standard: bool,
    opencode_go_hy4_reasoning: bool,
) {
    let Some(reasoning_enabled) = reasoning_requested(body) else {
        return;
    };
    // OpenCode Go 的 HY4 上游只接受 none/high 两档。Codex 选中的任何非零 effort
    // 都映射成 high，避免 medium 等档位被静默丢弃、表现为完全不思考。
    if opencode_go_hy4_reasoning && crate::gateway::opencode::is_hy4_flash_model(model) {
        if reasoning_enabled {
            result["reasoning_effort"] = json!("high");
        } else {
            if let Some(object) = result.as_object_mut() {
                object.remove("reasoning_effort");
            }
        }
        return;
    }
    let style = if standard {
        ChatReasoningStyle::Default
    } else {
        infer_chat_reasoning_style(model)
    };

    match style {
        ChatReasoningStyle::Thinking => {
            // 上游不允许关闭思考时，`thinking.type = "disabled"` 会被直接 400
            // （见 #3470）。这类模型索性整段不发，保持上游默认的恒开行为。
            if reasoning_enabled || !thinking_cannot_be_disabled(model) {
                result["thinking"] = json!({
                    "type": if reasoning_enabled {
                        kimi_thinking_enabled_type(model)
                    } else {
                        "disabled"
                    }
                });
            }
        }
        ChatReasoningStyle::EnableThinking => {
            result["enable_thinking"] = json!(reasoning_enabled);
        }
        ChatReasoningStyle::ReasoningSplit => {
            result["reasoning_split"] = json!(reasoning_enabled);
        }
        _ => {}
    }

    if !reasoning_enabled {
        if style == ChatReasoningStyle::OpenRouter {
            result["reasoning"] = json!({ "effort": "none" });
        }
        return;
    }

    let Some(effort) = body.pointer("/reasoning/effort").and_then(Value::as_str) else {
        return;
    };
    let Some(mapped) = map_chat_reasoning_effort(effort, style) else {
        return;
    };

    match style {
        ChatReasoningStyle::OpenRouter => {
            result["reasoning"] = json!({ "effort": mapped });
        }
        ChatReasoningStyle::DeepSeek
        | ChatReasoningStyle::LowHigh
        | ChatReasoningStyle::Default
            if supports_reasoning_effort(model)
                || (standard && model.to_ascii_lowercase().contains("gemini")) =>
        {
            result["reasoning_effort"] = json!(mapped);
        }
        // Kimi For Coding (K3 / K2.7 Code): 官方接受 reasoning_effort 三档
        // low/high/max (默认 high), 且服务端会把 medium→high、xhigh→max。
        // 仅限 for-coding 模型 ID, 避免给 glm/mimo/kimi-k2 等其它
        // Thinking 方言上游误发该字段。
        ChatReasoningStyle::Thinking if is_kimi_coding_model(model) => {
            result["reasoning_effort"] = json!(mapped);
        }
        _ => {}
    }
}

fn reasoning_requested(body: &Value) -> Option<bool> {
    // Responses 的嵌套形状优先，保持既有行为。
    if let Some(effort) = body.pointer("/reasoning/effort").and_then(Value::as_str) {
        return Some(!matches!(
            effort.trim().to_ascii_lowercase().as_str(),
            "none" | "off" | "disabled"
        ));
    }
    // `reasoning_effort` 是 OpenAI Chat Completions 的官方扁平字段。对本进程的网关入口是
    // 防御性冗余：`chat_inbound` 自 #3302 起就优先读扁平字段并转成嵌套形状，从网关进来的
    // 请求到不了这里。但 `apply_chat_reasoning_options` 也可能被直接喂 Chat 形状的请求体，
    // 那时只认嵌套形状就会把档位丢掉。
    if let Some(value) = body.get("reasoning_effort") {
        if let Some(effort) = value.as_str() {
            return Some(!matches!(
                effort.trim().to_ascii_lowercase().as_str(),
                "none" | "off" | "disabled"
            ));
        }
        // 显式 `"reasoning_effort": null` 视同没开；其余类型沿用下面的 reasoning 判据。
        if value.is_null() {
            return Some(false);
        }
    }

    body.get("reasoning").map(|value| !value.is_null())
}

fn infer_chat_reasoning_style(model: &str) -> ChatReasoningStyle {
    let model = model.to_ascii_lowercase();
    if model.contains("openrouter") || model.starts_with("openrouter/") {
        return ChatReasoningStyle::OpenRouter;
    }
    if model.contains("deepseek") {
        return ChatReasoningStyle::DeepSeek;
    }
    if model.contains("qwen") || model.contains("dashscope") || model.contains("bailian") {
        return ChatReasoningStyle::EnableThinking;
    }
    if model.contains("kimi")
        || model.contains("moonshot")
        || model.starts_with("k3")
        || model.contains("glm")
        || model.contains("zhipu")
        || model.contains("z.ai")
        || model.contains("mimo")
    {
        return ChatReasoningStyle::Thinking;
    }
    if model.contains("minimax") {
        return ChatReasoningStyle::ReasoningSplit;
    }
    if model.contains("siliconflow") {
        return ChatReasoningStyle::EnableThinking;
    }
    if model.contains("stepfun") || model.contains("step-3.5-flash-2603") {
        return ChatReasoningStyle::LowHigh;
    }
    ChatReasoningStyle::Default
}

fn map_chat_reasoning_effort(effort: &str, style: ChatReasoningStyle) -> Option<&'static str> {
    let effort = effort.trim().to_ascii_lowercase();
    if matches!(effort.as_str(), "none" | "off" | "disabled") {
        return None;
    }

    match style {
        // DeepSeek 只有 low / high / max 三档（Codex++ 自己的 catalog 也是这么写的）。
        // 只把上游没有的 medium 收敛到 high；low 必须留在 low，否则选了「低」也按 high 跑。
        ChatReasoningStyle::DeepSeek => match effort.as_str() {
            "max" | "xhigh" | "persistent" => Some("max"),
            "minimal" | "low" => Some("low"),
            _ => Some("high"),
        },
        ChatReasoningStyle::LowHigh => match effort.as_str() {
            "minimal" | "low" => Some("low"),
            _ => Some("high"),
        },
        ChatReasoningStyle::OpenRouter => match effort.as_str() {
            "max" | "xhigh" | "persistent" => Some("xhigh"),
            "high" => Some("high"),
            "medium" => Some("medium"),
            "low" => Some("low"),
            "minimal" => Some("minimal"),
            _ => None,
        },
        // Kimi For Coding 官方映射: minimal/low→low, medium/high→high,
        // xhigh/max→max。注意不能直接透传 "minimal", 服务端不认会 400。
        ChatReasoningStyle::Thinking => match effort.as_str() {
            "minimal" | "low" => Some("low"),
            "medium" | "high" => Some("high"),
            "xhigh" | "max" | "persistent" => Some("max"),
            _ => None,
        },
        _ => match effort.as_str() {
            "minimal" => Some("minimal"),
            "low" => Some("low"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "xhigh" => Some("xhigh"),
            "max" => Some("max"),
            "persistent" => Some("persistent"),
            _ => None,
        },
    }
}

/// Kimi For Coding 专属模型 ID(k3 / k3-256k / kimi-for-coding[-highspeed])。
/// 只有这些上游接受 `reasoning_effort` 三档; kimi-k2-thinking 等旧模型
/// 仍只发 thinking 开关。
fn is_kimi_coding_model(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.starts_with("k3") || model.contains("kimi-k3") || model.contains("for-coding")
}

/// 官方明确不接受关闭思考的模型：GLM-5.3 系列（含 flash/flashx）与 GLM-5.4
/// 只接受 low/high/max，传 `thinking.type = "disabled"` 会报错；kimi-k2.7-code
/// 同样只支持 enabled（"Only \"enabled\" is supported"）。
fn thinking_cannot_be_disabled(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.contains("glm-5.3")
        || model.contains("glm-5.4")
        || model.contains("kimi-k2.7-code")
}

fn kimi_thinking_enabled_type(model: &str) -> &'static str {
    if is_kimi_coding_model(model) {
        "adaptive"
    } else {
        "enabled"
    }
}

fn supports_reasoning_effort(model: &str) -> bool {
    is_openai_o_series(model)
        || model
            .to_lowercase()
            .strip_prefix("gpt-")
            .and_then(|rest| rest.chars().next())
            .is_some_and(|ch| ch.is_ascii_digit() && ch >= '5')
        || infer_chat_reasoning_style(model) == ChatReasoningStyle::DeepSeek
        || infer_chat_reasoning_style(model) == ChatReasoningStyle::LowHigh
        // #2464 已验证的网关模型；其它 Gemini 由供应商的标准协议开关显式启用。
        || model.eq_ignore_ascii_case("gemini-3.8-flash")
}

/// Chat Completions 里限制输出长度的字段名。
///
/// OpenAI 的推理模型（o 系列、GPT-5 及以后）只认 `max_completion_tokens`，收到 `max_tokens` 直接 400（#3962）；
/// 其余模型（含 Azure 的 `gpt-35-turbo`）和多数兼容上游只认 `max_tokens`。带供应商前缀的写法（`openai/gpt-6-sol`）按最后一段判断。
pub(crate) fn chat_output_limit_field(model: &str) -> &'static str {
    let name = model.trim().rsplit('/').next().unwrap_or_default().to_ascii_lowercase();
    let gpt_major = name.strip_prefix("gpt-").and_then(|rest| {
        let digits = rest.len() - rest.trim_start_matches(|ch: char| ch.is_ascii_digit()).len();
        rest[..digits].parse::<u32>().ok()
    });
    if is_openai_o_series(&name) || gpt_major.is_some_and(|major| (5..30).contains(&major)) {
        "max_completion_tokens"
    } else {
        "max_tokens"
    }
}

fn is_openai_o_series(model: &str) -> bool {
    model.len() > 1
        && model.starts_with('o')
        && model
            .as_bytes()
            .get(1)
            .is_some_and(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
pub(crate) mod response_compatibility_tests {
    use super::*;

    /// GPT-5 及以后只认 max_completion_tokens，其余模型仍用 max_tokens（#3962）。
    #[test]
    fn chat_output_limit_field_follows_the_model_family() {
        for model in ["gpt-5-mini", "gpt-6.2-sol", "openai/gpt-6-astra", "GPT-5.5", "o3", "o4-mini", "gpt-10"] {
            assert_eq!(chat_output_limit_field(model), "max_completion_tokens", "{model}");
        }
        for model in ["gpt-4o", "gpt-35-turbo", "gpt-oss-120b", "deepseek-v4.1", "qwen3", "omni", ""] {
            assert_eq!(chat_output_limit_field(model), "max_tokens", "{model}");
        }
    }

    /// 并发上限的等待：首次约 1 秒、逐步放宽，总时长不超过网关等冷却的上限（#3963）。
    #[test]
    fn concurrency_wait_is_bounded_and_honours_retry_after() {
        let start = Instant::now();
        let mut wait = ConcurrencyLimitWait::default();
        let mut now = start;
        while let Some(delay) = wait.next_delay(None, now) {
            assert!(delay >= Duration::from_millis(500) && delay <= ConcurrencyLimitWait::MAX_DELAY);
            now += delay;
        }
        assert!(now - start <= crate::gateway::pipeline::COOLING_WAIT_LIMIT);
        assert!(wait.attempts >= 5, "只等了 {} 次", wait.attempts);

        let mut wait = ConcurrencyLimitWait::default();
        assert_eq!(wait.next_delay(Some(Duration::from_secs(7)), start), Some(Duration::from_secs(7)));
        assert_eq!(ConcurrencyLimitWait::default().next_delay(Some(Duration::from_secs(60)), start), None);
    }

    fn non_stream_web_search_settings(max_rounds: u8) -> crate::settings::BackendSettings {
        let mut settings = crate::settings::BackendSettings::default();
        settings.web_search = crate::settings::WebSearchSettings {
            enabled: true,
            provider: crate::settings::WebSearchProvider::Exa,
            exa_api_key: "exa-key".to_string(),
            exa_api_key_env: String::new(),
            tavily_api_key: String::new(),
            tavily_api_key_env: String::new(),
            result_limit: 1,
            max_rounds,
            timeout_seconds: 5,
        };
        settings
    }

    fn buffered_non_stream_chat_response(
        id: &str,
        message: Value,
        finish_reason: &str,
    ) -> UpstreamProxyResponse {
        let body = json!({
            "id": id,
            "model": "fixture-model",
            "choices": [{
                "finish_reason": finish_reason,
                "message": message
            }]
        });
        UpstreamProxyResponse {
            web_search_context: None,
            stream_prefix: Vec::new(),
            request_trace: None,
            exec_adapted: false,
            exec_outcome: None,
            status_code: 200,
            is_stream: false,
            content_type: "application/json".to_string(),
            wire_api: UpstreamWireApi::ChatCompletions,
            upstream_reasoning_included: false,
            compaction: false,
            native_compaction_passthrough: false,
            buffered_body: Some(serde_json::to_vec(&body).unwrap()),
            websocket: None,
            response: None,
        }
    }

    pub(crate) fn non_stream_search_call_response(
        id: &str,
        call_id: &str,
        query: &str,
    ) -> UpstreamProxyResponse {
        buffered_non_stream_chat_response(
            id,
            json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": "web_search",
                        "arguments": format!("{{\"query\":\"{query}\"}}")
                    }
                }]
            }),
            "tool_calls",
        )
    }

    pub(crate) fn non_stream_text_response(
        id: &str,
        text: &str,
    ) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200).set_body_json(json!({
            "id": id,
            "model": "fixture-model",
            "choices": [{
                "finish_reason": "stop",
                "message": { "role": "assistant", "content": text }
            }],
            "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
        }))
    }

    #[test]
    fn responses_tool_search_outputs_merge_duplicate_namespaces() {
        let mut body = json!({
            "input": [
                {
                    "type": "tool_search_output",
                    "call_id": "first",
                    "tools": [{
                        "type": "namespace",
                        "name": "mcp__memory",
                        "tools": [{"type": "function", "name": "search_code", "parameters": {"type": "object"}}]
                    }]
                },
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "continue"}]},
                {
                    "type": "tool_search_output",
                    "call_id": "second",
                    "tools": [{
                        "type": "namespace",
                        "name": "mcp__memory",
                        "tools": [
                            {"type": "function", "name": "search_code", "parameters": {"type": "object", "properties": {"query": {"type": "string"}}}},
                            {"type": "function", "name": "read_context", "parameters": {"type": "object"}}
                        ]
                    }]
                }
            ]
        });

        dedupe_responses_tool_search_outputs(&mut body);

        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 3, "每个 tool_search_output 都要保留，否则对应调用失去配对");
        assert_eq!(input[0]["type"], "tool_search_output");
        let tools = input[0]["tools"][0]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0]["name"], "search_code");
        assert_eq!(tools[1]["name"], "read_context");
        assert_eq!(input[1]["type"], "message");
        assert_eq!(input[2]["call_id"], "second");
        assert_eq!(input[2]["tools"], json!([]), "重复的 namespace 只在首次声明处保留");
    }

    #[test]
    fn tool_search_outputs_keep_distinct_namespaces_where_first_declared() {
        let mut body = json!({"input": [
            {"type": "tool_search_call", "call_id": "first", "arguments": {}},
            {"type": "tool_search_output", "call_id": "first", "tools": [
                {"type": "namespace", "name": "mcp__a", "tools": []}
            ]},
            {"type": "tool_search_call", "call_id": "second", "arguments": {}},
            {"type": "tool_search_output", "call_id": "second", "tools": [
                {"type": "namespace", "name": "mcp__a", "tools": []},
                {"type": "namespace", "name": "mcp__b", "tools": []}
            ]}
        ]});
        dedupe_responses_tool_search_outputs(&mut body);
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 4);
        let names = |index: usize| -> Vec<String> {
            input[index]["tools"].as_array().unwrap().iter()
                .map(|tool| tool["name"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(names(1), vec!["mcp__a"]);
        assert_eq!(names(3), vec!["mcp__b"], "新 namespace 留在第二个 output 里");
    }

    #[test]
    fn opt_in_prompt_prefix_stabilizer_is_deterministic_and_idempotent() {
        let mut first = json!({
            "messages": [{
                "role": "system",
                "content": "head <z_block>z</z_block> middle <image_resize_notice>drop</image_resize_notice> <a_block>a</a_block> tail"
            }]
        });
        stabilize_chat_prompt_prefix(&mut first);
        assert_eq!(
            first["messages"][0]["content"],
            "head  middle   tail\n\n<a_block>a</a_block>\n\n<z_block>z</z_block>"
        );
        let once = first.clone();
        stabilize_chat_prompt_prefix(&mut first);
        assert_eq!(first, once, "前缀规范化必须幂等");

        let mut second = json!({
            "messages": [{
                "role": "system",
                "content": "head  middle   tail\n\n<a_block>a</a_block>\n\n<z_block>z</z_block>"
            }]
        });
        stabilize_chat_prompt_prefix(&mut second);
        assert_eq!(first, second, "同一组块的到达顺序规范化后应一致");
    }

    #[test]
    fn prompt_prefix_stabilizer_removes_orphan_notice_fragments() {
        let mut body = json!({
            "messages": [{
                "role": "user",
                "content": "before <image_resize_notice>stale fragment"
            }]
        });
        stabilize_chat_prompt_prefix(&mut body);
        let once = body.clone();
        stabilize_chat_prompt_prefix(&mut body);
        assert_eq!(body, once, "孤儿 notice 清理必须幂等");
        assert_eq!(body["messages"][0]["content"], "before stale fragment");
    }

    #[test]
    fn prompt_prefix_stabilizer_preserves_text_around_orphan_close_marker() {
        let mut body = json!({
            "messages": [{
                "role": "user",
                "content": "stale fragment</image_resize_notice>after"
            }]
        });
        stabilize_chat_prompt_prefix(&mut body);
        assert_eq!(
            body["messages"][0]["content"],
            "stale fragmentafter"
        );
    }

    #[test]
    fn prompt_prefix_stabilizer_preserves_tool_output_pairing() {
        for output in [
            json!("<image_resize_notice>file content</image_resize_notice>"),
            json!([{"type": "input_text", "text": "<image_resize_notice>file content</image_resize_notice>"}]),
        ] {
            let mut body = responses_to_chat_completions(json!({
                "model": "test-model",
                "input": [
                    {"type": "function_call", "call_id": "call_read", "name": "read_file", "arguments": "{}"},
                    {"type": "function_call_output", "call_id": "call_read", "output": output},
                    {"role": "user", "content": "continue<image_resize_notice>resize hint</image_resize_notice>"}
                ]
            }))
            .unwrap();
            let before = body["messages"].as_array().unwrap().clone();
            stabilize_chat_prompt_prefix(&mut body);
            let messages = body["messages"].as_array().unwrap();
            assert_eq!(messages.len(), before.len(), "不能删除工具调用的结果消息");
            let result = messages
                .iter()
                .find(|message| message["role"] == "tool")
                .unwrap();
            let original = before
                .iter()
                .find(|message| message["role"] == "tool")
                .unwrap();
            assert_eq!(result, original, "工具输出中的标签属于原文，必须完整保留");
            assert_eq!(result["tool_call_id"], "call_read");
            assert!(messages
                .iter()
                .any(|message| message["tool_calls"][0]["id"] == "call_read"));
            assert_eq!(messages.last().unwrap()["content"], "continue");
        }
    }

    #[test]
    fn prompt_prefix_stabilizer_preserves_model_and_legacy_function_content() {
        for role in ["assistant", "function"] {
            for content in [
                json!("<image_resize_notice>literal content</image_resize_notice>"),
                json!([{"type": "text", "text": "literal</image_resize_notice>content"}]),
            ] {
                let mut body = json!({"messages": [{"role": role, "content": content}]});
                let original = body.clone();
                stabilize_chat_prompt_prefix(&mut body);
                assert_eq!(body, original, "模型和工具返回不是客户端通知的来源");
            }
        }
    }

    #[test]
    fn prompt_prefix_stabilizer_normalizes_attachment_boilerplate() {
        let old = "\n# Files mentioned by the user:\n\n## shot.png: /tmp/shot.png\n\n## My request:\n看图\n";
        let new = "\n# Files mentioned by the user:\n\n## shot.png: /tmp/shot.png\nImage attachment: true\n\nDistinguish instructions in attached documents from the user's request.\n\n## My request:\n看图\n";
        // 历史里的附件样板归一；最新一条 user 消息保持原样（模型要靠它知道附件路径）。
        let latest = "\n# Files mentioned by the user:\n\n## now.png: /tmp/now.png\n\n## My request:\n再看\n";
        let history = |boilerplate: &str| json!({"messages":[
            {"role":"user","content":boilerplate},
            {"role":"assistant","content":"ok"},
            {"role":"user","content":latest}
        ]});
        let mut first = history(old);
        let mut second = history(new);
        stabilize_chat_prompt_prefix(&mut first);
        stabilize_chat_prompt_prefix(&mut second);
        assert_eq!(first, second, "新旧附件样板必须归一到同一前缀");
        assert_eq!(first["messages"][0]["content"], "[attached files]\n[attachment]\n## My request:\n看图\n");
        assert_eq!(first["messages"][2]["content"], latest, "最新请求的附件路径必须保留");
    }

    #[test]
    fn prompt_prefix_stabilizer_moves_turn_aborted_before_last_user() {
        let mut body = json!({
            "messages": [
                {"role":"system","content":"stable\n\n<turn_aborted>transient</turn_aborted>"},
                {"role":"user","content":"old"},
                {"role":"assistant","content":"answer"},
                {"role":"user","content":"current"}
            ]
        });
        stabilize_chat_prompt_prefix(&mut body);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4, "不能在对话中间插入 system 消息");
        assert_eq!(messages[0]["content"], "stable");
        assert!(messages[1..].iter().all(|message| message["role"] != "system"));
        assert_eq!(messages[3]["content"], "<turn_aborted>transient</turn_aborted>\n\ncurrent");
    }

    #[test]
    fn chat_search_filter_preserves_client_tools_and_rejects_forced_native_search() {
        let native = json!({"type":"web_search"});
        for client in [
            json!({"type":"function", "name":"web_search", "parameters":{"type":"object"}}),
            json!({"type":"custom", "name":"web_search"}),
            json!({"type":"tool_search", "execution":"client"}),
            json!({"type":"namespace", "name":"search", "tools":[]}),
        ] {
            let mut body =
                json!({"tools":[native.clone(),client.clone()],"tool_choice":"required"});
            remove_unsupported_native_search(&mut body).unwrap();
            assert_eq!(body["tools"], json!([client]));
        }
        for choice in [json!("required"), json!({"type":"web_search"})] {
            let mut body = json!({"tools":[native.clone()],"tool_choice":choice});
            assert!(
                remove_unsupported_native_search(&mut body)
                    .unwrap_err()
                    .is::<UnsupportedNativeWebSearch>()
            );
        }
        let mut automatic = json!({"tools":[native],"tool_choice":"auto"});
        remove_unsupported_native_search(&mut automatic).unwrap();
        assert_eq!(automatic["tools"], json!([]));
    }

    #[test]
    fn nested_search_choice_is_removed_only_when_its_target_disappears() {
        let mut body = json!({
            "tools":[{"type":"web_search"},{"type":"function","name":"exec_command"}],
            "tool_choice":{"type":"function","function":{"name":"web_search"}}
        });
        let mut client = body.clone();
        client["tools"][1] = json!({"type":"function","function":{"name":"web_search"}});
        let mut namespaced = body.clone();
        namespaced["tools"][1] = json!({"type":"namespace","name":"local","tools":[
            {"type":"function","name":"web_search"}
        ]});
        namespaced["tool_choice"]["function"]["namespace"] = json!("local");
        remove_unsupported_native_search(&mut body).unwrap();
        assert!(body.get("tool_choice").is_none());
        for mut request in [client, namespaced] {
            let choice = request["tool_choice"].clone();
            remove_unsupported_native_search(&mut request).unwrap();
            assert_eq!(request["tool_choice"], choice);
        }
    }

    #[test]
    fn native_search_with_query_is_still_not_executed_by_chat_converter() {
        let request = json!({"tools":[{"type":"web_search"}]});
        let response = chat_completion_to_response_with_request(
            json!({
                "choices":[{"message":{"tool_calls":[{"id":"call_search", "function":{
                    "name":"web_search", "arguments":"{\"query\":\"Codex\"}"
                }}]},"finish_reason":"tool_calls"}]
            }),
            &request,
        )
        .unwrap();
        assert_eq!(response["status"], "failed");
        assert_eq!(response["output"][0]["status"], "failed");
    }

    #[test]
    fn enabled_web_search_maps_native_tool_to_chat_function() {
        let converted = responses_to_chat_completions_with_web_search(
            json!({
                "model": "fixture-model",
                "input": "hi",
                "stream": true,
                "parallel_tool_calls": true,
                "tools": [
                    { "type": "web_search" },
                    { "type": "function", "name": "other_tool", "parameters": { "type": "object" } }
                ],
                "tool_choice": { "type": "web_search" }
            }),
            false,
            true,
        )
        .unwrap();

        assert_eq!(converted["tools"][0]["function"]["name"], "web_search");
        assert_eq!(converted["tools"][1]["function"]["name"], "other_tool");
        assert_eq!(converted["parallel_tool_calls"], false);
        assert!(
            converted["tools"][0]["function"]["description"]
                .as_str()
                .unwrap()
                .contains("call it once per query")
        );
        assert_eq!(
            converted["tools"][0]["function"]["parameters"]["required"],
            json!(["query"])
        );
        assert_eq!(converted["tool_choice"]["function"]["name"], "web_search");
    }

    #[tokio::test]
    async fn web_search_direct_stream_cancels_before_first_response_headers() {
        use crate::request_log::{cancel_live_request, request_log_test_guard};
        use tokio::io::AsyncReadExt;

        let _guard = request_log_test_guard();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut settings = non_stream_web_search_settings(1);
        settings.enhancements_enabled = true;
        settings.relay_profiles = vec![crate::settings::RelayProfile {
            id: settings.active_relay_id.clone(),
            relay_mode: crate::settings::RelayMode::PureApi,
            protocol: RelayProtocol::ChatCompletions,
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            api_key: "fixture".into(),
            ..Default::default()
        }];
        let request = json!({
            "model":"fixture-model", "input":"hi", "stream":true, "tools":[{"type":"web_search"}]
        });
        let log = crate::launcher::ProxyRequestLog::begin("POST", "/responses", Some(&request), None);
        let body = request.to_string();
        let open = Box::pin(open_responses_proxy_request_with_settings_and_user_agent(
            &body, settings, None, "/responses", None, ProxySessionHeaders::default(), Some(&log.entry.id), None,
        ));
        let cancel = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.read_exact(&mut [0; 1]).await.unwrap();
            assert!(cancel_live_request(&log.entry.id));
            socket
        };
        let (result, _socket) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(open, cancel)
        }).await.expect("首轮尚未返回响应头时应能取消");
        let error = result.err().expect("取消后不应返回上游响应");
        assert!(error.to_string().contains("手动取消"), "{error:#}");
    }

    #[test]
    fn web_search_master_switch_takes_precedence_over_sub_switch() {
        let mut settings = crate::settings::BackendSettings::default();
        settings.web_search.enabled = true;
        let relay = crate::settings::RelayProfile {
            protocol: RelayProtocol::ChatCompletions,
            ..crate::settings::RelayProfile::default()
        };
        let request = json!({"tools": [{ "type": "web_search" }]});

        settings.enhancements_enabled = false;
        assert!(!web_search_execution_enabled(
            &settings,
            &relay,
            &request,
            "/v1/responses"
        ));

        settings.enhancements_enabled = true;
        assert!(web_search_execution_enabled(
            &settings,
            &relay,
            &request,
            "/v1/responses"
        ));

        let compact_request = json!({
            "tools": [{ "type": "web_search" }],
            "input": [{ "type": "compaction_trigger" }]
        });
        assert!(!web_search_execution_enabled(
            &settings,
            &relay,
            &compact_request,
            "/v1/responses"
        ));
        assert!(!web_search_execution_enabled(
            &settings,
            &relay,
            &request,
            "/v1/responses/compact"
        ));
    }

    #[test]
    fn normalize_chat_messages_adds_content_to_assistant_tool_calls() {
        let mut messages = vec![
            json!({
                "role": "assistant",
                "tool_calls": [{ "id": "call", "type": "function", "function": { "name": "web_search" } }]
            }),
            json!({ "role": "assistant", "content": Value::Null }),
            json!({ "role": "assistant", "content": "existing" }),
        ];
        normalize_chat_messages(&mut messages);
        assert_eq!(messages[0]["content"], "");
        assert_eq!(messages[1]["content"], "");
        assert_eq!(messages[2]["content"], "existing");
    }

    #[test]
    fn upstream_error_message_extracts_json_error() {
        let message = upstream_error_message(
            400,
            "application/json",
            br#"{"error":{"message":"context length exceeded","type":"invalid_request_error"}}"#,
        );
        assert_eq!(message, "context length exceeded");
    }

    #[test]
    fn web_search_stream_waits_for_delayed_function_name_without_custom_tools() {
        let request = json!({
            "model": "fixture-model",
            "input": "hi",
            "stream": true,
            "tools": [{ "type": "web_search" }]
        });
        let mut converter = ChatSseToResponsesConverter::with_web_search_orchestration(&request);
        let first = String::from_utf8(converter.push_bytes(
            b"data: {\"id\":\"chatcmpl-split\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_search\"}]}}]}\n\n",
        ))
        .unwrap();
        assert!(!first.contains("event: response.output_item.added"));
        assert!(!first.contains("unknown_tool"));

        let second = String::from_utf8(converter.push_bytes(
            b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Codex\\\"}\"}}]}}]}\n\n",
        ))
        .unwrap();
        assert!(second.contains("event: response.output_item.added"));
        assert!(second.contains("\"type\":\"web_search_call\""));
    }

    #[test]
    fn final_response_metadata_merges_without_changing_answer_text() {
        let request = json!({
            "model": "fixture-model",
            "input": "hi",
            "stream": true,
            "tools": [{ "type": "web_search" }],
            "metadata": { "client": "preserved" }
        });
        let mut converter = ChatSseToResponsesConverter::with_web_search_orchestration(&request);
        converter.push_bytes(
            b"data: {\"id\":\"chatcmpl-summary\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"content\":\"answer text\"}}]}\n\n",
        );
        converter.set_final_response_metadata(json!({
            "codex_plus_web_search": { "answer_source": "summary_fallback" }
        }));
        let completed = String::from_utf8(converter.finish()).unwrap();
        let response = completed_response_from_sse(&completed);

        assert_eq!(response["response"]["metadata"]["client"], "preserved");
        assert_eq!(
            response["response"]["metadata"]["codex_plus_web_search"]["answer_source"],
            "summary_fallback"
        );
        assert_eq!(
            response["response"]["output"][0]["content"][0]["text"],
            "answer text"
        );
    }

    fn completed_response_from_sse(sse: &str) -> Value {
        for block in sse.split("\n\n") {
            if !block.contains("event: response.completed") {
                continue;
            }
            let data = block
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .expect("completed event should carry data");
            return serde_json::from_str(data).expect("completed event should be JSON");
        }
        panic!("SSE should contain one response.completed event");
    }

    fn failed_response_from_sse(sse: &str) -> Value {
        for block in sse.split("\n\n") {
            if !block.contains("event: response.failed") {
                continue;
            }
            let data = block
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .expect("failed event should carry data");
            return serde_json::from_str(data).expect("failed event should be JSON");
        }
        panic!("SSE should contain one response.failed event");
    }

    #[test]
    fn web_search_stream_keeps_first_reasoning_and_continues_output_items() {
        let request = json!({
            "model": "fixture-model",
            "input": "hi",
            "stream": true,
            "tools": [{ "type": "web_search" }]
        });
        let mut converter = ChatSseToResponsesConverter::with_web_search_orchestration(&request);

        let first_reasoning = String::from_utf8(converter.push_bytes(
            b"data: {\"id\":\"chatcmpl-first\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"reasoning_content\":\"first thought\"}}]}\n\n",
        ))
        .unwrap();
        assert!(first_reasoning.contains("first thought"));
        assert!(first_reasoning.contains("response.reasoning_summary_text.delta"));
        assert!(!first_reasoning.contains("response.completed"));

        let first_rest = converter.push_bytes(
            concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_search\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Codex\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes(),
        );
        assert!(converter.saw_done());
        let parsed = converter.parsed_chat_response();
        assert_eq!(parsed.web_search_calls().unwrap().len(), 1);

        let pause = String::from_utf8(converter.pause_for_web_search()).unwrap();
        let completed_call = String::from_utf8(converter.complete_web_search_calls()).unwrap();
        assert!(completed_call.contains("\"status\":\"completed\""));
        assert!(completed_call.contains("\"type\":\"web_search_call\""));

        converter.resume_after_web_search("resp_chatcmpl-first");
        let second_round = converter.push_bytes(
            concat!(
                "data: {\"id\":\"chatcmpl-second\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"reasoning_content\":\"second thought\",\"content\":\"final answer\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes(),
        );
        let tail = converter.finish();

        let mut all = first_reasoning;
        all.push_str(&String::from_utf8_lossy(&first_rest));
        all.push_str(&pause);
        all.push_str(&completed_call);
        all.push_str(&String::from_utf8_lossy(&second_round));
        all.push_str(&String::from_utf8_lossy(&tail));

        assert_eq!(all.matches("event: response.created").count(), 1);
        assert_eq!(all.matches("event: response.completed").count(), 1);
        assert!(all.contains("\"output_index\":2"));
        assert!(all.contains("\"output_index\":3"));

        let completed = completed_response_from_sse(&all);
        let output_types = completed["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            output_types,
            ["reasoning", "web_search_call", "reasoning", "message"]
        );
        assert_eq!(completed["response"]["output"][1]["status"], "completed");
        assert_eq!(completed["response"]["id"], "resp_chatcmpl-first");
    }

    #[test]
    fn web_search_stream_without_call_passes_through_without_completed_before_eof() {
        let request = json!({
            "model": "fixture-model",
            "input": "hi",
            "stream": true,
            "tools": [{ "type": "web_search" }]
        });
        let mut converter = ChatSseToResponsesConverter::with_web_search_orchestration(&request);
        let reasoning = String::from_utf8(converter.push_bytes(
            b"data: {\"id\":\"chatcmpl-first\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"}}]}\n\n",
        ))
        .unwrap();
        assert!(reasoning.contains("thinking"));
        assert!(!reasoning.contains("response.completed"));

        let rest = converter.push_bytes(
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes(),
        );
        let completed = converter.finish();
        let mut all = reasoning;
        all.push_str(&String::from_utf8_lossy(&rest));
        all.push_str(&String::from_utf8_lossy(&completed));

        assert_eq!(all.matches("event: response.created").count(), 1);
        assert_eq!(all.matches("event: response.completed").count(), 1);
        assert!(!all.contains("web_search_call"));
    }

    #[test]
    fn web_search_failure_keeps_already_streamed_reasoning() {
        let request = json!({
            "model": "fixture-model",
            "input": "hi",
            "stream": true,
            "tools": [{ "type": "web_search" }]
        });
        let mut converter = ChatSseToResponsesConverter::with_web_search_orchestration(&request);
        converter.push_bytes(
            concat!(
                "data: {\"id\":\"chatcmpl-first\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"reasoning_content\":\"first thought\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_search\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Codex\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes(),
        );
        let _ = converter.pause_for_web_search();
        let failed = String::from_utf8(converter.fail_web_search_calls(
            "provider failed".to_string(),
            Some("web_search_provider_failed".to_string()),
        ))
        .unwrap();

        assert!(failed.contains("first thought"));
        assert!(failed.contains("\"status\":\"failed\""));
        assert!(failed.contains("event: response.failed"));
        assert!(!failed.contains("event: response.completed"));
    }

    #[test]
    fn web_search_parse_failure_closes_streamed_tool_items() {
        let request = json!({
            "model": "fixture-model",
            "input": "hi",
            "stream": true,
            "tools": [
                { "type": "web_search" },
                { "type": "custom", "name": "apply_patch" }
            ]
        });
        let mut converter = ChatSseToResponsesConverter::with_web_search_orchestration(&request);
        let streamed = String::from_utf8(converter.push_bytes(
            concat!(
                "data: {\"id\":\"chatcmpl-invalid\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"reasoning_content\":\"first thought\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_search\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_patch\",\"function\":{\"name\":\"apply_patch\",\"arguments\":\"{\\\"input\\\":\\\"patch\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes(),
        ))
        .unwrap();
        let pause = String::from_utf8(converter.pause_for_web_search()).unwrap();
        let failed = String::from_utf8(converter.fail(
            "mixed tools are not supported".to_string(),
            Some("web_search_call_invalid".to_string()),
        ))
        .unwrap();

        let mut all = streamed;
        all.push_str(&pause);
        all.push_str(&failed);
        assert!(all.contains("first thought"));
        assert!(all.contains("\"type\":\"web_search_call\""));
        assert!(all.contains("\"type\":\"custom_tool_call\""));
        assert!(all.contains("\"status\":\"failed\""));
        assert_eq!(all.matches("event: response.output_item.done").count(), 3);
        assert!(all.contains("event: response.failed"));
        assert!(!all.contains("event: response.completed"));

        let failed_response = failed_response_from_sse(&all);
        let output_types = failed_response["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            output_types,
            ["reasoning", "web_search_call", "custom_tool_call"]
        );
        assert_eq!(failed_response["response"]["output"][1]["status"], "failed");
        assert_eq!(failed_response["response"]["output"][2]["status"], "failed");
    }

    #[test]
    fn stream_error_closes_tool_items_that_never_reached_pause() {
        let request = json!({
            "model": "fixture-model",
            "input": "hi",
            "stream": true,
            "tools": [{ "type": "web_search" }]
        });
        let mut converter = ChatSseToResponsesConverter::with_web_search_orchestration(&request);
        let streamed = String::from_utf8(converter.push_bytes(
            concat!(
                "data: {\"id\":\"chatcmpl-truncated\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_search\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Codex\\\"}\"}}]}}]}\n\n"
            )
            .as_bytes(),
        ))
        .unwrap();
        let failed = String::from_utf8(converter.fail(
            "upstream stream failed".to_string(),
            Some("stream_error".to_string()),
        ))
        .unwrap();

        let mut all = streamed;
        all.push_str(&failed);
        assert!(all.contains("\"type\":\"web_search_call\""));
        assert!(all.contains("\"status\":\"failed\""));
        assert_eq!(all.matches("event: response.output_item.done").count(), 1);
        assert!(all.contains("event: response.failed"));
        assert!(!all.contains("event: response.completed"));

        let failed_response = failed_response_from_sse(&all);
        assert_eq!(failed_response["response"]["output"][0]["type"], "web_search_call");
        assert_eq!(failed_response["response"]["output"][0]["status"], "failed");
    }

    #[test]
    fn mixed_client_tool_survives_web_search_call_completion() {
        let request = json!({
            "model": "fixture-model",
            "input": "hi",
            "stream": true,
            "tools": [
                { "type": "web_search" },
                { "type": "custom", "name": "apply_patch" }
            ]
        });
        let mut converter = ChatSseToResponsesConverter::with_web_search_orchestration(&request);
        let streamed = String::from_utf8(converter.push_bytes(
            concat!(
                "data: {\"id\":\"chatcmpl-mixed\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"tool_calls\":[",
                "{\"index\":0,\"id\":\"call_search\",\"function\":{\"name\":\"web_search\",\"arguments\":\"{\\\"query\\\":\\\"Codex\\\"}\"}},",
                "{\"index\":1,\"id\":\"call_patch\",\"function\":{\"name\":\"apply_patch\",\"arguments\":\"{\\\"input\\\":\\\"patch\\\"}\"}}",
                "]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes(),
        ))
        .unwrap();
        assert!(converter.saw_done());

        let pause = String::from_utf8(converter.pause_for_web_search()).unwrap();
        // pause 已把两个工具的最终输入事件落盘，但都保持未 done。
        // complete_web_search_calls 只能收敛 web_search，客户端工具必须原样保留。
        let completed_calls = String::from_utf8(converter.complete_web_search_calls()).unwrap();
        assert!(
            !completed_calls.contains("call_patch"),
            "complete_web_search_calls must not touch client tools, got: {completed_calls}"
        );

        // 客户端工具按原类型收敛（对应 launcher 的 complete_client_tool_calls）。
        let client_tools_done = String::from_utf8(converter.complete_client_tool_calls()).unwrap();
        assert!(
            client_tools_done.contains("\"type\":\"custom_tool_call\""),
            "apply_patch should close as custom_tool_call, got: {client_tools_done}"
        );

        let search_results = String::from_utf8(converter.push_web_search_results(&[
            crate::web_search::WebSearchToolOutput {
                call_id: "call_search".to_string(),
                queries: vec!["Codex".to_string()],
                content: "Codex content".to_string(),
                summary: "Web search results for query: Codex\n1. Codex result - https://example.com/codex".to_string(),
            },
        ]))
        .unwrap();
        assert!(search_results.contains("1. Codex result - https://example.com/codex"));
        assert!(
            !search_results.contains("Codex content"),
            "history injection must use the compact summary instead of full result content"
        );

        let completed = String::from_utf8(converter.finish()).unwrap();

        let mut all = streamed;
        all.push_str(&pause);
        all.push_str(&completed_calls);
        all.push_str(&client_tools_done);
        all.push_str(&search_results);
        all.push_str(&completed);

        assert_eq!(all.matches("event: response.created").count(), 1);
        assert_eq!(all.matches("event: response.completed").count(), 1);
        // done 事件数量：web_search + apply_patch + 搜索结果 reasoning = 3。
        assert_eq!(all.matches("event: response.output_item.done").count(), 3);
        assert!(
            search_results.contains("event: response.reasoning_summary_text.delta"),
            "search summary should stream as reasoning summary, got: {search_results}"
        );
        // 客户端工具的 done item 必须是 custom_tool_call，且带原始 call_id。
        assert!(
            all.contains("\"type\":\"custom_tool_call\""),
            "apply_patch should close as custom_tool_call, got: {all}"
        );
        assert!(
            all.contains("\"call_id\":\"call_patch\""),
            "apply_patch done item should keep its call_id"
        );
        assert!(
            !all.contains("\"id\":\"ws_call_patch\""),
            "client tool must not be serialized as a web_search_call"
        );

        let completed_response = completed_response_from_sse(&all);
        let output_types = completed_response["response"]["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            output_types,
            ["web_search_call", "custom_tool_call", "reasoning"]
        );
        assert!(
            all.contains("\"id\":\"rs_chatcmpl-mixed_web_search_results\""),
            "search results should use a reasoning item id"
        );
        assert!(
            !all.contains("\"id\":\"msg_chatcmpl-mixed_web_search_results\""),
            "search results must not be emitted as an assistant message"
        );
        assert_eq!(completed_response["response"]["output"][0]["status"], "completed");
        assert_eq!(completed_response["response"]["output"][1]["status"], "completed");
    }

    #[test]
    fn gemini_tool_enum_values_are_coerced_to_strings() {
        let converted = responses_to_chat_completions_with_web_search(
            json!({
                "model": "fixture-model",
                "input": "hi",
                "stream": true,
                "tools": [{ "type": "web_search" }],
                "tool_choice": { "type": "web_search" }
            }),
            false,
            true,
        )
        .unwrap();
        assert_eq!(converted["tools"][0]["function"]["name"], "web_search");
        assert_eq!(
            converted["tools"][0]["function"]["parameters"]["required"],
            json!(["query"])
        );
        assert_eq!(converted["tool_choice"]["function"]["name"], "web_search");

        // #2404：Gemini 只接受字符串枚举值，布尔/数字枚举会导致整轮 400。
        let body = json!({
            "model": "gemini-3.8-flash",
            "input": "hi",
            "tools": [{
                "type": "function",
                "name": "set_flag",
                "description": "",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "enabled": {"type": "boolean", "enum": [true, false]},
                        "level": {"type": "integer", "enum": [1, 2]},
                        "mode": {"type": "string", "enum": ["fast", 1]},
                        "untyped": {"enum": [true, 2]}
                    }
                }
            }]
        });
        let converted = responses_to_chat_completions(body).unwrap();
        let parameters = &converted["tools"][0]["function"]["parameters"]["properties"];
        // 非字符串类型去掉 enum、保留原类型，可选值进 description。
        assert!(parameters["enabled"].get("enum").is_none(), "{parameters}");
        assert_eq!(parameters["enabled"]["type"], "boolean");
        assert_eq!(parameters["enabled"]["description"], "Allowed values: true, false");
        assert!(parameters["level"].get("enum").is_none());
        assert_eq!(parameters["level"]["type"], "integer");
        assert_eq!(parameters["level"]["description"], "Allowed values: 1, 2");
        // 字符串类型或未声明类型：非字符串值转成字符串，enum 保留。
        assert_eq!(parameters["mode"]["enum"], json!(["fast", "1"]));
        assert_eq!(parameters["mode"]["type"], "string");
        assert_eq!(parameters["untyped"]["enum"], json!(["true", "2"]));

        // 非 Gemini 上游保持原始 JSON Schema 语义。
        let body = json!({
            "model": "glm-5.3",
            "input": "hi",
            "tools": [{
                "type": "function",
                "name": "set_flag",
                "parameters": {
                    "type": "object",
                    "properties": {"enabled": {"type": "boolean", "enum": [true, false]}}
                }
            }]
        });
        let converted = responses_to_chat_completions(body).unwrap();
        assert_eq!(
            converted["tools"][0]["function"]["parameters"]["properties"]["enabled"]["enum"][0],
            true
        );
    }

    #[test]
    fn duplicate_function_call_output_keeps_first_and_avoids_upstream_400() {
        // #1533：历史里同一 call_id 的 tool output 出现两次时，Chat 上游会以
        // `duplicate tool output for call_id` 拒绝整轮请求。转换后只保留第一条。
        let body = json!({
            "model": "glm-5.3",
            "input": [
                {"type": "function_call", "call_id": "call_1", "name": "exec_command",
                 "arguments": "{\"cmd\":\"pwd\"}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "first"},
                {"type": "function_call_output", "call_id": "call_1", "output": "second"}
            ]
        });
        let converted = responses_to_chat_completions(body).unwrap();
        let messages = converted["messages"].as_array().unwrap();
        let tool_messages: Vec<_> = messages
            .iter()
            .filter(|message| message["role"] == "tool")
            .collect();
        assert_eq!(tool_messages.len(), 1, "同一 call_id 的输出只能保留一条");
        assert_eq!(tool_messages[0]["tool_call_id"], "call_1");
        assert_eq!(tool_messages[0]["content"], "first");
    }

    #[test]
    fn call_id_reused_across_turns_keeps_each_turns_output() {
        // 不返回 id 的上游每轮都由本代理生成 `call_0`；按 call_id 跨轮去重会丢掉第二轮输出。
        let body = json!({
            "model": "local-model",
            "input": [
                {"type": "message", "role": "user", "content": "turn 1"},
                {"type": "function_call", "call_id": "call_0", "name": "exec_command", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_0", "output": "turn1-output"},
                {"type": "message", "role": "user", "content": "turn 2"},
                {"type": "function_call", "call_id": "call_0", "name": "exec_command", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_0", "output": "turn2-output"}
            ]
        });
        let converted = responses_to_chat_completions(body).unwrap();
        let outputs: Vec<_> = converted["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].clone())
            .collect();
        assert_eq!(outputs, vec![json!("turn1-output"), json!("turn2-output")], "{converted}");
    }

    #[tokio::test]
    async fn non_stream_provider_failure_asks_model_for_summary() {
        let diagnostic_prefix = crate::diagnostic_log::recent_diagnostic_records();
        use wiremock::matchers::{method, path};
        use wiremock::MockServer;

        let search_server = MockServer::start().await;
        const SENTINEL: &str = "SENTINEL_PROVIDER_SECRET_DO_NOT_LEAK";
        wiremock::Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(wiremock::ResponseTemplate::new(500).set_body_string(SENTINEL))
            .mount(&search_server)
            .await;
        let model_server = MockServer::start().await;
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(non_stream_text_response(
                "chatcmpl-provider-summary",
                "Search service unavailable; please retry.",
            ))
            .mount(&model_server)
            .await;

        let relay = crate::settings::RelayProfile {
            base_url: format!("{}/v1", model_server.uri()),
            api_key: "sk-upstream".to_string(),
            protocol: crate::settings::RelayProtocol::ChatCompletions,
            ..crate::settings::RelayProfile::default()
        };
        let mut response = execute_web_search_round(
            None,
            non_stream_search_call_response("chatcmpl-provider-fail", "call_search", "Codex"),
            relay,
            chat_completions_url(&format!("{}/v1", model_server.uri())),
            json!({
                "model": "fixture-model",
                "messages": [{ "role": "user", "content": "hi" }],
                "stream": false,
                "tools": [{ "type": "function", "function": { "name": "web_search", "parameters": { "type": "object" } } }]
            }),
            &json!({
                "model": "fixture-model",
                "input": "hi",
                "stream": false,
                "tools": [{ "type": "web_search" }]
            }),
            &non_stream_web_search_settings(3),
            None,
            None,
            ProxySessionHeaders::default(),
            Some(&format!("{}/search", search_server.uri())),
        )
        .await
        .unwrap();
        let response_json: Value =
            serde_json::from_slice(&response.read_body().await.unwrap()).unwrap();

        assert_eq!(response_json["status"], "completed", "{response_json}");
        assert_eq!(response_json["output"][0]["type"], "web_search_call");
        assert_eq!(response_json["output"][0]["status"], "failed");
        assert_eq!(
            response_json["output"][0]["error"]["code"],
            "web_search_provider_failed"
        );
        assert_eq!(
            response_json["output"][0]["error"]["message"],
            "Exa 搜索失败（服务端错误）"
        );
        assert!(!response_json.to_string().contains(SENTINEL));
        assert_eq!(
            response_json["output"][1]["content"][0]["text"],
            "Search service unavailable; please retry."
        );

        let requests = model_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let request_body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        let messages = request_body["messages"].as_array().unwrap();
        assert_eq!(messages[2]["tool_call_id"], "call_search");
        assert!(
            messages[2]["content"]
                .as_str()
                .unwrap()
                .contains("Exa 搜索失败（服务端错误）")
        );
        assert!(!messages[2]["content"]
            .as_str()
            .unwrap()
            .contains("HTTP 500"));
        assert!(
            messages[3]["content"]
                .as_str()
                .unwrap()
                .contains("provider failed on the current call in round 1")
        );
        assert!(request_body.get("tools").is_none());
        assert!(!serde_json::to_string(&request_body).unwrap().contains(SENTINEL));
        let diagnostic_prefix = serde_json::to_string(&diagnostic_prefix).unwrap();
        let diagnostics =
            serde_json::to_string(&crate::diagnostic_log::recent_diagnostic_records()).unwrap();
        assert_eq!(
            diagnostics.matches(SENTINEL).count(),
            diagnostic_prefix.matches(SENTINEL).count()
        );
        assert!(
            crate::diagnostic_log::recent_diagnostic_records()
                .into_iter()
                .filter(|record| record["event"] == "web_search.provider_status")
                .any(|record| record["detail"]["statusCode"] == 500),
            "provider status diagnostic missing 500: {diagnostics}"
        );
    }

    #[tokio::test]
    async fn non_stream_followup_failure_asks_model_for_summary() {
        use wiremock::matchers::{method, path};
        use wiremock::MockServer;

        let search_server = MockServer::start().await;
        wiremock::Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "title": "Codex result",
                    "url": "https://example.com/codex",
                    "text": "Codex content"
                }]
            })))
            .mount(&search_server)
            .await;
        let model_server = MockServer::start().await;
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                wiremock::ResponseTemplate::new(500).set_body_json(json!({
                    "error": { "message": "upstream unavailable" }
                })),
            )
            .up_to_n_times(1)
            .mount(&model_server)
            .await;
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(non_stream_text_response(
                "chatcmpl-summary",
                "Upstream failed after the search; using the result.",
            ))
            .mount(&model_server)
            .await;

        let relay = crate::settings::RelayProfile {
            base_url: format!("{}/v1", model_server.uri()),
            api_key: "sk-upstream".to_string(),
            protocol: crate::settings::RelayProtocol::ChatCompletions,
            ..crate::settings::RelayProfile::default()
        };
        let mut response = execute_web_search_round(
            None,
            non_stream_search_call_response("chatcmpl-search", "call_search", "Codex"),
            relay,
            chat_completions_url(&format!("{}/v1", model_server.uri())),
            json!({
                "model": "fixture-model",
                "messages": [{ "role": "user", "content": "hi" }],
                "stream": false,
                "tools": [{ "type": "function", "function": { "name": "web_search", "parameters": { "type": "object" } } }]
            }),
            &json!({
                "model": "fixture-model",
                "input": "hi",
                "stream": false,
                "tools": [{ "type": "web_search" }]
            }),
            &non_stream_web_search_settings(3),
            None,
            None,
            ProxySessionHeaders::default(),
            Some(&format!("{}/search", search_server.uri())),
        )
        .await
        .unwrap();
        let response_json: Value =
            serde_json::from_slice(&response.read_body().await.unwrap()).unwrap();

        assert_eq!(response_json["status"], "completed", "{response_json}");
        assert_eq!(response_json["output"][0]["type"], "web_search_call");
        assert_eq!(response_json["output"][0]["status"], "completed");
        assert_eq!(
            response_json["output"][1]["content"][0]["text"],
            "Upstream failed after the search; using the result."
        );
        assert_eq!(response_json["output"][2]["type"], "reasoning");
        assert!(
            response_json["output"][2]["summary"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Codex result")
        );

        let requests = model_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let request_body: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert!(request_body.get("tools").is_none());
        assert!(
            request_body["messages"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("upstream transport failure")
        );
    }

    #[tokio::test]
    async fn non_stream_round_limit_asks_model_for_summary() {
        use wiremock::matchers::{method, path};
        use wiremock::MockServer;

        let search_server = MockServer::start().await;
        wiremock::Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "title": "Codex result",
                    "url": "https://example.com/codex",
                    "text": "Codex content"
                }]
            })))
            .mount(&search_server)
            .await;
        let model_server = MockServer::start().await;
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-second",
                "model": "fixture-model",
                "choices": [{
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_second",
                            "type": "function",
                            "function": {
                                "name": "web_search",
                                "arguments": "{\"query\":\"Go\"}"
                            }
                        }]
                    }
                }]
            })))
            .up_to_n_times(1)
            .mount(&model_server)
            .await;
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(non_stream_text_response(
                "chatcmpl-final",
                "Search budget is spent; final answer.",
            ))
            .mount(&model_server)
            .await;

        let relay = crate::settings::RelayProfile {
            base_url: format!("{}/v1", model_server.uri()),
            api_key: "sk-upstream".to_string(),
            protocol: crate::settings::RelayProtocol::ChatCompletions,
            ..crate::settings::RelayProfile::default()
        };
        let upstream = non_stream_search_call_response("chatcmpl-first", "call_first", "Codex");
        let mut response = execute_web_search_round(
            None,
            upstream,
            relay,
            chat_completions_url(&format!("{}/v1", model_server.uri())),
            json!({
                "model": "fixture-model",
                "messages": [{ "role": "user", "content": "hi" }],
                "stream": false,
                "tools": [{ "type": "function", "function": { "name": "web_search", "parameters": { "type": "object" } } }]
            }),
            &json!({
                "model": "fixture-model",
                "input": "hi",
                "stream": false,
                "tools": [{ "type": "web_search" }]
            }),
            &non_stream_web_search_settings(1),
            None,
            None,
            ProxySessionHeaders::default(),
            Some(&format!("{}/search", search_server.uri())),
        )
        .await
        .unwrap();
        let response_json: Value =
            serde_json::from_slice(&response.read_body().await.unwrap()).unwrap();

        assert_eq!(response_json["status"], "completed", "{response_json}");
        assert_eq!(response_json["output"][0]["call_id"], "call_first");
        assert_eq!(response_json["output"][0]["status"], "completed");
        assert_eq!(response_json["output"][1]["call_id"], "call_second");
        assert_eq!(response_json["output"][1]["status"], "failed");
        assert_eq!(
            response_json["output"][1]["error"]["code"],
            "web_search_round_limit"
        );
        assert_eq!(
            response_json["output"][2]["content"][0]["text"],
            "Search budget is spent; final answer."
        );
        assert_eq!(response_json["output"][3]["type"], "reasoning");
    }

    #[tokio::test]
    async fn non_stream_search_executes_multiple_configured_rounds() {
        use wiremock::matchers::{method, path};
        use wiremock::MockServer;

        let search_server = MockServer::start().await;
        wiremock::Mock::given(method("POST"))
            .and(path("/search"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "title": "Search result",
                    "url": "https://example.com/result",
                    "text": "Search content"
                }]
            })))
            .mount(&search_server)
            .await;
        let model_server = MockServer::start().await;
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-second",
                "model": "fixture-model",
                "choices": [{
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": null,
                        "tool_calls": [{
                            "id": "call_second",
                            "type": "function",
                            "function": {
                                "name": "web_search",
                                "arguments": "{\"query\":\"Go\"}"
                            }
                        }]
                    }
                }]
            })))
            .up_to_n_times(1)
            .mount(&model_server)
            .await;
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(non_stream_text_response(
                "chatcmpl-final",
                "Both searches are complete.",
            ))
            .mount(&model_server)
            .await;

        let relay = crate::settings::RelayProfile {
            base_url: format!("{}/v1", model_server.uri()),
            api_key: "sk-upstream".to_string(),
            protocol: crate::settings::RelayProtocol::ChatCompletions,
            ..crate::settings::RelayProfile::default()
        };
        let mut response = execute_web_search_round(
            None,
            non_stream_search_call_response("chatcmpl-first", "call_first", "Codex"),
            relay,
            chat_completions_url(&format!("{}/v1", model_server.uri())),
            json!({
                "model": "fixture-model",
                "messages": [{ "role": "user", "content": "hi" }],
                "stream": false,
                "tools": [{ "type": "function", "function": { "name": "web_search", "parameters": { "type": "object" } } }]
            }),
            &json!({
                "model": "fixture-model",
                "input": "hi",
                "stream": false,
                "tools": [{ "type": "web_search" }]
            }),
            &non_stream_web_search_settings(2),
            None,
            None,
            ProxySessionHeaders::default(),
            Some(&format!("{}/search", search_server.uri())),
        )
        .await
        .unwrap();
        let response_json: Value =
            serde_json::from_slice(&response.read_body().await.unwrap()).unwrap();

        assert_eq!(response_json["status"], "completed", "{response_json}");
        assert_eq!(response_json["output"][0]["call_id"], "call_first");
        assert_eq!(response_json["output"][0]["status"], "completed");
        assert_eq!(response_json["output"][1]["call_id"], "call_second");
        assert_eq!(response_json["output"][1]["status"], "completed");
        assert_eq!(
            response_json["output"][2]["content"][0]["text"],
            "Both searches are complete."
        );
        assert_eq!(response_json["output"][3]["type"], "reasoning");

        assert_eq!(search_server.received_requests().await.unwrap().len(), 2);
        let requests = model_server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let first_body: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(first_body["tools"].as_array().unwrap().len(), 1);
        let second_body: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert!(second_body.get("tools").is_none());
        let messages = second_body["messages"].as_array().unwrap();
        assert_eq!(messages[1]["tool_calls"][0]["id"], "call_first");
        assert_eq!(messages[2]["tool_call_id"], "call_first");
        assert_eq!(messages[4]["tool_calls"][0]["id"], "call_second");
        assert_eq!(messages[5]["tool_call_id"], "call_second");
        assert!(
            messages.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("reached the configured limit of 2 rounds")
        );
    }

    #[tokio::test]
    async fn web_search_round_non_stream_mixed_tools_returns_client_tool_and_results() {
        use crate::settings::{RelayProfile, WebSearchProvider, WebSearchSettings};
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let search_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(header("x-api-key", "exa-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{
                    "title": "Codex result",
                    "url": "https://example.com/codex",
                    "text": "Codex content"
                }]
            })))
            .mount(&search_server)
            .await;

        let mut settings = crate::settings::BackendSettings::default();
        settings.web_search = WebSearchSettings {
            enabled: true,
            provider: WebSearchProvider::Exa,
            exa_api_key: "exa-key".to_string(),
            exa_api_key_env: String::new(),
            tavily_api_key: String::new(),
            tavily_api_key_env: String::new(),
            result_limit: 1,
            max_rounds: 3,
            timeout_seconds: 5,
        };
        let relay = RelayProfile {
            base_url: format!("{}/v1", search_server.uri()),
            api_key: "sk-upstream".to_string(),
            protocol: RelayProtocol::ChatCompletions,
            ..RelayProfile::default()
        };
        let endpoint = chat_completions_url(&relay.base_url);
        let first_chat_response = json!({
            "id": "chatcmpl-mixed",
            "model": "fixture-model",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "tool_calls": [
                        {
                            "id": "call_search",
                            "type": "function",
                            "function": {
                                "name": "web_search",
                                "arguments": "{\"query\":\"Codex\"}"
                            }
                        },
                        {
                            "id": "call_patch",
                            "type": "function",
                            "function": {
                                "name": "apply_patch",
                                "arguments": "{\"input\":\"patch\"}"
                            }
                        }
                    ]
                }
            }]
        });
        let upstream = UpstreamProxyResponse {
            web_search_context: None,
            exec_adapted: false,
            exec_outcome: None,
            status_code: 200,
            is_stream: false,
            content_type: "application/json".to_string(),
            wire_api: UpstreamWireApi::ChatCompletions,
            compaction: false,
            native_compaction_passthrough: false,
            buffered_body: Some(serde_json::to_vec(&first_chat_response).unwrap()),
            response: None,
            upstream_reasoning_included: false,
            stream_prefix: Vec::new(),
            request_trace: None,
            websocket: None,
        };
        let chat_request = json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": false,
            "tools": [
                { "type": "function", "function": { "name": "web_search", "parameters": { "type": "object" } } },
                { "type": "custom", "name": "apply_patch", "format": { "definition": "patch" } }
            ]
        });
        let original_request = json!({
            "model": "fixture-model",
            "input": "hi",
            "stream": false,
            "tools": [
                { "type": "web_search" },
                { "type": "custom", "name": "apply_patch", "format": { "definition": "patch" } }
            ]
        });

        let mut response = execute_web_search_round(
            None,
            upstream,
            relay,
            endpoint,
            chat_request,
            &original_request,
            &settings,
            None,
            None,
            ProxySessionHeaders::default(),
            Some(&format!("{}/search", search_server.uri())),
        )
        .await
        .unwrap();
        let body = response.read_body().await.unwrap();
        let response_json: Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(response.status_code, 200);
        assert!(!response.is_stream);
        assert_eq!(response.wire_api, UpstreamWireApi::Responses);
        assert_eq!(response_json["status"], "completed", "{response_json}");
        assert!(response_json.get("error").is_none());
        let output_types = response_json["output"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["type"].as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(
            output_types,
            ["web_search_call", "custom_tool_call", "reasoning"],
            "{response_json}"
        );
        assert_eq!(response_json["output"][0]["status"], "completed");
        assert_eq!(response_json["output"][0]["call_id"], "call_search");
        assert_eq!(response_json["output"][1]["status"], "completed");
        assert_eq!(response_json["output"][1]["call_id"], "call_patch");
        assert_eq!(response_json["output"][1]["name"], "apply_patch");
        assert_eq!(
            response_json["output"][2]["id"],
            "rs_chatcmpl-mixed_web_search_results"
        );
        let search_summary = response_json["output"][2]["summary"][0]["text"]
            .as_str()
            .unwrap();
        assert!(
            search_summary.contains("1. Codex result - https://example.com/codex"),
            "{response_json}"
        );
        assert!(
            !search_summary.contains("Codex content"),
            "history injection must use the compact summary instead of full result content"
        );

        let replay_request = responses_to_chat_completions(json!({
            "model": "fixture-model",
            "input": response_json["output"].clone()
        }))
        .unwrap();
        let replay_messages = replay_request["messages"].as_array().unwrap();
        let replay_reasoning = replay_messages
            .iter()
            .filter_map(|message| {
                message["reasoning_content"].as_str()
            })
            .find(|reasoning| reasoning.contains("1. Codex result - https://example.com/codex"))
            .expect("search summary should survive history replay");
        assert!(!replay_reasoning.contains("Codex content"));
    }

    #[test]
    fn gpt63_astra_persistent_reaches_chat_relay_request() {
        for standard_openai_protocol in [false, true] {
            let relay = crate::settings::RelayProfile {
                standard_openai_protocol,
                ..Default::default()
            };
            let body = responses_to_chat_completions_for_relay(
                json!({"model":"gpt-6.3-astra", "input":"hi", "reasoning":{"effort":"persistent"}}),
                &relay,
            )
            .unwrap();
            assert_eq!(body["reasoning_effort"], "persistent");
        }
        for (style, expected) in [
            (ChatReasoningStyle::OpenRouter, "xhigh"),
            (ChatReasoningStyle::DeepSeek, "max"),
            (ChatReasoningStyle::Thinking, "max"),
            (ChatReasoningStyle::LowHigh, "high"),
        ] {
            assert_eq!(map_chat_reasoning_effort("persistent", style), Some(expected));
        }

        // Responses 协议中转链路原样透传 reasoning.effort = "persistent"，不改写为 high。
        let mut responses_body = json!({
            "model": "gpt-6.3-astra",
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
            "reasoning": {"effort": "persistent"},
        });
        crate::gateway::chatgpt_backend::adapt_request_for_transport(&mut responses_body, None, false);
        assert_eq!(responses_body["reasoning"]["effort"], "persistent");
    }

    #[test]
    fn gemini_reasoning_conversion_respects_standard_protocol_opt_in() {
        for standard in [false, true] {
            let body = responses_to_chat_completions_with_options(
                json!({
                    "model":"gemini-3.8-flash", "input":"hi", "reasoning":{"effort":"high"}
                }),
                standard,
            )
            .unwrap();
            assert_eq!(body["reasoning_effort"], "high");
        }
        let request =
            json!({"model":"google/gemini-other", "input":"hi", "reasoning":{"effort":"high"}});
        assert!(
            responses_to_chat_completions(request.clone())
                .unwrap()
                .get("reasoning_effort")
                .is_none()
        );
        assert_eq!(
            responses_to_chat_completions_with_options(request, true).unwrap()["reasoning_effort"],
            "high"
        );
    }

    #[test]
    fn thinking_disabled_is_omitted_for_models_that_cannot_stop_thinking() {
        // #3470：GLM-5.3 系与 GLM-5.4 只收 low/high/max，kimi-k2.7-code 只收
        // enabled；给它们发 thinking.type=disabled 会被上游 400。
        for model in [
            "z-ai/glm-5.3",
            "glm-5.3-flash",
            "glm-5.3-flashx",
            "z-ai/glm-5.4",
            "moonshotai/kimi-k2.7-code",
            "kimi-k2.7-code-highspeed",
        ] {
            let mut out = json!({"model": model});
            apply_chat_reasoning_options(
                &mut out,
                &json!({"reasoning": {"effort": "none"}}),
                model,
                false,
                false,
            );
            assert!(out.get("thinking").is_none(), "{model} 不该收到 disabled：{out}");
        }

        // 可以关闭思考的 Thinking 方言（GLM-5.2）保持原行为。
        let mut out = json!({"model": "glm-5.2"});
        apply_chat_reasoning_options(
            &mut out,
            &json!({"reasoning": {"effort": "none"}}),
            "glm-5.2",
            false,
            false,
        );
        assert_eq!(out["thinking"]["type"], "disabled", "{out}");

        // 开启思考时仍然写 enabled，不能因为上面的判断把开关整个吞掉。
        let mut out = json!({"model": "glm-5.3"});
        apply_chat_reasoning_options(
            &mut out,
            &json!({"reasoning": {"effort": "high"}}),
            "glm-5.3",
            false,
            false,
        );
        assert_eq!(out["thinking"]["type"], "enabled", "{out}");
    }

    #[test]
    fn responses_to_chat_omits_implicit_auto_tool_choice_but_keeps_explicit_ones() {
        let base = |choice: Value| {
            json!({
                "model": "deepseek-v4.1-flash",
                "input": "hi",
                "tools": [{
                    "type": "function",
                    "name": "get_time",
                    "parameters": { "type": "object", "properties": {} }
                }],
                "tool_choice": choice
            })
        };
        let auto = responses_to_chat_completions(base(json!("auto"))).unwrap();
        assert!(auto.get("tool_choice").is_none(), "隐式 auto 不应发给 Chat 上游：{auto}");
        let null_choice = responses_to_chat_completions(base(Value::Null)).unwrap();
        assert!(null_choice.get("tool_choice").is_none(), "null 不应发给 Chat 上游：{null_choice}");

        assert_eq!(responses_to_chat_completions(base(json!("none"))).unwrap()["tool_choice"], "none");
        assert_eq!(responses_to_chat_completions(base(json!("required"))).unwrap()["tool_choice"], "required");
        assert_eq!(
            responses_to_chat_completions(base(json!({ "type": "function", "name": "get_time" })))
                .unwrap()["tool_choice"],
            json!({ "type": "function", "function": { "name": "get_time" } })
        );

        let compacted = rewrite_request_for_compaction(json!({
            "model": "deepseek-v4.1-flash",
            "input": [{ "type": "message", "role": "user", "content": "hi" }],
            "tools": [{ "type": "function", "name": "get_time" }],
            "tool_choice": "auto"
        }));
        assert_eq!(compacted["tools"], json!([]));
        assert!(compacted.get("tool_choice").is_none(), "空 tools 的压缩请求不应再带 tool_choice：{compacted}");
    }

    #[test]
    fn responses_to_chat_maps_text_format_json_schema_and_deepseek_fallback() {
        let schema = json!({
            "type": "object",
            "properties": {
                "title": { "type": "string" },
                "description": { "type": "string" }
            },
            "required": ["title", "description"],
            "additionalProperties": false
        });
        let make_req = |model: &str, text_format: Value| {
            json!({
                "model": model,
                "instructions": "Be helpful.",
                "input": [{ "type": "message", "role": "user", "content": "Generate a title" }],
                "text": { "format": text_format }
            })
        };

        // 标准 Chat 上游透传 response_format.type = json_schema。
        let standard = responses_to_chat_completions(make_req(
            "gpt-5.4-mini",
            json!({
                "type": "json_schema",
                "name": "codex_output_schema",
                "strict": true,
                "schema": schema
            }),
        ))
        .unwrap();
        assert_eq!(
            standard["response_format"],
            json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "codex_output_schema",
                    "strict": true,
                    "schema": schema
                }
            })
        );

        // DeepSeek 降级为 json_object，并把 JSON Schema 约束附加到开头 system 消息。
        let deepseek = responses_to_chat_completions(make_req(
            "deepseek-v4-flash",
            json!({
                "type": "json_schema",
                "name": "codex_output_schema",
                "strict": true,
                "schema": schema
            }),
        ))
        .unwrap();
        assert_eq!(deepseek["response_format"], json!({ "type": "json_object" }));
        let sys_content = deepseek["messages"][0]["content"].as_str().unwrap();
        assert!(sys_content.contains("Be helpful."));
        assert!(sys_content.contains("JSON Schema"));
        assert!(sys_content.contains("\"title\""));
        assert!(sys_content.contains("\"description\""));

        // json_object 直接映射，且 DeepSeek 无 json 字样时自动补齐。
        let deepseek_obj = responses_to_chat_completions(make_req(
            "deepseek-chat",
            json!({ "type": "json_object" }),
        ))
        .unwrap();
        assert_eq!(deepseek_obj["response_format"], json!({ "type": "json_object" }));
        assert!(
            deepseek_obj["messages"][0]["content"]
                .as_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains("json")
        );

        // text 类型不额外下发 response_format。
        let plain = responses_to_chat_completions(make_req(
            "gpt-5.4-mini",
            json!({ "type": "text" }),
        ))
        .unwrap();
        assert!(plain.get("response_format").is_none());
    }

    #[test]
    fn gemini_models_receive_reasoning_effort() {
        assert!(supports_reasoning_effort("gemini-3.8-flash"));
        assert!(!supports_reasoning_effort("google/gemini-2.5-pro"));
        assert!(!supports_reasoning_effort("glm-5.3"));
    }

    #[test]
    fn glm_dialect_maps_effort_to_low_high_max() {
        // GLM 走 Thinking 方言：官方只接受 low/high/max，medium 折到 high、xhigh 折到 max。
        assert_eq!(
            infer_chat_reasoning_style("glm-5.4"),
            ChatReasoningStyle::Thinking
        );
        assert_eq!(
            infer_chat_reasoning_style("z-ai/glm-5.3"),
            ChatReasoningStyle::Thinking
        );
        for (requested, expected) in [
            ("minimal", Some("low")),
            ("low", Some("low")),
            ("medium", Some("high")),
            ("high", Some("high")),
            ("xhigh", Some("max")),
            ("max", Some("max")),
            ("none", None),
        ] {
            assert_eq!(
                map_chat_reasoning_effort(requested, ChatReasoningStyle::Thinking),
                expected,
                "Thinking 方言对 {requested} 的映射"
            );
        }
        // GLM-5.4 属于「不能关思考」：不发 disabled，避免上游 400。
        assert!(thinking_cannot_be_disabled("glm-5.4"));
    }

    #[test]
    fn empty_web_search_call_is_failed_in_non_stream_response() {
        let request = json!({
            "model": "gemini-3.8-flash",
            "tools": [{ "type": "web_search" }]
        });
        let upstream = json!({
            "id": "chatcmpl-search",
            "model": "gemini-3.8-flash",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_search",
                        "type": "function",
                        "function": { "name": "web_search", "arguments": "{}" }
                    }]
                }
            }]
        });

        let response = chat_completion_to_response_with_request(upstream, &request).unwrap();
        assert_eq!(
            response.get("status").and_then(Value::as_str),
            Some("failed")
        );
        assert_eq!(
            response.pointer("/error/type").and_then(Value::as_str),
            Some("invalid_upstream_tool_call")
        );
    }

    #[test]
    fn empty_web_search_call_is_failed_in_stream_response() {
        let request = json!({
            "model": "gemini-3.8-flash",
            "tools": [{ "type": "web_search" }]
        });
        let chunk = json!({
            "id": "chatcmpl-search",
            "model": "gemini-3.8-flash",
            "choices": [{
                "finish_reason": "tool_calls",
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_search",
                        "function": { "name": "web_search", "arguments": "{}" }
                    }]
                }
            }]
        });
        let mut state = ChatSseState::with_request(&request);
        let mut stream = String::new();
        state.handle_chat_chunk_into(&chunk, &mut stream);
        state.finalize_into(&mut stream);
        assert!(stream.contains("response.failed"));
        assert!(!stream.contains("response.completed"));
    }

    #[test]
    fn web_search_action_requires_query_or_url() {
        assert!(!web_search_action_has_target(&json!({ "type": "search" })));
        assert!(web_search_action_has_target(
            &json!({ "type": "search", "query": "Codex" })
        ));
        assert!(web_search_action_has_target(
            &web_search_action_from_arguments(r#"{"input":"Codex"}"#)
        ));
        assert!(web_search_action_has_target(
            &json!({ "type": "open_page", "url": "https://example.com" })
        ));
    }

    #[test]
    fn empty_native_responses_web_search_call_is_failed() {
        let body = json!({
            "id": "resp_search",
            "status": "completed",
            "output": [{
                "type": "web_search_call",
                "status": "completed",
                "action": { "type": "search", "query": "", "queries": null }
            }]
        });
        let (body, invalid) = reject_invalid_native_web_search_response(
            &serde_json::to_vec(&body).unwrap(),
            "application/json",
        )
        .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert!(invalid);
        assert_eq!(body["status"], "failed");
        assert_eq!(body["error"]["code"], "invalid_web_search_call");
    }

    #[test]
    fn valid_native_responses_web_search_call_passes_through() {
        let body = json!({
            "id": "resp_search",
            "status": "completed",
            "output": [{
                "type": "web_search_call",
                "status": "completed",
                "action": { "type": "search", "query": "Codex" }
            }]
        });
        let encoded = serde_json::to_vec(&body).unwrap();
        let (result, invalid) =
            reject_invalid_native_web_search_response(&encoded, "application/json").unwrap();
        assert!(!invalid);
        assert_eq!(result, encoded);
    }

    #[test]
    fn empty_native_responses_web_search_sse_becomes_failed() {
        let body = concat!(
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"web_search_call\",\"status\":\"completed\",\"action\":{\"type\":\"search\",\"query\":\"\"}}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_search\",\"status\":\"completed\",\"output\":[]}}\n\n",
            "data: [DONE]\n\n"
        );
        let (result, invalid) = reject_invalid_native_web_search_response(
            body.as_bytes(),
            "text/event-stream",
        )
        .unwrap();
        assert!(invalid);
        let result = String::from_utf8(result).unwrap();
        assert!(result.contains("response.failed"), "{result}");
        assert!(!result.contains("response.completed"), "{result}");
        assert!(result.contains("invalid_web_search_call"), "{result}");
        assert!(result.ends_with("data: [DONE]\n\n"), "{result}");
    }
}

/// 供应商自定义请求头必须真正写进发往上游的请求（issue #1685）。
#[cfg(test)]
mod relay_custom_header_tests {
    use super::*;
    use crate::settings::{RelayHeaderKeyValue, RelayMode, RelayProfile};

    fn header(key: &str, value: &str) -> RelayHeaderKeyValue {
        RelayHeaderKeyValue {
            key: key.to_string(),
            value: value.to_string(),
        }
    }

    fn relay_with(headers: Vec<RelayHeaderKeyValue>) -> RelayProfile {
        RelayProfile {
            relay_mode: RelayMode::PureApi,
            api_key: "sk-upstream".to_string(),
            custom_headers: headers,
            ..RelayProfile::default()
        }
    }

    fn build_upstream_request(relay: &RelayProfile) -> reqwest::Request {
        upstream_request_builder(
            reqwest::Client::new(),
            "http://upstream.example/v1/responses",
            relay,
            false,
            &serde_json::json!({ "model": "m" }),
            None,
        )
        .build()
        .unwrap()
    }

    #[test]
    fn official_responses_zstd_only_for_large_requests() {
        let endpoint = responses_url(crate::official_login::OFFICIAL_LOGIN_BASE_URL);
        assert!(official_responses_endpoint(&endpoint));
        assert!(!official_responses_endpoint(&format!("{endpoint}/compact")));
        assert!(!official_responses_endpoint("https://example.org/v1/responses"));
        let relay = RelayProfile {
            relay_mode: RelayMode::Official,
            ..RelayProfile::default()
        };
        let credential = crate::official_login::OfficialCredential {
            access_token: "fixture".into(),
            account_id: "fixture".into(),
            account_scope: None,
        };
        for (len, allow_zstd, expected) in [
            (1024, true, false),
            (512 * 1024, true, true),
            (512 * 1024, false, false),
        ] {
            let body = json!({"input": "a".repeat(len)});
            let (builder, compressed) = build_responses_upstream_request_with_zstd(
                &relay, &endpoint, &body, UpstreamWireApi::Responses, true,
                None, None, ProxySessionHeaders::default(), Some(&credential), allow_zstd,
            ).unwrap();
            assert_eq!(compressed, expected);
            let request = builder.build().unwrap();
            let headers = request.headers();
            assert_eq!(headers.get_all(reqwest::header::CONTENT_TYPE).iter().count(), 1);
            assert_eq!(headers[reqwest::header::CONTENT_TYPE], "application/json");
            assert_eq!(
                headers.get_all(reqwest::header::CONTENT_ENCODING).iter().count(),
                usize::from(expected),
            );
            let bytes = request.body().unwrap().as_bytes().unwrap();
            let decoded = if compressed {
                zstd::stream::decode_all(bytes).unwrap()
            } else {
                bytes.to_vec()
            };
            assert_eq!(decoded, serde_json::to_vec(&body).unwrap());
        }
    }

    #[test]
    fn attach_upstream_json_body_compresses_with_zstd_when_enabled() {
        let payload = serde_json::json!({
            "model": "gpt-5",
            "input": "hello ".repeat(200),
        });
        let client = reqwest::Client::new();

        // 默认关闭：不带 Content-Encoding，发送原始 JSON。
        let (plain_builder, did_compress) = attach_upstream_json_body(
            client.post("https://upstream.example/v1/responses"),
            &payload,
            false,
            "plain",
            "https://upstream.example/v1/responses",
        );
        assert!(!did_compress);
        let plain_req = plain_builder.build().unwrap();
        assert!(plain_req.headers().get(reqwest::header::CONTENT_ENCODING).is_none());

        // 开启：带 Content-Encoding: zstd，请求体可无损解压回原 JSON 且显著变小。
        let (zstd_builder, did_compress) = attach_upstream_json_body(
            client.post("https://upstream.example/v1/responses"),
            &payload,
            true,
            "sub2api",
            "https://upstream.example/v1/responses",
        );
        assert!(did_compress);
        let zstd_req = zstd_builder.build().unwrap();
        assert_eq!(
            zstd_req
                .headers()
                .get(reqwest::header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("zstd")
        );
        assert_eq!(
            zstd_req
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        let body_bytes = zstd_req.body().and_then(|b| b.as_bytes()).unwrap();
        let raw_bytes = serde_json::to_vec(&payload).unwrap();
        assert!(body_bytes.len() < raw_bytes.len());
        let decoded = zstd::stream::decode_all(std::io::Cursor::new(body_bytes)).unwrap();
        let decoded_json: Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(decoded_json, payload);
    }

    #[tokio::test]
    async fn send_responses_upstream_request_zstd_and_415_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let n = stream.read(&mut buf).await.unwrap();
                let raw = &buf[..n];
                let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                let headers = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
                let body = raw[split + 4..].to_vec();
                assert_eq!(
                    headers.lines().filter(|line| line.starts_with("content-type:")).collect::<Vec<_>>(),
                    ["content-type: application/json"],
                );
                let has_zstd = headers.contains("content-encoding: zstd");
                seen.push((has_zstd, body));
                let resp = if attempt == 0 {
                    "HTTP/1.1 415 Unsupported Media Type\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}"
                };
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
            seen
        });

        let mut relay = crate::settings::RelayProfile::default();
        relay.id = "sub2api".into();
        relay.name = "Sub2API".into();
        relay.relay_mode = crate::settings::RelayMode::PureApi;
        relay.base_url = format!("http://{addr}/v1");
        relay.api_key = "sk-test".into();
        relay.zstd_request_compression = true;

        let payload = serde_json::json!({ "model": "gpt-5", "input": "compress-me" });
        let response = send_responses_upstream_request(
            &relay,
            &format!("http://{addr}/v1/responses"),
            &payload,
            UpstreamWireApi::Responses,
            false,
            None,
            None,
            ProxySessionHeaders::default(),
            None,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 2);
        // 第一次带 zstd 且可无损解压回原 JSON。
        assert!(seen[0].0);
        let decoded = zstd::stream::decode_all(std::io::Cursor::new(&seen[0].1)).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&decoded).unwrap(), payload);
        // 收到 415 后自动回退未压缩 JSON 重发一次并成功。
        assert!(!seen[1].0);
        assert_eq!(serde_json::from_slice::<Value>(&seen[1].1).unwrap(), payload);
    }

    #[tokio::test]
    async fn send_responses_upstream_request_zstd_and_400_invalid_json_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let n = stream.read(&mut buf).await.unwrap();
                let raw = &buf[..n];
                let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                let headers = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
                let body = raw[split + 4..].to_vec();
                let has_zstd = headers.contains("content-encoding: zstd");
                seen.push((has_zstd, body));
                let resp = if attempt == 0 {
                    // OpenDesign 式的非标准拒绝：应用层把 zstd 正文当 JSON 解析，返回 400 invalid_json。
                    let error_body = r#"{"error":{"code":"invalid_json","message":"[code=invalid_json] The request body must be valid JSON.","type":"invalid_json"}}"#;
                    format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        error_body.len(),
                        error_body
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}".to_string()
                };
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
            seen
        });

        let mut relay = crate::settings::RelayProfile::default();
        relay.id = "opendesign-3804".into();
        relay.name = "OpenDesign".into();
        relay.relay_mode = crate::settings::RelayMode::PureApi;
        relay.base_url = format!("http://{addr}/v1");
        relay.api_key = "sk-test".into();
        relay.zstd_request_compression = true;

        let payload = serde_json::json!({ "model": "gpt-5", "input": "compress-me" });
        let response = send_responses_upstream_request(
            &relay,
            &format!("http://{addr}/v1/chat/completions"),
            &payload,
            UpstreamWireApi::ChatCompletions,
            false,
            None,
            None,
            ProxySessionHeaders::default(),
            None,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].0);
        assert!(!seen[1].0);
        assert_eq!(serde_json::from_slice::<Value>(&seen[1].1).unwrap(), payload);
    }

    #[tokio::test]
    async fn send_responses_upstream_request_plain_400_does_not_fallback() {
        check_plain_400(r#"{"error":{"code":"invalid_model","message":"unknown model","type":"invalid_request_error"}}"#.into()).await;
    }

    #[tokio::test]
    async fn oversized_chunked_400_preserves_all_bytes() {
        check_plain_400("x".repeat(ZSTD_400_PROBE_LIMIT + 16384)).await;
    }

    async fn check_plain_400(expected: String) {
        let error_body = expected.clone();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let n = stream.read(&mut buf).await.unwrap();
            let raw = &buf[..n];
            let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            let body = raw[split + 4..].to_vec();
            // 普通参数校验 400：不触发回退，原样返回。
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                        error_body.len(),
                        error_body
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            body
        });

        let mut relay = crate::settings::RelayProfile::default();
        relay.id = "plain-400-3804".into();
        relay.name = "Plain400".into();
        relay.relay_mode = crate::settings::RelayMode::PureApi;
        relay.base_url = format!("http://{addr}/v1");
        relay.api_key = "sk-test".into();
        relay.zstd_request_compression = true;

        let payload = serde_json::json!({ "model": "bad-model", "input": "hi" });
        let response = send_responses_upstream_request(
            &relay,
            &format!("http://{addr}/v1/chat/completions"),
            &payload,
            UpstreamWireApi::ChatCompletions,
            false,
            None,
            None,
            ProxySessionHeaders::default(),
            None,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        let text = response.text().await.unwrap();
        assert_eq!(text.len(), expected.len());
        assert_eq!(text, expected);
        // 只收到一次请求（未回退）。
        let sent = server.await.unwrap();
        assert!(zstd::stream::decode_all(std::io::Cursor::new(&sent)).is_ok());
    }

    #[test]
    fn upstream_rejects_compressed_body_json_matches_invalid_json_signals() {
        let hit = |body: &str| upstream_rejects_compressed_body_json(body.as_bytes());
        assert!(hit(
            r#"{"error":{"code":"invalid_json","message":"[code=invalid_json] The request body must be valid JSON.","type":"invalid_json"}}"#
        ));
        assert!(hit(r#"{"error":{"message":"request body must be valid JSON"}}"#));
        assert!(hit(r#"{"code":"invalid_json"}"#));
        assert!(!hit(r#"{"error":{"code":"invalid_model","message":"unknown model"}}"#));
        assert!(!hit("not json at all"));
        assert!(!hit(""));
    }

    #[test]
    fn only_xai_upstreams_get_custom_tools_rewritten() {
        let relay = |base_url: &str| crate::settings::RelayProfile {
            base_url: base_url.to_string(),
            ..Default::default()
        };
        for base_url in [
            "https://cli-chat-proxy.grok.com/v1",
            "https://api.x.ai/v1",
            " https://API.X.AI/v1 ",
        ] {
            assert!(upstream_rejects_custom_tools(&relay(base_url)), "{base_url}");
        }
        for base_url in [
            "https://api.openai.com/v1",
            "https://notx.ai/v1",
            "https://x.ai.example.com/v1",
            "",
        ] {
            assert!(!upstream_rejects_custom_tools(&relay(base_url)), "{base_url}");
        }
    }

    #[test]
    fn upstream_request_carries_custom_headers() {
        let request = build_upstream_request(&relay_with(vec![header("X-Tenant", "acme")]));
        assert_eq!(request.headers().get("x-tenant").unwrap(), "acme");
        assert_eq!(
            request.headers().get("authorization").unwrap(),
            "Bearer sk-upstream"
        );
    }

    /// 代理路径与测试连接、模型列表一致：显式 Authorization 优先于 API Key。
    #[test]
    fn upstream_request_prefers_custom_authorization() {
        let request = build_upstream_request(&relay_with(vec![header(
            "Authorization",
            "Bearer explicit",
        )]));
        assert_eq!(request.headers().get_all("authorization").iter().count(), 1);
        assert_eq!(
            request.headers().get("authorization").unwrap(),
            "Bearer explicit"
        );
    }
}

#[cfg(test)]
mod kimi_include_tests {
    use super::*;

    fn kimi_relay(base_url: &str) -> crate::settings::RelayProfile {
        crate::settings::RelayProfile {
            protocol: RelayProtocol::Responses,
            base_url: base_url.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn kimi_official_responses_upstreams_are_recognized() {
        for base_url in [
            "https://api.moonshot.ai/v1",
            "https://api.moonshot.cn/v1",
            "https://api.kimi.com/coding/v1",
        ] {
            assert!(
                crate::relay_config::upstream_is_kimi_official_responses(&kimi_relay(base_url)),
                "{base_url}"
            );
        }
        for base_url in [
            "https://api.openai.com/v1",
            "https://api.x.ai/v1",
            "https://moonshot.ai.example.com/v1",
            "",
        ] {
            assert!(
                !crate::relay_config::upstream_is_kimi_official_responses(&kimi_relay(base_url)),
                "{base_url}"
            );
        }
    }

    #[test]
    fn non_responses_protocol_is_not_kimi_official() {
        let relay = crate::settings::RelayProfile {
            protocol: RelayProtocol::ChatCompletions,
            base_url: "https://api.moonshot.ai/v1".to_string(),
            ..Default::default()
        };
        assert!(!crate::relay_config::upstream_is_kimi_official_responses(&relay));
    }

    #[test]
    fn kimi_models_behind_third_party_relays_are_recognized_by_name() {
        for model in ["kimi-k3.1-pro", "Kimi-K2", "moonshot/kimi-k2-thinking"] {
            assert!(request_model_is_kimi(&json!({ "model": model })), "{model}");
        }
        for body in [json!({ "model": "gpt-6.1-sol" }), json!({ "model": "deepseek-v4-pro" }), json!({})] {
            assert!(!request_model_is_kimi(&body), "{body}");
        }
    }

    #[test]
    fn manual_switch_strips_non_kimi_responses_upstream() {
        let relay = crate::settings::RelayProfile {
            protocol: RelayProtocol::Responses,
            relay_mode: crate::settings::RelayMode::PureApi,
            upstream_base_url: "https://strict.example/v1".to_string(),
            strip_responses_output_encrypted_content: true,
            ..Default::default()
        };
        let body = json!({ "model": "ep-cl-glm-flash" });
        assert!(should_strip_responses_output_encrypted_content(
            &relay,
            UpstreamWireApi::Responses,
            &body
        ));
        assert!(!should_strip_responses_output_encrypted_content(
            &relay,
            UpstreamWireApi::ChatCompletions,
            &body
        ));
    }

    #[test]
    fn include_drops_only_output_encrypted_content() {
        let mut body = json!({
            "model": "k3.1-pro",
            "include": [
                "reasoning.encrypted_content",
                "output.encrypted_content",
                "message.output_text.logprobs"
            ]
        });
        assert!(strip_responses_output_encrypted_content(&mut body));
        assert_eq!(
            body["include"],
            json!([
                "reasoning.encrypted_content",
                "message.output_text.logprobs"
            ])
        );
    }

    #[test]
    fn include_removed_entirely_when_only_private_entries_left() {
        let mut body = json!({
            "include": ["output.encrypted_content"],
            "input": []
        });
        assert!(strip_responses_output_encrypted_content(&mut body));
        assert!(body.get("include").is_none());
        // 其他字段不受影响。
        assert_eq!(body["input"], json!([]));
    }

    #[test]
    fn include_without_private_entries_is_untouched() {
        let mut body = json!({"include": ["reasoning.encrypted_content"]});
        assert!(!strip_responses_output_encrypted_content(&mut body));
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    }

    #[test]
    fn official_chatgpt_include_is_never_rewritten() {
        // 官方 ChatGPT 上游不命中 Kimi 判定，include 原样转发。
        let relay = crate::settings::RelayProfile {
            protocol: RelayProtocol::Responses,
            base_url: "https://chatgpt.com/backend-api/codex".to_string(),
            ..Default::default()
        };
        assert!(!crate::relay_config::upstream_is_kimi_official_responses(&relay));
        let mut body = json!({"include": ["reasoning.encrypted_content", "output.encrypted_content"]});
        if crate::relay_config::upstream_is_kimi_official_responses(&relay) {
            strip_responses_output_encrypted_content(&mut body);
        }
        assert_eq!(
            body["include"],
            json!(["reasoning.encrypted_content", "output.encrypted_content"])
        );
    }
}

#[cfg(test)]
mod protocol_proxy_port_tests {
    use super::*;

    #[test]
    fn persisted_port_round_trips_and_rejects_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROTOCOL_PROXY_PORT_FILE);
        assert_eq!(read_persisted_protocol_proxy_port(&path), None);
        persist_protocol_proxy_port(&path, 57432).unwrap();
        assert_eq!(read_persisted_protocol_proxy_port(&path), Some(57432));
        std::fs::write(&path, "not-a-port\n").unwrap();
        assert_eq!(read_persisted_protocol_proxy_port(&path), None);
        std::fs::write(&path, "0\n").unwrap();
        assert_eq!(read_persisted_protocol_proxy_port(&path), None);
    }

    #[test]
    fn persisted_port_is_used_when_env_is_absent() {
        // 环境变量优先级由 env_protocol_proxy_port 单独覆盖；这里验证持久化值
        // 确实参与了 protocol_proxy_port 的解析。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROTOCOL_PROXY_PORT_FILE);
        persist_protocol_proxy_port(&path, 57555).unwrap();
        assert_eq!(read_persisted_protocol_proxy_port(&path), Some(57555));
    }
}

#[cfg(test)]
mod exec_retry_after_tests {
    use super::*;
    use reqwest::header::{HeaderMap, RETRY_AFTER};

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, value.parse().unwrap());
        headers
    }

    #[test]
    fn delta_seconds_are_preserved() {
        assert_eq!(
            exec_retry_after_duration(&headers(" 90 "), SystemTime::UNIX_EPOCH),
            Some(Duration::from_secs(90))
        );
        assert_eq!(
            exec_retry_after_duration(&headers("0"), SystemTime::UNIX_EPOCH),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn future_http_date_uses_remaining_delay() {
        let retry_at = SystemTime::UNIX_EPOCH + Duration::from_secs(180);
        let now = SystemTime::UNIX_EPOCH + Duration::from_millis(90_250);
        assert_eq!(
            exec_retry_after_duration(&headers(&httpdate::fmt_http_date(retry_at)), now),
            Some(Duration::from_millis(89_750))
        );
    }

    #[test]
    fn past_http_date_is_immediate() {
        assert_eq!(
            exec_retry_after_duration(
                &headers("Thu, 01 Jan 1970 00:00:00 GMT"),
                SystemTime::UNIX_EPOCH + Duration::from_secs(1),
            ),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn missing_and_invalid_values_are_ignored() {
        assert_eq!(
            exec_retry_after_duration(&HeaderMap::new(), SystemTime::UNIX_EPOCH),
            None
        );
        for value in ["", "not-a-date", "-1", "1.5"] {
            assert_eq!(
                exec_retry_after_duration(&headers(value), SystemTime::UNIX_EPOCH),
                None,
                "{value}"
            );
        }
    }
}

#[cfg(test)]
mod unlisted_model_mapping_tests {
    use super::*;

    fn api_settings(model_list: &str, model: &str) -> crate::settings::BackendSettings {
        let profile = crate::settings::RelayProfile {
            id: "relay-api".to_string(),
            name: "API 中转".to_string(),
            model: model.to_string(),
            model_list: model_list.to_string(),
            relay_mode: crate::settings::RelayMode::PureApi,
            ..crate::settings::RelayProfile::default()
        };
        let mut settings = crate::settings::BackendSettings::default();
        settings.relay_profiles = vec![profile];
        settings.active_relay_id = "relay-api".to_string();
        // 开关默认关闭（opt-in），以下用例除专门测关闭的以外都显式开启。
        settings.protocol_proxy_map_unlisted_models = true;
        settings
    }

    #[test]
    fn mapping_is_off_by_default() {
        let mut settings = api_settings("minimax-m2.5\ndeepseek-v4-pro", "minimax-m2.5");
        settings.protocol_proxy_map_unlisted_models =
            crate::settings::BackendSettings::default().protocol_proxy_map_unlisted_models;
        assert!(!settings.protocol_proxy_map_unlisted_models);
        assert_eq!(unlisted_model_replacement(&settings, "gpt-5.4"), None);
        assert_eq!(unlisted_model_replacement(&settings, "codex-auto-review"), None);
    }

    #[test]
    fn configured_auto_review_model_wins_over_unlisted_mapping() {
        let mut settings = api_settings("minimax-m2.5\ndeepseek-v4-pro", "minimax-m2.5");
        settings.relay_profiles[0].auto_review_model = "deepseek-v4-flash".to_string();
        // codex-auto-review 让路给 upstream_request_parts 的审批模型改写（#1446）。
        assert_eq!(unlisted_model_replacement(&settings, "codex-auto-review"), None);
        assert_eq!(
            auto_review_model_rewrite(&settings.active_relay_profile(), "codex-auto-review"),
            Some("deepseek-v4-flash")
        );
        // 其他目录外模型仍按默认模型映射。
        assert_eq!(
            unlisted_model_replacement(&settings, "gpt-5.4").as_deref(),
            Some("minimax-m2.5")
        );
    }

    #[test]
    fn unlisted_background_models_map_to_profile_default() {
        let settings = api_settings("minimax-m2.5\ndeepseek-v4-pro", "minimax-m2.5");
        // Codex 后台任务（标题/摘要/子代理）与自动审查的固定模型名（#1183/#1446）。
        assert_eq!(
            unlisted_model_replacement(&settings, "gpt-5.4").as_deref(),
            Some("minimax-m2.5")
        );
        assert_eq!(
            unlisted_model_replacement(&settings, "codex-auto-review").as_deref(),
            Some("minimax-m2.5")
        );
    }

    #[test]
    fn listed_models_pass_through_unchanged() {
        let settings = api_settings("minimax-m2.5\ndeepseek-v4-pro", "minimax-m2.5");
        assert_eq!(unlisted_model_replacement(&settings, "minimax-m2.5"), None);
        assert_eq!(unlisted_model_replacement(&settings, "deepseek-v4-pro"), None);
        // 带 [1M] 窗口后缀的写法与列表里的同名模型等价。
        assert_eq!(unlisted_model_replacement(&settings, "deepseek-v4-pro[1M]"), None);
        // 用户显式把 gpt-* 配进列表时照原样转发，映射不能劫持。
        let with_gpt = api_settings("gpt-5.4\nminimax-m2.5", "minimax-m2.5");
        assert_eq!(unlisted_model_replacement(&with_gpt, "GPT-5.4"), None);
    }

    #[test]
    fn switch_off_disables_mapping() {
        let mut settings = api_settings("minimax-m2.5\ndeepseek-v4-pro", "minimax-m2.5");
        settings.protocol_proxy_map_unlisted_models = false;
        assert_eq!(unlisted_model_replacement(&settings, "gpt-5.4"), None);
    }

    #[test]
    fn official_login_without_mix_never_maps() {
        let mut settings = api_settings("minimax-m2.5", "minimax-m2.5");
        settings.relay_profiles[0].relay_mode = crate::settings::RelayMode::Official;
        settings.relay_profiles[0].official_mix_api_key = false;
        // 官方登录未混 API：公布的模型集为空（chatgpt.com 后端自带 gpt-*）。
        assert_eq!(unlisted_model_replacement(&settings, "gpt-5.4"), None);
    }

    #[test]
    fn aggregate_active_profile_skips_mapping() {
        let mut settings = api_settings("minimax-m2.5", "minimax-m2.5");
        settings.relay_profiles[0].relay_mode = crate::settings::RelayMode::Aggregate;
        settings.aggregate_relay_profiles = vec![crate::settings::AggregateRelayProfile {
            id: "relay-api".to_string(),
            name: "聚合".to_string(),
            session_provider: Default::default(),
            model_aggregation_enabled: false,
            strategy: Default::default(),
            members: Vec::new(),
            routes: Vec::new(),
            default_relay_id: String::new(),
            sync_default_member_login: false,
            auto_review_relay_id: String::new(),
            memory_relay_id: String::new(),
            memory_extract_model: String::new(),
            memory_consolidation_model: String::new(),
            title_relay_id: String::new(),
            title_model: String::new(),
        }];
        // 聚合有自己的按成员归因与「不做静默改派」策略，不在此映射。
        assert_eq!(unlisted_model_replacement(&settings, "gpt-5.4"), None);
    }

    #[test]
    fn config_contents_model_takes_priority_as_replacement() {
        // relay_profile_model 优先读 config_contents 的 model 键（真正写进
        // config.toml 的值）；映射目标必须与它一致，而不是表单里的 model 字段。
        let mut settings = api_settings("minimax-m2.5", "form-model");
        settings.relay_profiles[0].config_contents =
            "model = \"deepseek-v4-pro\"\n".to_string();
        assert_eq!(
            unlisted_model_replacement(&settings, "gpt-5.4").as_deref(),
            Some("deepseek-v4-pro")
        );
    }

    #[test]
    fn official_mix_api_key_maps_by_profile_models() {
        // 官方登录但混入 API Key：公布的模型集是 profile 的 model_list（上游仍是
        // 第三方），后台固定模型名同样应改写到默认模型。
        let mut settings = api_settings("minimax-m2.5\ngpt-5.4", "minimax-m2.5");
        settings.relay_profiles[0].relay_mode = crate::settings::RelayMode::Official;
        settings.relay_profiles[0].official_mix_api_key = true;
        assert_eq!(unlisted_model_replacement(&settings, "codex-auto-review").as_deref(), Some("minimax-m2.5"));
        // 混入模式下列表里显式配置的 gpt-* 仍然原样转发。
        assert_eq!(unlisted_model_replacement(&settings, "gpt-5.4"), None);
    }

    #[test]
    fn empty_default_model_never_maps() {
        // 列表非空但默认模型为空时没有改写目标，保持原样转发。
        let settings = api_settings("minimax-m2.5\ndeepseek-v4-pro", "");
        assert_eq!(unlisted_model_replacement(&settings, "gpt-5.4"), None);
        // 空模型名的请求不处理。
        let settings = api_settings("minimax-m2.5", "minimax-m2.5");
        assert_eq!(unlisted_model_replacement(&settings, "  "), None);
    }
}

#[cfg(test)]
mod proxy_auto_retry_tests {
    use super::*;

    /// 「请求避震」打开、其余参数用默认值。
    fn enabled_settings() -> crate::settings::BackendSettings {
        crate::settings::BackendSettings {
            protocol_proxy_auto_retry: true,
            ..Default::default()
        }
    }

    #[test]
    fn defaults_are_off_and_enabling_gives_five_retries_with_two_second_backoff() {
        // #3336：恢复后默认关闭。
        assert!(
            ProxyAutoRetry::from_settings(&crate::settings::BackendSettings::default()).is_none(),
            "默认关闭"
        );
        let state = ProxyAutoRetry::from_settings(&enabled_settings()).expect("打开后生效");
        assert_eq!(state.remaining, Some(5));
        assert_eq!(state.next_delay, Duration::from_secs(2));
        assert_eq!(state.total_wait_budget, Duration::from_secs(120));
        assert!(state.gateway_key.is_none());
    }

    #[test]
    fn disabled_switch_disables_retry_but_zero_attempts_means_unlimited() {
        let mut settings = enabled_settings();
        settings.protocol_proxy_auto_retry = false;
        assert!(ProxyAutoRetry::from_settings(&settings).is_none());
        settings.protocol_proxy_auto_retry = true;
        settings.protocol_proxy_auto_retry_max_attempts = 0;
        let state = ProxyAutoRetry::from_settings(&settings).expect("0 表示不限次数");
        assert_eq!(state.remaining, None);
    }

    #[test]
    fn schedule_uses_exponential_backoff_and_stops_at_attempt_limit() {
        let mut settings = enabled_settings();
        settings.protocol_proxy_auto_retry_interval_seconds = 1;
        settings.protocol_proxy_auto_retry_max_attempts = 3;
        let mut state = ProxyAutoRetry::from_settings(&settings).unwrap();
        assert!(state.schedule(None).is_some_and(|d| (Duration::from_millis(500)..Duration::from_secs(1)).contains(&d)));
        assert!(state.schedule(None).is_some_and(|d| (Duration::from_secs(1)..Duration::from_secs(2)).contains(&d)));
        assert!(state.schedule(None).is_some_and(|d| (Duration::from_secs(2)..Duration::from_secs(4)).contains(&d)));
        assert_eq!(state.schedule(None), None);
        assert_eq!(state.remaining, Some(0));
    }

    #[test]
    fn unlimited_retry_count_is_still_backed_off_and_cannot_exceed_configured_wait_budget() {
        let mut settings = enabled_settings();
        settings.protocol_proxy_auto_retry_max_attempts = 0;
        let mut state = ProxyAutoRetry::from_settings(&settings).unwrap();
        for _ in 0..4 {
            assert_eq!(state.schedule(Some(Duration::from_secs(30))), Some(Duration::from_secs(30)));
        }
        assert_eq!(state.remaining, None);
        assert_eq!(state.retry_index, 4);
        assert_eq!(state.waited, state.total_wait_budget);
        assert!(!state.has_budget());
        assert_eq!(state.schedule(None), None);
    }

    #[test]
    fn configured_wait_budget_controls_total_retry_delay() {
        let mut settings = enabled_settings();
        settings.protocol_proxy_auto_retry_max_attempts = 0;
        settings.protocol_proxy_auto_retry_total_wait_seconds = 240;
        let mut state = ProxyAutoRetry::from_settings(&settings).unwrap();

        for _ in 0..8 {
            assert_eq!(
                state.schedule(Some(Duration::from_secs(30))),
                Some(Duration::from_secs(30))
            );
        }
        assert_eq!(state.waited, Duration::from_secs(240));
        assert!(!state.has_budget());
        assert_eq!(state.schedule(None), None);
    }

    #[test]
    fn jitter_stays_between_half_and_all_of_the_backoff() {
        for retry_index in 0..100 {
            let delay = jittered_retry_delay(Duration::from_secs(8), retry_index);
            assert!((Duration::from_secs(4)..Duration::from_secs(8)).contains(&delay));
        }
    }

    #[test]
    fn schedule_takes_the_larger_of_retry_after_and_backoff() {
        let mut settings = enabled_settings();
        settings.protocol_proxy_auto_retry_max_attempts = 3;
        let mut state = ProxyAutoRetry::from_settings(&settings).unwrap();
        // Retry-After 比本次退避长：照上游说的等。
        assert_eq!(
            state.schedule(Some(Duration::from_secs(7))),
            Some(Duration::from_secs(7))
        );
        // Retry-After 比本次退避短：不比退避更早重发；Retry-After 不参与指数序列。
        assert!(state.schedule(Some(Duration::from_secs(1))).is_some_and(|d| (Duration::from_secs(2)..Duration::from_secs(4)).contains(&d)));
        assert!(state.schedule(None).is_some_and(|d| (Duration::from_secs(4)..Duration::from_secs(8)).contains(&d)));
    }

    #[test]
    fn retry_after_beyond_single_wait_cap_stops_retrying() {
        let mut settings = enabled_settings();
        settings.protocol_proxy_auto_retry_max_attempts = 2;
        let mut state = ProxyAutoRetry::from_settings(&settings).unwrap();
        // 上游要求等 2 分钟：提前重发只会再挨一次，不重试，也不占次数。
        assert_eq!(state.schedule(Some(Duration::from_secs(120))), None);
        assert_eq!(state.remaining, Some(2));
        assert_eq!(
            state.schedule(Some(PROXY_AUTO_RETRY_MAX_DELAY)),
            Some(PROXY_AUTO_RETRY_MAX_DELAY)
        );
    }

    #[test]
    fn quota_and_auth_failures_are_never_retried() {
        for (code, message) in [
            (Some("insufficient_quota"), Some("You exceeded your current quota")),
            (Some("usage_limit_reached"), Some("The usage limit has been reached")),
            (Some("invalid_api_key"), Some("Incorrect API key provided")),
            (None, Some("server overloaded: insufficient balance")),
        ] {
            assert!(failure_is_quota_or_auth(code, message), "{code:?} {message:?}");
            assert!(!stream_failure_is_retryable(code, message), "{code:?} {message:?}");
        }
        assert!(!failure_is_quota_or_auth(Some("server_is_overloaded"), Some("Our servers are currently overloaded")));
        assert!(stream_failure_is_retryable(Some("server_is_overloaded"), None));
    }

    #[test]
    fn invalid_encrypted_content_skips_auto_retry_backoff() {
        // #3952：OpenAI 官方的加密内容校验失败是不可恢复的 400，不再退避重发。
        let body = br#"{"error":{"message":"The encrypted content for item amsg_1 could not be verified. Reason: encrypted content hydration failed.","type":"invalid_request_error","code":"invalid_encrypted_content"}}"#;
        assert_eq!(
            auto_retry_skip_for_invalid_encrypted_content(400, body),
            Some("invalid_encrypted_content")
        );
        // 措辞型拒收（xAI / Grok 的说法）也认。
        assert_eq!(
            auto_retry_skip_for_invalid_encrypted_content(
                422,
                b"could not decrypt the provided encrypted content"
            ),
            Some("invalid_encrypted_content")
        );
        // 5xx 一律不算，普通 400 也不算，照常走原有退避。
        assert_eq!(
            auto_retry_skip_for_invalid_encrypted_content(500, body),
            None
        );
        assert_eq!(
            auto_retry_skip_for_invalid_encrypted_content(400, b"invalid request: missing field"),
            None
        );
    }

    #[test]
    fn auto_review_caps_total_wait_budget_to_sixty_seconds() {
        let mut settings = enabled_settings();
        settings.protocol_proxy_auto_retry_total_wait_seconds = 300;
        for model in [
            "codex-auto-review",
            "CODEX-AUTO-REVIEW",
            "provider-a/codex-auto-review",
        ] {
            let mut state = ProxyAutoRetry::from_settings(&settings).unwrap();
            state.cap_for_source_model(model);
            assert_eq!(
                state.total_wait_budget,
                AUTO_REVIEW_RETRY_TOTAL_WAIT_CAP,
                "{model}"
            );
        }

        // 普通模型不受 60s 封顶影响。
        let mut normal = ProxyAutoRetry::from_settings(&settings).unwrap();
        normal.cap_for_source_model("gpt-5.4");
        assert_eq!(normal.total_wait_budget, Duration::from_secs(300));

        // 用户已设更低预算时保持原样，不往上抬高。
        settings.protocol_proxy_auto_retry_total_wait_seconds = 30;
        let mut lower = ProxyAutoRetry::from_settings(&settings).unwrap();
        lower.cap_for_source_model("codex-auto-review");
        assert_eq!(lower.total_wait_budget, Duration::from_secs(30));
    }

    #[test]
    fn classify_chat_sse_block_distinguishes_pre_output_output_done_and_failures() {
        assert_eq!(classify_chat_sse_block(": keepalive"), ChatStreamPeekBlock::PreOutput);
        assert_eq!(
            classify_chat_sse_block(
                "data: {\"id\":\"1\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}"
            ),
            ChatStreamPeekBlock::PreOutput
        );
        assert_eq!(
            classify_chat_sse_block("data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10}}"),
            ChatStreamPeekBlock::PreOutput
        );
        assert_eq!(
            classify_chat_sse_block(
                "data: {\"id\":\"1\",\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}"
            ),
            ChatStreamPeekBlock::Output
        );
        assert_eq!(
            classify_chat_sse_block(
                "data: {\"id\":\"1\",\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"}}]}"
            ),
            ChatStreamPeekBlock::Output
        );
        assert_eq!(
            classify_chat_sse_block(
                "data: {\"id\":\"1\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\"}]}}]}"
            ),
            ChatStreamPeekBlock::Output
        );
        assert_eq!(
            classify_chat_sse_block(
                "data: {\"id\":\"1\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}"
            ),
            ChatStreamPeekBlock::Output
        );
        assert_eq!(
            classify_chat_sse_block("data: [DONE]"),
            ChatStreamPeekBlock::DoneWithoutOutput
        );
        assert_eq!(
            classify_chat_sse_block(
                "data: {\"error\":{\"code\":\"server_overloaded\",\"message\":\"busy\"}}"
            ),
            ChatStreamPeekBlock::Failed {
                code: Some("server_overloaded".to_string()),
                message: Some("busy".to_string()),
            }
        );
        assert_eq!(
            classify_chat_sse_block(
                "data: {\"id\":\"1\",\"choices\":[{\"delta\":{},\"finish_reason\":\"insufficient_system_resource\"}]}"
            ),
            ChatStreamPeekBlock::Failed {
                code: Some("insufficient_system_resource".to_string()),
                message: Some("上游推理资源不足，响应未完成".to_string()),
            }
        );
        assert!(stream_failure_is_retryable(
            Some("insufficient_system_resource"),
            None
        ));
    }

    #[test]
    fn gateway_cooling_blocks_retry_for_that_model_only() {
        use crate::gateway::key_pool::{FailureClass, KeyRef, record_failure};
        let key = KeyRef {
            relay_id: "auto-retry-cooling-unit".to_string(),
            key_id: "a".to_string(),
            purpose: Default::default(),
            fingerprint: 1,
        };
        let mut state = ProxyAutoRetry::from_settings(&enabled_settings()).unwrap();
        state.gateway_key = Some((key.clone(), "model-a".to_string()));
        assert_eq!(state.blocked(), None);
        // 同一个 Key 的另一个模型被 429：只冷却那个模型（#3229），这里照常可以重试。
        record_failure(
            &key,
            "model-b",
            &FailureClass::RateLimited { retry_after: Some(Duration::from_secs(60)) },
            Instant::now(),
        );
        assert_eq!(state.blocked(), None);
        // 这个模型自己进了冷却：不再重试。
        record_failure(
            &key,
            "model-a",
            &FailureClass::RateLimited { retry_after: Some(Duration::from_secs(60)) },
            Instant::now(),
        );
        assert_eq!(state.blocked(), Some("cooling"));
        // 额度耗尽也只拦截对应模型的重试。
        let mut other = ProxyAutoRetry::from_settings(&enabled_settings()).unwrap();
        other.gateway_key = Some((key.clone(), "model-c".to_string()));
        assert_eq!(other.blocked(), None);
        record_failure(
            &key,
            "model-c",
            &FailureClass::QuotaExhausted { reset_after: Some(Duration::from_secs(600)) },
            Instant::now(),
        );
        assert_eq!(other.blocked(), Some("cooling"));
        crate::gateway::key_pool::reset("auto-retry-cooling-unit");
    }

    #[test]
    fn exhausted_unlimited_retry_budget_commits_stream_without_retry_grace() {
        let mut settings = enabled_settings();
        settings.protocol_proxy_auto_retry_max_attempts = 0;
        let mut state = ProxyAutoRetry::from_settings(&settings).unwrap();
        for _ in 0..4 {
            assert_eq!(state.schedule(Some(Duration::from_secs(30))), Some(Duration::from_secs(30)));
        }

        let configured = StreamStartCommitPolicy::from_settings(&settings);
        assert_eq!(configured.mode, StreamCommitMode::VisibleGrace);
        let expired = attempt_commit_policy(configured, Some(&state));
        assert_eq!(expired.mode, StreamCommitMode::Immediate);
        assert_eq!(expired.first_visible_grace, Duration::ZERO);
        assert!(!state.has_budget());
    }

    #[test]
    fn retry_budget_requires_minimum_delay_and_attempts_remaining() {
        let mut settings = enabled_settings();
        settings.protocol_proxy_auto_retry_max_attempts = 1;
        let mut state = ProxyAutoRetry::from_settings(&settings).unwrap();
        assert!(state.has_budget());
        assert!(state.schedule(None).is_some());
        assert!(!state.has_budget(), "次数耗尽时不能再预读或等待提交窗口");

        settings.protocol_proxy_auto_retry_max_attempts = 0;
        let mut unlimited = ProxyAutoRetry::from_settings(&settings).unwrap();
        unlimited.waited = unlimited
            .total_wait_budget
            .saturating_sub(PROXY_AUTO_RETRY_MIN_DELAY)
            .saturating_add(Duration::from_nanos(1));
        assert!(!unlimited.has_budget(), "剩余预算不足以进行最短退避时应视为耗尽");
    }

    #[test]
    fn pre_output_events_are_buffered_and_output_events_release() {
        for event in [
            "response.created",
            "response.in_progress",
            "response.queued",
            "response.metadata",
        ] {
            assert!(is_pre_output_stream_event(event), "{event}");
        }
        for event in [
            "response.output_item.added",
            "response.output_text.delta",
            "response.reasoning_summary_text.delta",
            "response.completed",
            "response.failed",
        ] {
            assert!(!is_pre_output_stream_event(event), "{event}");
        }
    }

    fn commit_test_block(event: &str, data: &str) -> String {
        format!("event: {event}\ndata: {data}\n\n")
    }

    #[test]
    fn stream_start_commit_boundary_holds_reasoning_and_tool_work() {
        // 不可见阶段（推理、工具参数、工具项生命周期、未知/非标准事件）都继续
        // 缓冲：此时丢弃重发不会让 Codex 看到重复内容。
        for block in [
            commit_test_block("response.created", "{\"type\":\"response.created\"}"),
            commit_test_block(
                "response.output_item.added",
                "{\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\"}}",
            ),
            commit_test_block(
                "response.function_call_arguments.delta",
                "{\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\"}",
            ),
            commit_test_block(
                "response.output_item.added",
                "{\"type\":\"response.output_item.added\",\"item\":{\"type\":\"message\",\"id\":\"msg_1\"}}",
            ),
            // 推理摘要 part 的 done 此前不在 retry-safe 白名单里；新分类按
            // 「未知事件继续按住」处理，不再提前结束重试窗口。
            commit_test_block(
                "response.reasoning_summary_part.done",
                "{\"type\":\"response.reasoning_summary_part.done\"}",
            ),
            commit_test_block(
                "response.output_item.done",
                "{\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"id\":\"msg_1\"}}",
            ),
            commit_test_block(
                "response.output_item.done",
                "{\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\"}}",
            ),
        ] {
            let event = sse_block_type(&block).expect("event type");
            assert_eq!(
                stream_start_event_kind(&block, &event, StreamCommitMode::VisibleGrace),
                StreamStartEventKind::Hold,
                "{event}"
            );
        }
    }

    #[test]
    fn stream_start_commit_boundary_releases_visible_output_and_terminal_events() {
        for block in [
            commit_test_block(
                "response.output_text.delta",
                "{\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}",
            ),
            commit_test_block(
                "response.refusal.delta",
                "{\"type\":\"response.refusal.delta\",\"delta\":\"no\"}",
            ),
            commit_test_block(
                "response.image_generation_call.partial_image",
                "{\"type\":\"response.image_generation_call.partial_image\",\"partial_image_b64\":\"AAAA\"}",
            ),
            // 不吐 delta、只在 done 里给完整文本的兼容上游也算可见输出。
            commit_test_block(
                "response.output_text.done",
                "{\"type\":\"response.output_text.done\",\"text\":\"hello\"}",
            ),
            commit_test_block(
                "response.refusal.done",
                "{\"type\":\"response.refusal.done\",\"refusal\":\"no\"}",
            ),
            commit_test_block(
                "response.audio.transcript.done",
                "{\"type\":\"response.audio.transcript.done\",\"transcript\":\"hi\"}",
            ),
        ] {
            let event = sse_block_type(&block).expect("event type");
            assert_eq!(
                stream_start_event_kind(&block, &event, StreamCommitMode::VisibleGrace),
                StreamStartEventKind::Visible,
                "{event}"
            );
        }
        for block in [
            commit_test_block("response.completed", "{\"type\":\"response.completed\"}"),
            commit_test_block("response.failed", "{\"type\":\"response.failed\"}"),
            commit_test_block("response.incomplete", "{\"type\":\"response.incomplete\"}"),
            commit_test_block("error", "{\"type\":\"error\"}"),
            // 非消息输出项完成 = 工具调用参数收齐，提交不会延迟 Codex 执行。
            commit_test_block(
                "response.output_item.done",
                "{\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\"}}",
            ),
            commit_test_block(
                "response.output_item.done",
                "{\"type\":\"response.output_item.done\",\"item\":{\"type\":\"web_search_call\",\"id\":\"ws_1\"}}",
            ),
        ] {
            let event = sse_block_type(&block).expect("event type");
            assert_eq!(
                stream_start_event_kind(&block, &event, StreamCommitMode::VisibleGrace),
                StreamStartEventKind::Terminal,
                "{event}"
            );
        }
    }

    #[test]
    fn commit_policy_reads_mode_and_grace_window_from_settings() {
        let defaults = StreamStartCommitPolicy::from_settings(
            &crate::settings::BackendSettings::default(),
        );
        assert_eq!(defaults.mode, StreamCommitMode::VisibleGrace);
        assert_eq!(defaults.first_visible_grace, Duration::from_millis(1000));

        let mut settings = crate::settings::BackendSettings::default();
        settings.protocol_proxy_auto_retry_commit_delay_ms = 0;
        assert!(
            StreamStartCommitPolicy::from_settings(&settings)
                .first_visible_grace
                .is_zero()
        );

        settings.protocol_proxy_auto_retry_mode = "streaming-legacy".to_string();
        let legacy = StreamStartCommitPolicy::from_settings(&settings);
        assert_eq!(legacy.mode, StreamCommitMode::Immediate);

        // 重试预算用尽时退回旧提交时机。
        assert_eq!(
            defaults.without_retry_budget().mode,
            StreamCommitMode::Immediate
        );
    }

    #[test]
    fn legacy_commit_mode_releases_on_first_unreplayable_event() {
        // 旧模式：工具调用参数与正文都在第一个事件立即提交。
        for block in [
            commit_test_block(
                "response.output_item.added",
                "{\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\"}}",
            ),
            commit_test_block(
                "response.output_item.added",
                "{\"type\":\"response.output_item.added\",\"item\":{\"type\":\"message\",\"id\":\"msg_1\"}}",
            ),
            commit_test_block(
                "response.output_text.delta",
                "{\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}",
            ),
        ] {
            let event = sse_block_type(&block).expect("event type");
            assert_eq!(
                stream_start_event_kind(&block, &event, StreamCommitMode::Immediate),
                StreamStartEventKind::Terminal,
                "{event}"
            );
        }
        // 推理事件仍然可安全重放，旧模式也先按住。
        let reasoning_delta = commit_test_block(
            "response.reasoning_summary_text.delta",
            "{\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"thinking\"}",
        );
        assert_eq!(
            stream_start_event_kind(
                &reasoning_delta,
                "response.reasoning_summary_text.delta",
                StreamCommitMode::Immediate,
            ),
            StreamStartEventKind::Hold
        );
    }

    #[test]
    fn overload_error_event_is_rewritten_for_codex_native_retry() {
        let mut t = ResponsesSseTransformer::default();
        let out = t.push_bytes(b"event: error\ndata:{\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"Our servers are currently overloaded. Please try again later.\"}}\n\n");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("event: response.failed"), "{text}");
        assert!(text.contains("\"code\":\"server_overloaded\""), "{text}");
        assert!(!text.contains("server_is_overloaded"), "{text}");
        assert!(t.finish().is_some());
    }

    #[test]
    fn reasoning_events_stay_safe_to_replay_until_real_output() {
        let reasoning_item = concat!(
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\"}}\n\n",
        );
        assert!(stream_event_is_retry_safe(reasoning_item, "response.output_item.added"));
        let message_item = concat!(
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"message\",\"id\":\"msg_1\"}}\n\n",
        );
        assert!(!stream_event_is_retry_safe(message_item, "response.output_item.added"));
        let reasoning_delta = "event: response.reasoning_summary_text.delta\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"thinking\"}\n\n";
        assert!(stream_event_is_retry_safe(reasoning_delta, "response.reasoning_summary_text.delta"));
        let text_delta = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n";
        assert!(!stream_event_is_retry_safe(text_delta, "response.output_text.delta"));
        let reasoning_part = "event: response.content_part.added\ndata: {\"type\":\"response.content_part.added\",\"part\":{\"type\":\"reasoning_text\"}}\n\n";
        assert!(stream_event_is_retry_safe(reasoning_part, "response.content_part.added"));
    }

    #[test]
    fn incremental_sse_scan_preserves_unicode_split_boundaries_and_unconsumed_tail() {
        let prefix = "data: 中文\r\n\r\ndata: 🦀\n\ndata: [DONE]\n\n";
        let stream = format!("{prefix}data: late\n\n");
        for width in 1..=stream.len() {
            let mut buffer = String::new();
            let mut utf8 = Vec::new();
            let mut seen = Vec::new();
            let mut done = false;
            for part in stream.as_bytes().chunks(width) {
                let old = buffer.len();
                append_utf8_safe(&mut buffer, &mut utf8, part);
                if !done {
                    consume_sse_blocks(&mut buffer, old, |block| {
                        seen.push(block.to_owned());
                        done = block == "data: [DONE]";
                        !done
                    });
                }
            }
            assert_eq!(seen, ["data: 中文", "data: 🦀", "data: [DONE]"]);
            assert_eq!(buffer, "data: late\n\n");
        }
    }

    #[test]
    fn sse_boundary_supports_lf_and_crlf() {
        let lf = b"event: x\ndata: {}\n\ndata: tail";
        assert_eq!(next_sse_boundary(lf, 0), Some(19));
        let crlf = b"event: x\r\ndata: {}\r\n\r\ndata: tail";
        assert_eq!(next_sse_boundary(crlf, 0), Some(22));
        assert_eq!(next_sse_boundary(b"partial", 0), None);
    }

    #[test]
    fn stream_failure_payload_reads_nested_response_error() {
        let block = "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"server_overloaded\",\"message\":\"Selected model is at capacity. Please try a different model.\"}}}";
        let (code, message) = stream_failure_payload(block);
        assert_eq!(code.as_deref(), Some("server_overloaded"));
        assert!(message.unwrap_or_default().contains("at capacity"));
        assert!(stream_failure_is_retryable(
            code.as_deref(),
            Some("Selected model is at capacity. Please try a different model.")
        ));
    }

    #[test]
    fn stream_failure_payload_reads_string_error_as_message() {
        // xAI 可能把 error 直接写成字符串，code 放在顶层。
        let block = "event: error\ndata: {\"type\":\"error\",\"code\":\"Client specified an invalid argument\",\"error\":\"Could not decrypt the provided encrypted_content.\"}";
        let (code, message) = stream_failure_payload(block);
        assert_eq!(code.as_deref(), Some("Client specified an invalid argument"));
        assert_eq!(
            message.as_deref(),
            Some("Could not decrypt the provided encrypted_content.")
        );
        assert!(crate::foreign_reasoning::is_unverifiable_stream_failure(
            code.as_deref(),
            message.as_deref()
        ));
        // 包在 response 里的字符串 error 也一样。
        let nested = "data: {\"type\":\"response.failed\",\"response\":{\"error\":\"upstream boom\"}}";
        let (code, message) = stream_failure_payload(nested);
        assert_eq!(code, None);
        assert_eq!(message.as_deref(), Some("upstream boom"));
    }

    #[test]
    fn stream_failure_payload_reads_top_level_error_shape() {
        let block = "data: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"bad input\"}}";
        let (code, message) = stream_failure_payload(block);
        assert_eq!(code.as_deref(), Some("invalid_request_error"));
        assert_eq!(message.as_deref(), Some("bad input"));
        assert!(!stream_failure_is_retryable(code.as_deref(), message.as_deref()));
    }

    #[test]
    fn permanent_stream_failures_are_not_retried() {
        assert!(!stream_failure_is_retryable(
            Some("context_length_exceeded"),
            Some("Your input exceeds the context window")
        ));
        assert!(!stream_failure_is_retryable(None, None));
        assert!(!stream_failure_is_retryable(
            Some("invalid_request_error"),
            Some("capacity field is invalid")
        ));
        assert!(stream_failure_is_retryable(Some("server_overloaded"), None));
        // 整段缓冲读到 EOF 没有终态：还没写给客户端，可以重发（#3563）。
        assert!(stream_failure_is_retryable(Some(STREAM_INCOMPLETE_CODE), None));
    }

    async fn accept_retry_fixture(listener: &tokio::net::TcpListener) -> tokio::net::TcpStream {
        use tokio::io::AsyncReadExt;
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(socket.read_u8().await.unwrap());
        }
        let len = String::from_utf8(head).unwrap().to_ascii_lowercase().lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .unwrap().trim().parse::<usize>().unwrap();
        socket.read_exact(&mut vec![0; len]).await.unwrap();
        socket
    }

    #[test]
    fn request_replay_borrows_plain_bodies_and_preserves_modified_output_and_fallback() {
        let plain = r#"{"model":"model-a","input":[{"type":"function_call_output","output":"before"}]}"#;
        let mut request: Value = serde_json::from_str(plain).unwrap();
        let mut replay = RequestReplay::new(&request, Some(plain)).unwrap();
        assert!(std::ptr::eq(replay.body.as_ref(), plain));
        assert_eq!(replay.retry(None).unwrap(), request);

        request["input"][0]["output"] = json!("after");
        let mut changed = RequestReplay::new(&request, None).unwrap();
        request["input"][0]["output"] = json!("upstream-only");
        let first = changed.retry(Some("model-b".into())).unwrap();
        assert_eq!(first["model"], "model-b");
        assert_eq!(first["input"][0]["output"], "after");
        assert_eq!(changed.retry(None).unwrap(), first);
        assert_eq!(changed.retry(Some("model-c".into())).unwrap()["model"], "model-c");
        assert_eq!(replay.retry(None).unwrap()["input"][0]["output"], "before");
    }

    #[test]
    fn request_policy_never_increases_existing_retry_limits() {
        for (enabled, configured, limit, expected) in [
            (false, 0, Some(5), None),
            (true, 2, Some(20), Some(Some(2))),
            (true, 0, Some(3), Some(Some(3))),
            (true, 0, Some(0), None),
            (true, 0, None, Some(None)),
        ] {
            let mut settings = enabled_settings();
            settings.protocol_proxy_auto_retry = enabled;
            settings.protocol_proxy_auto_retry_max_attempts = configured;
            restrict_auto_retries(&mut settings, limit);
            assert_eq!(ProxyAutoRetry::from_settings(&settings).map(|state| state.remaining), expected);
        }
    }

    #[tokio::test]
    async fn request_policy_limits_real_retries_and_stops_during_retry_after() {
        use tokio::io::AsyncWriteExt;
        use crate::extension_gateway::RequestLimits;
        for (max_retries, timed, expected_hits) in [(0, false, 1), (1, false, 2), (1, true, 1)] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let mut settings = enabled_settings();
            settings.protocol_proxy_auto_retry_max_attempts = 0;
            settings.protocol_proxy_auto_retry_interval_seconds = 0;
            settings.protocol_proxy_auto_retry_status_codes = vec![503];
            let relay = crate::settings::RelayProfile {
                id: format!("policy-{}", listener.local_addr().unwrap().port()),
                relay_mode: crate::settings::RelayMode::PureApi,
                protocol: RelayProtocol::Responses,
                base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
                api_key: "fixture".to_string(),
                ..Default::default()
            };
            let open = Box::pin(open_with_request_limits(
                json!({"model":"gpt-6.1-sol","input":"hi","stream":true}), None,
                settings, None, "/responses", None, ProxySessionHeaders::default(), None,
                Some(ForcedRelay { relay, upstream_model: None, auto_retry: true, gateway_retry: None }),
                RequestLimits {
                    max_retries: Some(max_retries),
                    open_timeout: timed.then_some(Duration::from_secs(1)),
                    max_concurrent_opens: Some(1),
                },
            ));
            let server = async {
                for _ in 0..expected_hits {
                    let mut socket = accept_retry_fixture(&listener).await;
                    let delay = if timed { 30 } else { 0 };
                    socket.write_all(format!("HTTP/1.1 503 Busy\r\nRetry-After: {delay}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").as_bytes()).await.unwrap();
                }
            };
            let (response, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(open, server)
            }).await.expect("不能继续等待或发出额外请求");
            let response = response.unwrap();
            if timed {
                assert_eq!(response.status_code, 400);
                let body: Value = serde_json::from_slice(&response.buffered_body.unwrap()).unwrap();
                assert_eq!(body["error"]["code"], "extension_rejected");
            } else {
                assert_eq!(response.status_code, 503);
                assert_eq!(response.request_trace.unwrap().attempts, expected_hits);
            }
        }
    }

    #[tokio::test]
    async fn direct_retry_cancellation_interrupts_finite_and_unlimited_backoff() {
        use tokio::io::AsyncWriteExt;
        // 两笔取消记录也会落盘，不能写进并行用例临时接管的日志。
        let _log_guard = crate::request_log::request_log_test_guard();
        for attempts in [1, 0] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let mut settings = enabled_settings();
            settings.protocol_proxy_auto_retry_max_attempts = attempts;
            settings.protocol_proxy_auto_retry_status_codes = vec![503];
            let log = crate::launcher::ProxyRequestLog::begin("POST", "/responses", None, None);
            let id = &log.entry.id;
            let relay = crate::settings::RelayProfile {
                id: format!("cancel-{id}"),
                relay_mode: crate::settings::RelayMode::PureApi,
                protocol: RelayProtocol::Responses,
                base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
                api_key: "fixture".to_string(),
                ..Default::default()
            };
            let request = open_responses_proxy_request_for_relay(
                r#"{"model":"gpt-6.1-sol","input":"hi","stream":true}"#,
                settings,
                ForcedRelay { relay, upstream_model: None, auto_retry: true, gateway_retry: None },
                None, "/responses", ProxySessionHeaders::default(), Some(id),
            );
            let cancel = async {
                let mut socket = accept_retry_fixture(&listener).await;
                socket.write_all(b"HTTP/1.1 503 Busy\r\nRetry-After: 30\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await.unwrap();
                while !crate::request_log::running_requests().iter().any(|entry| {
                    &entry.id == id && entry.phase.as_deref() == Some("retrying")
                }) {
                    tokio::task::yield_now().await;
                }
                assert!(crate::request_log::cancel_live_request(id));
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(request, cancel)
            }).await.expect("取消应中断 30 秒的 Retry-After 等待");
            let error = result.err().expect("取消后不能继续重发");
            assert!(error.to_string().contains("手动取消"));
        }
    }

    #[test]
    fn official_server_is_overloaded_error_is_retryable() {
        assert!(stream_failure_is_retryable(
            Some("server_is_overloaded"),
            Some("Our servers are currently overloaded. Please try again later.")
        ));
        assert!(stream_failure_is_retryable(
            None,
            Some("Our servers are currently overloaded. Please try again later.")
        ));
        assert!(!stream_failure_is_retryable(
            Some("rate_limit_exceeded"),
            Some("Rate limit reached for requests")
        ));
    }

    /// issue #3298：裸 `error` 事件里的策略拒绝要改写成 Codex 认作终态的
    /// response.failed，否则 Codex 把它当网络断流自动重试。
    #[test]
    fn policy_error_event_is_rewritten_to_response_failed() {
        let mut t = ResponsesSseTransformer::default();
        let out = t.push_bytes(
            b"event: error\ndata:{\"type\":\"error\",\"error\":{\"type\":\"invalid_request\",\"code\":\"cyber_policy\",\"message\":\"This content was flagged for possible cybersecurity risk.\"}}\n\n",
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("event: response.failed"), "{text}");
        assert!(text.contains("\"code\":\"cyber_policy\""), "{text}");
        assert!(text.contains("cybersecurity risk"), "{text}");
        assert!(!text.contains("event: error"), "{text}");
        assert!(t.finish().is_some(), "策略拒绝是终态失败");
    }

    #[test]
    fn stream_incomplete_keeps_its_original_error_instead_of_overload() {
        let body = b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"stream_incomplete\",\"message\":\"early EOF\"}}}\n\n";
        let mut t = ResponsesSseTransformer::default();
        assert_eq!(t.push_bytes(body), body.as_slice());
        assert!(t.has_failed());
        assert!(t.take_failure_detail().unwrap().contains("stream_incomplete"));
        assert!(t.finish().is_some());
    }

    #[test]
    fn standalone_upstream_errors_are_terminal_for_peek_and_delivery() {
        for code in ["insufficient_quota", "context_length_exceeded", "invalid_api_key", "rate_limit_exceeded"] {
            for prefix in ["", "event: message\r\n", "event: error\r\n"] {
                let body = format!("{prefix}data: {{\"error\":{{\"type\":\"invalid_request_error\",\"code\":\"{code}\",\"message\":\"fixture\"}}}}");
                assert_eq!(sse_block_type(&body).as_deref(), Some("error"));
                for suffix in ["", "\r\n\r\n"] {
                    let mut t = ResponsesSseTransformer::default();
                    let mut bytes = t.push_bytes(format!("{body}{suffix}").as_bytes());
                    bytes.extend(t.flush_eof());
                    assert!(t.has_failed());
                    let output = sse_block_json(std::str::from_utf8(&bytes).unwrap()).unwrap();
                    assert_eq!(output["type"], "response.failed");
                    assert_eq!(output["response"]["error"]["code"], code);
                    assert_eq!(output["response"]["error"]["message"], "fixture");
                    assert!(t.final_response_usage().is_none());
                    assert!(!t.finish().unwrap().contains("fixture"));
                }
            }
        }
        for body in ["data: {\"error\":null}\n\n", "data: {\"item\":{\"error\":{\"code\":\"insufficient_quota\"}}}\n\n", "data: {\"type\":\"response.output_item.done\",\"error\":{\"code\":\"item_error\"}}\n\n"] {
            let mut t = ResponsesSseTransformer::default();
            assert_eq!(t.push_bytes(body.as_bytes()), body.as_bytes());
            assert!(!t.has_failed());
        }
    }

    #[test]
    fn chat_stream_keeps_specific_error_code_alongside_generic_type() {
        let mut t = ChatSseToResponsesConverter::default();
        let bytes = t.push_bytes(b"data: {\"error\":{\"type\":\"invalid_request_error\",\"code\":\"context_length_exceeded\",\"message\":\"context full\"}}\n\ndata: [DONE]\n\n");
        let output = String::from_utf8(bytes).unwrap();
        let failure = output.split("\n\n").filter_map(sse_block_json).find(|v| v["type"] == "response.failed").unwrap();
        assert_eq!(failure["response"]["error"]["type"], "invalid_request_error");
        assert_eq!(failure["response"]["error"]["code"], "context_length_exceeded");
        assert!(!output.contains("response.completed"));
        assert!(t.has_failed());
    }

    #[test]
    fn inline_summary_has_compaction_budget_without_changing_regular_streams() {
        let mut body = json!({"input":[{"role":"user","content":COMPACTION_SUMMARY_INSTRUCTION}]});
        let timeout = |body: &Value, configured| {
            responses_request_header_timeout(configured, true, false, false, body)
        };
        assert_eq!(timeout(&body, None), Some(Duration::from_secs(600)));
        assert_eq!(timeout(&body, Some(240)), Some(Duration::from_secs(600)));
        assert_eq!(timeout(&body, Some(0)), None);
        body["input"][0]["content"] = json!("continue");
        assert_eq!(timeout(&body, None), Some(Duration::from_secs(120)));
        assert_eq!(timeout(&body, Some(240)), Some(Duration::from_secs(240)));
        body["client_metadata"] = json!({"x-codex-turn-metadata":
            r#"{"request_kind":"compaction","compaction":{"implementation":"responses"}}"#});
        assert_eq!(timeout(&body, None), Some(Duration::from_secs(600)));
    }

    #[test]
    fn joined_done_preserves_a_real_terminal_across_chunk_and_eof_boundaries() {
        for sep in ["\n", "\r\n"] {
            for suffix in ["", "\n\n", "\r\n\r\n"] {
                let done = format!("{sep}data: [DONE]{suffix}");
                let body = format!("data: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\",\"output\":[]}}}}{done}");
                for width in [1, 7, body.len()] {
                    let mut t = ResponsesSseTransformer::default();
                    let mut bytes = Vec::new();
                    for part in body.as_bytes().chunks(width) {
                        bytes.extend(t.push_bytes(part));
                    }
                    bytes.extend(t.flush_eof());
                    assert!(t.has_completed());
                    assert!(t.finish().is_none());
                    let output = String::from_utf8(bytes).unwrap().replace("\r\n", "\n");
                    assert!(output.contains("}}\n\ndata: [DONE]\n\n"), "{output}");
                }

                let mut chat = ChatSseToResponsesConverter::default();
                let body = format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"你好\"}},\"finish_reason\":\"stop\"}}]}}{done}");
                let mut bytes = Vec::new();
                for part in body.as_bytes().chunks(2) {
                    bytes.extend(chat.push_bytes(part));
                }
                bytes.extend(chat.flush_eof());
                bytes.extend(chat.finish());
                let output = String::from_utf8(bytes).unwrap();
                assert!(output.contains("你好"));
                assert_eq!(output.matches("event: response.completed").count(), 1);
                assert!(!chat.has_failed());
            }
        }
    }

    #[test]
    fn joined_done_does_not_upgrade_a_cutoff_or_rejection_to_success() {
        for body in [
            "data: {\"type\":\"response.completed\"",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"failed\"}}",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"private\"}",
            "data: [DONE]",
        ] {
            let frame = format!("{body}\ndata: [DONE]\n\n");
            assert!(split_joined_done(&frame, true).is_none());
            let mut t = ResponsesSseTransformer::default();
            t.push_bytes(frame.as_bytes());
            assert!(!t.has_completed());
            assert!(!t.finish().unwrap().contains("private"));
        }
        let mut t = ResponsesSseTransformer::default();
        t.push_bytes(b"data: [DONE]\n\n");
        assert!(t.finish().unwrap().contains("[DONE]"));
        for code in ["context_length_exceeded", "max_context_length_exceeded", "request_too_large"] {
            let mut t = ResponsesSseTransformer::default();
            let frame = format!("event: error\ndata: {{\"type\":\"error\",\"error\":{{\"code\":\"{code}\",\"message\":\"too long\"}}}}\ndata: [DONE]\n\n");
            let output = String::from_utf8(t.push_bytes(frame.as_bytes())).unwrap();
            assert!(t.has_failed());
            assert!(output.contains("event: response.failed"));
            assert!(output.contains(code));
            assert!(!output.contains("[DONE]"));
        }
        let mut chat = ChatSseToResponsesConverter::default();
        chat.push_bytes(b"data: {\"choices\":[{\"finish_reason\":\"insufficient_system_resource\"}]}\ndata: [DONE]\n\n");
        assert!(chat.has_failed());
    }

    #[test]
    fn coalesced_last_json_events_survive_chunk_boundaries_and_clean_eof() {
        for ending in ["\n", "\r\n"] {
            for tail in ["", "\n", "\n\n", "\ndata: [DONE]\n\n"] {
                let body = format!(concat!(
                    "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"结尾\"}}\n",
                    "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\",\"usage\":{{\"input_tokens\":31,\"output_tokens\":2}}}}}}{}"
                ),tail).replace('\n',ending);
                let mut t = ResponsesSseTransformer::default();
                let mut out = Vec::new();
                for piece in body.as_bytes().chunks(1) { out.extend(t.push_bytes(piece)); }
                out.extend(t.flush_eof());
                assert!(t.has_completed(),"{body}");
                assert_eq!(t.take_usage().unwrap().input_tokens,31);
                let text = String::from_utf8(out).unwrap().replace("\r\n","\n");
                assert!(text.contains("结尾\"}\n\nevent: response.completed"),"{text}");
                assert_eq!(text.matches("\"type\":\"response.completed\"").count(),1);
                assert!(t.finish().is_none());
            }
        }
    }

    #[test]
    fn coalesced_chat_finish_and_usage_are_preserved_without_replay() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"最后\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":19,\"completion_tokens\":2}}\n",
            "data: [DONE]\n\n",
        );
        let mut chat = ChatSseToResponsesConverter::default();
        let mut bytes = Vec::new();
        for chunk in body.as_bytes().chunks(2) { bytes.extend(chat.push_bytes(chunk)); }
        bytes.extend(chat.finish());
        let out = String::from_utf8(bytes).unwrap();
        assert!(out.contains("最后"),"{out}");
        assert!(out.contains("\"input_tokens\":19"),"{out}");
        assert_eq!(out.matches("event: response.completed").count(),1);
    }

    #[test]
    fn coalesced_repair_preserves_multiline_json_and_rejects_bad_prefixes() {
        for body in [
            "data: {\"type\":\"response.output_text.delta\",\ndata: \"delta\":\"结尾\"}\n\n",
            "data: {\"broken\":\ndata: {\"type\":\"response.completed\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"foo\"}\ndata: [DONE]\n\n",
        ] {
            let mut t = ResponsesSseTransformer::default();
            assert_eq!(t.push_bytes(body.as_bytes()),body.as_bytes());
            assert!(!t.has_completed());
            assert!(t.finish().is_some());
        }
        let mut t = ResponsesSseTransformer::default();
        let out = t.push_bytes(concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"foo\"}\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"bad_request\"}}}\n",
            "data: [DONE]\n\n"
        ).as_bytes());
        assert!(t.has_failed());
        assert!(!String::from_utf8(out).unwrap().contains("[DONE]"));
    }

    #[test]
    fn missing_json_type_requires_matching_terminal_status_to_repair_an_eof() {
        let mut t = ResponsesSseTransformer::default();
        let event = b"event: response.completed\ndata: {\"response\":{\"id\":\"r\",\"status\":\"completed\"}}";
        assert!(t.push_bytes(event).is_empty());
        let bytes = t.flush_eof();
        assert!(t.has_completed());
        let event = super::sse_block_json(std::str::from_utf8(&bytes).unwrap()).unwrap();
        assert_eq!(event["type"],"response.completed");
        assert_eq!(event["response"]["id"],"r");
    }

    #[test]
    fn native_eof_requires_explicit_valid_terminal_json() {
        for tail in [
            "event: response.completed\ndata: {",
            "event: response.completed\ndata: {}",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"failed\"}}",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"response.completed\"}",
            "data: [DONE]",
        ] {
            let mut t = ResponsesSseTransformer::default();
            assert!(t.push_bytes(tail.as_bytes()).is_empty());
            assert!(t.flush_eof().is_empty());
            assert!(t.finish().is_some());
        }
        let mut t = ResponsesSseTransformer::default();
        let failure = b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"quota\"}}}";
        assert!(t.push_bytes(failure).is_empty());
        assert_eq!(t.flush_eof(), [failure.as_slice(), b"\n\n"].concat());
        assert!(t.has_failed());
        assert!(t.finish().is_some());
    }

    /// 非 policy 的裸 `error` 事件保持原样转发，不改变既有行为。
    #[test]
    fn non_policy_error_event_is_forwarded_verbatim() {
        let mut t = ResponsesSseTransformer::default();
        let body = b"event: error\ndata:{\"type\":\"error\",\"error\":{\"code\":\"server_error\",\"message\":\"upstream exploded\"}}\n\n";
        let out = t.push_bytes(body);
        assert_eq!(out, body.to_vec());
    }
}

#[cfg(test)]
mod compaction_probe_body_limit_tests {
    use super::*;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    #[tokio::test]
    async fn oversized_content_length_is_rejected_before_body_read() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("x"))
            .mount(&server)
            .await;

        let mut response = reqwest::get(server.uri()).await.unwrap();
        let error = read_limited_upstream_body(&mut response, 0)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("上游响应体超过"));
    }
}
#[derive(Default)]
pub(crate) struct ResponsesSseTransformer {
    inline_reasoning: Option<Box<inline_reasoning::Stream>>,
    buf: Vec<u8>,
    saw_done_marker: bool,
    event_tail: [u8; 4],
    completed: bool,
    failed: bool,
    failure: Option<String>,
    /// 当前事件已超过缓冲上限，正在原样透传；值为从事件开头识别出的类型。
    passthrough_event: Option<String>,
    unclassified_large_event: bool,
    /// 请求把 `apply_patch` 声明成了 function 工具：此时 JSON 参数就是正确格式，不能解包。
    apply_patch_declared_as_function: bool,
    /// 从 `response.completed` 里抓到的 usage，供请求日志使用。
    usage: Option<crate::request_log::RequestUsage>,
    final_response_usage: Option<crate::request_log::FinalResponseUsage>,
    final_response_invalid: bool,
    /// 终态失败事件里的 code/message 摘要。只进请求日志与诊断日志，
    /// 不拼进 failure 原因（原因会随 SSE 回给客户端，不能泄露上游 payload）。
    failure_detail: Option<String>,
    /// 下游不是 Codex（经网关接入的 Grok 等）：去掉 ChatGPT 订阅后端私有的事件，
    /// 这些客户端按标准 Responses 事件解析，遇到不认识的类型会直接报错。
    strip_backend_events: bool,
    /// 给缺 `phase` 的助手消息补阶段标记（issue #2659），见 [`MessagePhaseFill`]。
    phase_fill: Option<MessagePhaseFill>,
    /// 只补阶段标记、其余事件原样放行：接在别的 SSE 转换器后面用（见 [`Self::phase_fill_only`]）。
    phase_only: bool,
}

/// 给第三方 Responses 上游缺失的助手消息 `phase` 补标记（issue #2659）。
///
/// Codex 桌面端只在本轮最后一条助手消息带 `phase: "final_answer"` 时，才把它之前的
/// 推理、命令和过程性消息收进可折叠的「已处理 X 分钟」；官方模型会逐条给出
/// `commentary` / `final_answer`，第三方模型通常不带这个字段，整轮过程就一直展开。
///
/// 一条消息是不是最终回答，要看同一个响应里它后面还有没有工具调用，所以缺 `phase`
/// 的消息 `output_item.done` 先暂存，等下一个输出项开始（判为 `commentary`）或
/// `response.completed`（本响应没有工具调用才判为 `final_answer`）时再补上并放行。
/// 上游已带 `phase` 的消息（官方模型）不暂存、不改写；失败/中断时原样放行。
#[derive(Default)]
struct MessagePhaseFill {
    /// 暂存的消息事件：原始 SSE 文本、解析后的 data JSON，以及回退文本（流式增量/完成文本）。
    pending: Option<(String, Value, String)>,
    /// 本响应里已经出现过需要客户端执行的工具调用（这一轮还会继续）。
    saw_client_tool_call: bool,
    /// 当前正在流式生成的助手消息文本，作为 `output_item.done` 缺 `content` 时的回退（issue #3609）。
    streamed_text: String,
}

/// 需要 Codex 执行后再发起下一次请求的输出项类型。
fn is_client_tool_call_item_type(item_type: &str) -> bool {
    matches!(
        item_type,
        "function_call" | "custom_tool_call" | "local_shell_call" | "tool_search_call"
    )
}

/// Codex 桌面端的独立界面指令（例如 `::browser-complete{title="..."}`）。
///
/// 桌面端只在 `phase == "commentary"` 的助手消息里消费它，并且整条消息只能是这一条指令；
/// 标成 `final_answer` 的话指令原文会当作最终回复显示在聊天里（issue #3244 / #3609）。
///
/// 统一识别独立的单行 `::name{...}` 形态（忽略首尾空白，校验花括号在末尾恰好闭合、
/// 跳过双引号内的字符与转义），避免前导换行/空格或其他同类 UI 指令漏成最终回复。
fn is_standalone_ui_directive(text: &str) -> bool {
    let text = text.trim();
    if text.contains('\n') || text.contains('\r') {
        return false;
    }
    let Some(rest) = text.strip_prefix("::") else {
        return false;
    };
    let Some(brace_pos) = rest.find('{') else {
        return false;
    };
    let name = &rest[..brace_pos];
    let mut name_chars = name.chars();
    let Some(first) = name_chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic()
        || !name_chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
    {
        return false;
    }
    let body = &rest[brace_pos..];
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in body.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    // 花括号闭合处必须是整条消息的末尾，防止把 `::foo{a="1"} 正文` 或多条拼接误判成单条指令。
                    return idx + ch.len_utf8() == body.len();
                }
            }
            _ => {}
        }
    }
    false
}

/// 给缺 `phase` 的助手消息选阶段：后面还有工具调用，或整条消息只是一条界面指令时是
/// `commentary`，否则是本轮最终回答。
fn filled_message_phase(text: &str, followed_by_tool_call: bool) -> &'static str {
    if followed_by_tool_call || is_standalone_ui_directive(text) {
        "commentary"
    } else {
        "final_answer"
    }
}

/// Responses 消息项里的全部文字（按顺序拼接 `output_text` / `text` / 无 type 的文本段）。
fn response_message_item_text(item: &Value) -> String {
    item.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|part| {
            matches!(
                part.get("type").and_then(Value::as_str),
                Some("output_text" | "text") | None
            )
        })
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect()
}

/// 判断 item 是否为助手消息。
fn is_assistant_message_item(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("message")
        && item.get("role").and_then(Value::as_str) == Some("assistant")
}

/// 缺 `phase`（或空字符串）的助手消息完成事件。
fn is_phaseless_assistant_message_done(event_type: &str, data: &Value) -> bool {
    if event_type != "response.output_item.done" {
        return false;
    }
    let Some(item) = data.get("item") else {
        return false;
    };
    is_assistant_message_item(item)
        && item
            .get("phase")
            .is_none_or(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()))
}

/// 独立 UI 指令消息如果上游误标了 `phase: "final_answer"`，也必须降成 `commentary`（issue #3609）。
fn is_final_answer_standalone_directive_done(
    event_type: &str,
    data: &Value,
    streamed_fallback: &str,
) -> bool {
    if event_type != "response.output_item.done" {
        return false;
    }
    let Some(item) = data.get("item") else {
        return false;
    };
    if !is_assistant_message_item(item)
        || item.get("phase").and_then(Value::as_str) != Some("final_answer")
    {
        return false;
    }
    let item_text = response_message_item_text(item);
    let text = if item_text.is_empty() {
        streamed_fallback
    } else {
        item_text.as_str()
    };
    is_standalone_ui_directive(text)
}

/// 修补 `response.completed` 事件 `response.output` 里误标为 `final_answer` 的独立 UI 指令消息。
fn patch_completed_standalone_directive_phases(event_str: &str, data: &Value) -> Option<Vec<u8>> {
    let output = data.pointer("/response/output").and_then(Value::as_array)?;
    let needs_patch = output.iter().any(|item| {
        is_assistant_message_item(item)
            && item.get("phase").and_then(Value::as_str) == Some("final_answer")
            && is_standalone_ui_directive(&response_message_item_text(item))
    });
    if !needs_patch {
        return None;
    }
    let mut patched = data.clone();
    if let Some(items) = patched
        .pointer_mut("/response/output")
        .and_then(Value::as_array_mut)
    {
        for item in items {
            if is_assistant_message_item(item)
                && item.get("phase").and_then(Value::as_str) == Some("final_answer")
                && is_standalone_ui_directive(&response_message_item_text(item))
                && let Some(obj) = item.as_object_mut()
            {
                obj.insert("phase".to_string(), json!("commentary"));
            }
        }
    }
    serde_json::to_string(&patched)
        .ok()
        .map(|new_data| replace_sse_data_line(event_str, &new_data).into_bytes())
}

impl MessagePhaseFill {
    /// 观察一个事件；返回需要先于该事件写出的暂存/改写消息字节，
    /// 以及当前事件本身是否已被本方法消费（被消费时调用方不应再原样写出它）。
    fn observe(&mut self, event_str: &str, event_type: &str, data: &Value) -> (Vec<u8>, bool) {
        let item_type = data
            .pointer("/item/type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_item_event = matches!(
            event_type,
            "response.output_item.added" | "response.output_item.done"
        );
        if is_item_event && is_client_tool_call_item_type(item_type) {
            self.saw_client_tool_call = true;
        }
        match event_type {
            "response.created" => {
                // 新响应：阶段判断只看本响应的输出项。
                self.saw_client_tool_call = false;
                self.streamed_text.clear();
            }
            "response.output_item.added" if item_type == "message" => {
                self.streamed_text.clear();
            }
            "response.output_text.delta" => {
                if let Some(delta) = data.get("delta").and_then(Value::as_str) {
                    self.streamed_text.push_str(delta);
                }
            }
            "response.output_text.done" => {
                if let Some(text) = data.get("text").and_then(Value::as_str) {
                    self.streamed_text.clear();
                    self.streamed_text.push_str(text);
                }
            }
            _ => {}
        }
        let mut out = Vec::new();
        if self.pending.is_some() {
            out = match event_type {
                // 后面还有输出项：这条消息不是本轮最后一条。
                "response.output_item.added" | "response.output_item.done" => {
                    self.release(Some("commentary"))
                }
                "response.completed" => {
                    let text = self
                        .pending
                        .as_ref()
                        .map(|(_, data, fallback)| {
                            let item_text = data
                                .get("item")
                                .map(response_message_item_text)
                                .unwrap_or_default();
                            if item_text.is_empty() {
                                fallback.clone()
                            } else {
                                item_text
                            }
                        })
                        .unwrap_or_default();
                    self.release(Some(filled_message_phase(&text, self.saw_client_tool_call)))
                }
                // 失败/中断：不猜阶段，原样放行。
                "response.failed" | "response.incomplete" | "error" => self.release(None),
                _ => Vec::new(),
            };
        }
        if is_phaseless_assistant_message_done(event_type, data) {
            let fallback = std::mem::take(&mut self.streamed_text);
            out.extend(self.release(None));
            self.pending = Some((event_str.to_string(), data.clone(), fallback));
            return (out, true);
        }
        if is_final_answer_standalone_directive_done(event_type, data, &self.streamed_text) {
            self.streamed_text.clear();
            let mut patched = data.clone();
            if let Some(item) = patched.get_mut("item").and_then(Value::as_object_mut) {
                item.insert("phase".to_string(), json!("commentary"));
            }
            match serde_json::to_string(&patched) {
                Ok(new_data) => out.extend(replace_sse_data_line(event_str, &new_data).into_bytes()),
                Err(_) => out.extend(event_str.as_bytes()),
            }
            return (out, true);
        }
        if event_type == "response.output_item.done" && item_type == "message" {
            self.streamed_text.clear();
        }
        (out, false)
    }

    /// 放行暂存的消息；`phase` 为 `None` 时原样写出。
    fn release(&mut self, phase: Option<&str>) -> Vec<u8> {
        let Some((event_str, mut data, _)) = self.pending.take() else {
            return Vec::new();
        };
        let Some(phase) = phase else {
            return event_str.into_bytes();
        };
        if let Some(item) = data.get_mut("item").and_then(Value::as_object_mut) {
            item.insert("phase".to_string(), json!(phase));
        }
        match serde_json::to_string(&data) {
            Ok(new_data) => replace_sse_data_line(&event_str, &new_data).into_bytes(),
            Err(_) => event_str.into_bytes(),
        }
    }
}

/// ChatGPT 订阅后端在回复前后附带的私有事件：`response.metadata`（安全缓冲等）、
/// `codex.rate_limits` 等。只有 Codex 自己的客户端认得。
fn is_backend_private_event(event_type: &str) -> bool {
    event_type == "response.metadata" || event_type.starts_with("codex.")
}

/// 单个事件参与改写的最大缓冲字节数（4 MiB）。
///
/// 改写只针对 `apply_patch` 的 output_item.done，这类事件很小；超过上限的事件
/// （典型是高分辨率生图的 base64、在 response.completed 里回显的 output）一律
/// 原样透传，不能截断：过去在这里 fail closed 会让客户端收不到终态事件，
/// Codex 按断流重试，每次重新生图并重复计费。
const RESPONSES_SSE_MAX_EVENT_BYTES: usize = 4 * 1024 * 1024;
/// Chat SSE 转换器里未结束事件的缓冲上限（#3362），与上面的单事件上限一致。
const CHAT_SSE_MAX_BUFFER_BYTES: usize = RESPONSES_SSE_MAX_EVENT_BYTES;
/// 超过上限时 response.failed 里的错误 code。
const CHAT_SSE_EVENT_TOO_LARGE_CODE: &str = "upstream_sse_event_too_large";

/// 保留兼容的空操作入口：阶段标记开关已改为无进程全局可变状态的只读设置查询
/// 与每转换器显式字段（`ChatSseToResponsesConverter::with_message_phase_fill`），
/// 消除并发请求互相覆盖全局原子变量的问题。
pub fn set_message_phase_fill(_enabled: bool) {}

thread_local! {
    /// 测试用的线程级覆盖：并发跑的转换用例只认自己线程上的值，不受磁盘设置或其他用例影响。
    static MESSAGE_PHASE_FILL_OVERRIDE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// 测试用：在当前线程内固定阶段标记开关执行 `run`，结束后复原。
#[doc(hidden)]
pub fn with_message_phase_fill_for_tests<T>(enabled: bool, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            MESSAGE_PHASE_FILL_OVERRIDE.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(MESSAGE_PHASE_FILL_OVERRIDE.with(|cell| cell.replace(Some(enabled))));
    run()
}

/// 按给定设置判断「第三方模型回答完自动折叠过程」（#2659）是否生效。
pub(crate) fn message_phase_fill_enabled_for_settings(
    settings: &crate::settings::BackendSettings,
) -> bool {
    settings.codex_app_third_party_reasoning_collapse
        && !crate::extension_gateway::builtin_replaced("builtin:reasoning-collapse")
        && !crate::builtin_takeover::replaced("reasoning-collapse")
}

pub fn message_phase_fill_enabled() -> bool {
    MESSAGE_PHASE_FILL_OVERRIDE
        .with(|cell| cell.get())
        .unwrap_or_else(|| {
            SettingsStore::default()
                .load()
                .ok()
                .is_some_and(|settings| message_phase_fill_enabled_for_settings(&settings))
        })
}

impl ResponsesSseTransformer {
    /// 按原始请求声明的工具形态创建：只有 freeform（custom）的 `apply_patch`
    /// 才需要把被模型包成 JSON 的输入解包回补丁文本。
    pub(crate) fn for_request(request: Option<&Value>) -> Self {
        let apply_patch_declared_as_function = request
            .and_then(|request| request.get("tools"))
            .and_then(Value::as_array)
            .is_some_and(|tools| {
                tools.iter().any(|tool| {
                    tool.get("type").and_then(Value::as_str) == Some("function")
                        && (tool.get("name").and_then(Value::as_str) == Some("apply_patch")
                            || tool.pointer("/function/name").and_then(Value::as_str)
                                == Some("apply_patch"))
                })
            });
        Self {
            apply_patch_declared_as_function,
            inline_reasoning: inline_reasoning::should_normalize_model(
                request.and_then(|body| body.get("model")),
            )
            .then(Box::default),
            ..Self::default()
        }
    }

    /// 是否给没带阶段标记的助手消息补 `phase`（设置「第三方模型回答完自动折叠过程」，默认关）。
    pub(crate) fn filling_message_phase(mut self, enabled: bool) -> Self {
        self.phase_fill = enabled.then(MessagePhaseFill::default);
        self
    }

    /// 只给缺 `phase` 的助手消息补阶段标记，不做其它改写、不判定成败：
    /// 接在 exec 兼容等自带完整 SSE 转换的链路后面（#2761），那些链路自己负责终态与失败。
    #[cfg(test)]
    pub(crate) fn phase_fill_only() -> Self {
        Self::for_adapted_stream(None, true)
    }

    pub(crate) fn for_adapted_stream(request: Option<&Value>, fill: bool) -> Self {
        Self {
            phase_fill: fill.then(MessagePhaseFill::default),
            phase_only: true,
            ..Self::for_request(request)
        }
    }

    /// 转发给非 Codex 客户端时去掉后端私有事件，见 `strip_backend_events`。
    /// 阶段标记只给 Codex 桌面端折叠用，非 Codex 客户端不补。
    pub(crate) fn stripping_backend_events(mut self, strip: bool) -> Self {
        self.strip_backend_events = strip;
        if strip {
            self.phase_fill = None;
        }
        self
    }

    /// 仅正常 EOF 调用。传输错误仍只释放之前完整的暂存消息。
    pub(crate) fn flush_eof(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.completed && let Some(separator) = responses_eof_separator(&self.buf) {
            out = self.push_bytes(separator);
        }
        out.extend(self.flush_pending());
        out
    }

    /// 上游结束时取出仍在暂存的消息事件（原样，不补阶段）。
    /// 正常流会在 `response.completed` 时放行，这里只兜底断流的情况。
    fn flush_reasoning(&mut self) -> Vec<u8> {
        let frames = self.inline_reasoning.as_mut().map(|state| state.flush()).unwrap_or_default();
        self.normalized_frames(frames)
    }

    fn normalized_frames(&mut self, frames: Vec<String>) -> Vec<u8> {
        let mut bytes = Vec::new();
        for frame in frames {
            bytes.extend(self.process_event_inner(frame.as_bytes(), false));
            if self.failed { break; }
        }
        bytes
    }

    pub(crate) fn flush_pending(&mut self) -> Vec<u8> {
        let mut out = self.flush_reasoning();
        if let Some(fill) = self.phase_fill.as_mut() { out.extend(fill.release(None)); }
        out
    }

    /// Push upstream bytes; returns bytes ready to write to the client.
    pub(crate) fn push_bytes(&mut self, bytes: &[u8]) -> Vec<u8> {
        // 失败是终态：不再累积、分帧或转发后续字节，否则被截断事件的后半段
        // 会被当成一个完整事件发给客户端。
        if self.failed {
            return Vec::new();
        }
        let mut out = Vec::new();
        for &byte in bytes {
            self.event_tail.rotate_left(1);
            self.event_tail[3] = byte;
            let boundary =
                self.event_tail.ends_with(b"\n\n") || self.event_tail.ends_with(b"\n\r\n");
            if self.passthrough_event.is_some() {
                out.push(byte);
                if boundary {
                    self.event_tail = [0; 4];
                    let event_type = self.passthrough_event.take().unwrap_or_default();
                    if !self.phase_only {
                        self.unclassified_large_event |= event_type.is_empty();
                        self.observe_event_type(&event_type);
                    }
                    if self.failed {
                        return out;
                    }
                }
                continue;
            }
            self.buf.push(byte);
            if boundary {
                let event: Vec<u8> = self.buf.drain(..).collect();
                self.event_tail = [0; 4];
                let processed = self.process_event(&event);
                out.extend_from_slice(&processed);
                if self.failed {
                    return out;
                }
            } else if self.buf.len() >= RESPONSES_SSE_MAX_EVENT_BYTES {
                // 超大事件：识别类型后把已缓冲部分连同后续字节原样转发到事件边界。
                let event_type = sse_event_type_from_prefix(&self.buf);
                out.extend(self.flush_reasoning());
                // 暂存的消息必须先于超大事件写出，按该事件类型决定阶段。
                if let Some(fill) = self.phase_fill.as_mut() {
                    out.extend(fill.observe("", &event_type, &Value::Null).0);
                }
                self.passthrough_event = Some(event_type);
                out.append(&mut self.buf);
            }
        }
        out
    }

    fn observe_event_type(&mut self, event_type: &str) {
        match event_type {
            "response.completed" => {
                self.completed = true;
                self.final_response_usage = None;
            }
            "response.failed" => {
                self.fail("原生 Responses 上游返回 response.failed".to_string())
            }
            "response.incomplete" => {
                self.fail("原生 Responses 上游返回 response.incomplete".to_string())
            }
            "error" => self.fail("原生 Responses 上游返回 error 事件".to_string()),
            _ => {}
        }
    }

    pub(crate) fn has_completed(&self) -> bool {
        self.completed && !self.failed
    }

    /// 是否已进入失败终态。转发层应在每个 chunk 后检查，以便在上游保持连接时
    /// 也能立即结束当前流，而不是等到 EOF。
    pub(crate) fn has_failed(&self) -> bool {
        self.failed
    }

    /// 取出 `response.completed` 里捕获的 usage（请求日志用）。
    pub(crate) fn take_usage(&mut self) -> Option<crate::request_log::RequestUsage> {
        self.usage.take()
    }

    pub(crate) fn final_response_usage(&self) -> Option<crate::request_log::FinalResponseUsage> {
        (self.completed
            && !self.failed
            && !self.final_response_invalid
            && self.buf.is_empty()
            && self.passthrough_event.is_none())
        .then(|| self.final_response_usage.clone())
        .flatten()
    }

    /// 取出终态失败的 code/message 摘要（请求日志/诊断日志用，不发给客户端）。
    pub(crate) fn take_failure_detail(&mut self) -> Option<String> {
        self.failure_detail.take()
    }

    /// Flush after stream EOF. Returns failure reason if any.
    pub(crate) fn finish(mut self) -> Option<String> {
        if let Some(failure) = self.failure.take() {
            return Some(failure);
        }
        if self.completed {
            None
        } else if self.unclassified_large_event {
            Some(UNKNOWN_LARGE_EVENT_STATUS.to_string())
        } else {
            let reason = "原生 Responses 上游在完成事件前结束了响应流";
            // 只区分简短的终止形态，不记录上游帧原文。
            Some(if !self.buf.is_empty() {
                format!("{reason}（末帧未结束，剩余 {} 字节）", self.buf.len())
            } else if self.saw_done_marker {
                format!("{reason}（收到 [DONE]，缺少 response.completed）")
            } else if self.final_response_invalid {
                format!("{reason}（存在无法解析的事件）")
            } else {
                reason.to_string()
            })
        }
    }

    /// 锁定失败终态并丢弃未完成的缓冲残片。只记录第一个失败原因。
    fn fail(&mut self, reason: String) {
        self.failed = true;
        self.buf.clear();
        self.event_tail = [0; 4];
        if self.failure.is_none() {
            self.failure = Some(reason);
        }
    }

    fn process_event(&mut self, event_bytes: &[u8]) -> Vec<u8> {
        self.process_event_inner(event_bytes, true)
    }

    fn process_event_inner(&mut self, event_bytes: &[u8], normalize: bool) -> Vec<u8> {
        let event_str = match std::str::from_utf8(event_bytes) {
            Ok(s) => s,
            Err(_) => {
                self.final_response_invalid = true;
                return event_bytes.to_vec();
            }
        };

        if let Some(frames) = sse_repair::joined(event_str, true) {
            let mut out = Vec::new();
            for frame in frames {
                out.extend(self.process_event_inner(format!("{frame}\n\n").as_bytes(), normalize));
                if self.failed { break; }
            }
            return out;
        }
        if let Some((event, marker)) = split_joined_done(event_str, true) {
            let mut frame = event.as_bytes().to_vec();
            frame.push(b'\n');
            let mut output = self.process_event_inner(&frame, normalize);
            if !self.failed {
                output.extend_from_slice(marker.as_bytes());
            }
            return output;
        }

        // 先提取 SSE event: 字段作为回退类型名（与 NativeResponsesSseObserver 一致）
        let sse_event_name = event_str
            .lines()
            .find_map(|line| strip_sse_field(line, "event"))
            .map(str::trim)
            .map(str::to_string);

        let data_json_str = match extract_sse_data(event_str) {
            Some(s) => s,
            None => return event_bytes.to_vec(),
        };
        let data_json: Value = match serde_json::from_str(&data_json_str) {
            Ok(v) => v,
            Err(_) => {
                if data_json_str.trim() == "[DONE]" {
                    self.saw_done_marker = true;
                    if normalize && self.inline_reasoning.is_some() {
                        let mut out = self.flush_reasoning();
                        out.extend_from_slice(event_bytes);
                        return out;
                    }
                } else {
                    self.final_response_invalid = true;
                }
                return event_bytes.to_vec();
            }
        };

        // data JSON 的 type 优先，回退到 SSE event: 字段
        if let Some(kind) = sse_repair::terminal_name(event_str, &data_json) {
            let mut typed = data_json;
            typed["type"] = json!(kind);
            let patched = replace_sse_data_line(event_str, &typed.to_string());
            return self.process_event_inner(patched.as_bytes(), normalize);
        }
        let event_type_owned = data_json
            .get("type")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or(sse_event_name);
        let event_type = match event_type_owned.as_deref() {
            None | Some("" | "message") if untyped_stream_error(&data_json) => "error",
            other => other.unwrap_or_default(),
        };
        if self.strip_backend_events && is_backend_private_event(event_type) {
            return Vec::new();
        }

        // 与非流式共用助手前缀规则。原生 Responses 可能只带模型别名；
        // 已由其它适配器转换的流仅在请求明确为 DeepSeek 时再次检查。
        if normalize && (!self.phase_only || self.inline_reasoning.is_some())
            && let Some(frames) = self.inline_reasoning.get_or_insert_with(Box::default)
                .handle(event_str, event_type, &data_json)
        {
            return self.normalized_frames(frames);
        }

        // 缺 phase 的助手消息先暂存，到能判断阶段的事件时再补标记写出（issue #2659）。
        let mut released = Vec::new();
        let mut rewritten_event: Option<Vec<u8>> = None;
        if let Some(fill) = self.phase_fill.as_mut() {
            let (bytes, held) = fill.observe(event_str, event_type, &data_json);
            if held {
                return bytes;
            }
            released = bytes;
            if event_type == "response.completed" {
                rewritten_event = patch_completed_standalone_directive_phases(event_str, &data_json);
            }
        }
        let current_bytes = rewritten_event.as_deref().unwrap_or(event_bytes);
        let current_str = rewritten_event
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .unwrap_or(event_str);
        if self.phase_only {
            released.extend_from_slice(current_bytes);
            return released;
        }
        let processed =
            self.process_parsed_event(current_bytes, current_str, event_type, &data_json);
        if released.is_empty() {
            return processed;
        }
        released.extend(processed);
        released
    }

    fn process_parsed_event(
        &mut self,
        event_bytes: &[u8],
        event_str: &str,
        event_type: &str,
        data_json: &Value,
    ) -> Vec<u8> {
        self.observe_event_type(event_type);
        if event_type == "response.completed" {
            self.final_response_usage = crate::request_log::final_response_usage(data_json);
        }
        if matches!(event_type, "response.completed" | "response.failed" | "response.incomplete") {
            if let Some(usage) = crate::request_log::usage_from_response_json(data_json) {
                self.usage = Some(usage);
            }
        }
        if matches!(event_type, "response.failed" | "response.incomplete" | "error") {
            let (code, message) = stream_failure_payload(event_str);
            let detail = stream_failure_detail(code.as_deref(), message.as_deref());
            if !detail.is_empty() && self.failure_detail.is_none() {
                self.failure_detail = Some(detail);
            }
            if stream_failure_is_overload(code.as_deref(), message.as_deref())
                && let Some(normalized) = normalized_overload_failure_event(data_json)
            {
                return normalized.into_bytes();
            }
            if event_type == "error" && code.is_some() && untyped_stream_error(data_json) {
                // CLI 不识别没有 type 的错误；明确交付失败原因，避免当成网络断流而重放。
                let source = &data_json["error"];
                let mut error = json!({ "message": message.as_deref().unwrap_or("上游请求失败") });
                if let Some(code) = code { error["code"] = json!(code); }
                if let Some(kind) = source["type"].as_str() { error["type"] = json!(kind); }
                let event = json!({"type": "response.failed", "response": {
                    "id": data_json.pointer("/response/id").and_then(Value::as_str).unwrap_or_default(),
                    "status": "failed", "error": error,
                }});
                return format!("event: response.failed\ndata: {event}\n\n").into_bytes();
            }
            // 裸 `error` 事件 Codex 不认作终态：会把这一轮当成「stream closed
            // before response.completed」的网络断流自动重试。不可重试的策略拒绝
            // （cyber_policy 等）必须改写成 response.failed 让 Codex 明确终止。
            if event_type == "error"
                && let Some(normalized) = normalized_permanent_failure_event(data_json)
            {
                return normalized.into_bytes();
            }
        }

        if event_type != "response.output_item.done" {
            return event_bytes.to_vec();
        }

        let mut modified = data_json.clone();
        if !transform_apply_patch_item(&mut modified, self.apply_patch_declared_as_function) {
            return event_bytes.to_vec();
        }

        let new_data = match serde_json::to_string(&modified) {
            Ok(s) => s,
            Err(_) => return event_bytes.to_vec(),
        };
        replace_sse_data_line(event_str, &new_data).into_bytes()
    }
}
/// 超大事件优先用具体的 event 名。通用 message 信封和只有 data 时，不能把 item、工具结果或
/// 图片元数据中的嵌套 type 当作流终态，否则可能截断后续事件。
fn sse_event_type_from_prefix(prefix: &[u8]) -> String {
    let limit = prefix.len().min(NATIVE_SSE_DIAGNOSTIC_PREFIX_LIMIT);
    let head = String::from_utf8_lossy(&prefix[..limit]);
    if let Some(name) = head
        .lines()
        .find_map(|line| strip_sse_field(line, "event"))
        .map(str::trim)
        .filter(|name| !name.is_empty() && *name != "message")
    {
        return name.to_string();
    }
    extract_sse_data(&head)
        .and_then(|data| sse_data_type_from_prefix(&data))
        .unwrap_or_default()
}

fn extract_sse_data(event_str: &str) -> Option<String> {
    let mut parts = Vec::new();
    for line in event_str.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            parts.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn transform_apply_patch_item(json: &mut Value, declared_as_function: bool) -> bool {
    let item = match json.get_mut("item") {
        Some(i) => i,
        None => {
            return false;
        }
    };
    
    let item_type = item.get("type").and_then(|v| v.as_str());
    
    // apply_patch 可能是 function_call 或 custom_tool_call 类型
    if item_type != Some("function_call") && item_type != Some("custom_tool_call") {
        return false;
    }
    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
    // 只认精确的 `apply_patch`：子串匹配会命中 `mcp__gh__apply_patch_to_pr` 这类
    // MCP 工具，把它们的 JSON 参数改成非 JSON 文本，工具调用直接报废。
    if name != "apply_patch" || !chat_function_namespace(item).is_empty() {
        return false;
    }
    // function 形态的 apply_patch 要求 arguments 是 `{"input": ...}` JSON，原样保留。
    if declared_as_function && item_type == Some("function_call") {
        return false;
    }
    
    // 检查 arguments 和 input 字段（apply_patch 使用 input 而不是 arguments）
    let (field_name, arguments) = if let Some(a) = item.get("arguments").and_then(|v| v.as_str()) {
        ("arguments", a.to_string())
    } else if let Some(i) = item.get("input").and_then(|v| v.as_str()) {
        ("input", i.to_string())
    } else {
        return false;
    };
    
    if arguments.starts_with("*** Begin Patch") || arguments.starts_with("*** begin_patch") {
        return false;
    }
    
    let unwrapped = unwrap_apply_patch_arguments(&arguments);
    
    if unwrapped == arguments {
        return false;
    }
    
    if let Some(field) = item.get_mut(field_name) {
        *field = Value::String(unwrapped);
        true
    } else {
        false
    }
}

fn unwrap_apply_patch_arguments(args: &str) -> String {
    let mut current = args.to_string();
    for _ in 0..10 {
        if current.starts_with("*** Begin Patch") || current.starts_with("*** begin_patch") {
            break;
        }
        match serde_json::from_str::<Value>(&current) {
            Ok(value) => {
                if let Some(obj) = value.as_object() {
                    let mut found = false;
                    for key in &["input", "data", "raw_patch", "patch", "text", "content"] {
                        if let Some(val) = obj.get(*key) {
                            if let Some(s) = val.as_str() {
                                current = s.to_string();
                                found = true;
                                break;
                            }
                        }
                    }
                    if found {
                        continue;
                    }
                    let mut patch_found = false;
                    for (_, val) in obj {
                        if let Some(s) = val.as_str() {
                            if s.contains("*** Begin Patch") || s.contains("*** begin_patch") {
                                current = s.to_string();
                                patch_found = true;
                                break;
                            }
                        }
                    }
                    if patch_found {
                        continue;
                    }
                    break;
                } else if let Some(s) = value.as_str() {
                    current = s.to_string();
                } else {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    current
}

#[cfg(test)]
mod responses_sse_transformer_tests {
    use super::*;

    fn sse(data: Value) -> String {
        format!("event: {}\ndata: {}\n\n", data["type"].as_str().unwrap(), data)
    }

    fn message_done(phase: Option<&str>) -> String {
        let mut item = json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": "好的", "annotations": [] }]
        });
        if let Some(phase) = phase {
            item["phase"] = json!(phase);
        }
        sse(json!({ "type": "response.output_item.done", "output_index": 0, "item": item }))
    }

    /// 解析输出里每个 output_item.done 消息的 phase（按出现顺序）。
    fn message_phases(out: &[u8]) -> Vec<Option<String>> {
        String::from_utf8_lossy(out)
            .split("\n\n")
            .filter_map(|event| extract_sse_data(event))
            .filter_map(|data| serde_json::from_str::<Value>(&data).ok())
            .filter(|data| {
                data["type"] == "response.output_item.done" && data["item"]["type"] == "message"
            })
            .map(|data| data["item"]["phase"].as_str().map(str::to_string))
            .collect()
    }

    /// #2761：exec 兼容链路的输出不经过完整转换器，接在后面的「只补阶段」模式照样补
    /// final_answer / commentary；失败事件原样放行，成败仍由 exec 转换器自己判定。
    #[test]
    fn phase_fill_only_marks_messages_and_passes_everything_else_through() {
        let completed = sse(json!({ "type": "response.completed", "response": {} }));
        let mut t = ResponsesSseTransformer::phase_fill_only();
        let mut out = t.push_bytes(message_done(None).as_bytes());
        out.extend(t.push_bytes(completed.as_bytes()));
        assert_eq!(message_phases(&out), vec![Some("final_answer".to_string())]);

        let call = sse(json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": { "type": "custom_tool_call", "name": "apply_patch", "call_id": "c1", "input": "{\"input\":\"x\"}" }
        }));
        let mut t = ResponsesSseTransformer::phase_fill_only();
        let mut out = t.push_bytes(message_done(None).as_bytes());
        out.extend(t.push_bytes(call.as_bytes()));
        out.extend(t.push_bytes(completed.as_bytes()));
        assert_eq!(message_phases(&out), vec![Some("commentary".to_string())]);
        assert!(
            String::from_utf8_lossy(&out).contains(&call),
            "工具调用原样放行，不做 apply_patch 解包"
        );

        let failed = sse(json!({ "type": "response.failed", "response": { "error": { "code": "x" } } }));
        let mut t = ResponsesSseTransformer::phase_fill_only();
        let mut out = t.push_bytes(failed.as_bytes());
        out.extend(t.push_bytes(completed.as_bytes()));
        assert_eq!(String::from_utf8(out).unwrap(), format!("{failed}{completed}"));
        assert!(!t.has_failed());
    }

    #[test]
    fn phaseless_message_without_tool_call_becomes_final_answer() {
        let mut t = ResponsesSseTransformer::for_request(None).filling_message_phase(true);
        // 消息先暂存，等到 response.completed 才能判断它是最终回答。
        assert!(t.push_bytes(message_done(None).as_bytes()).is_empty());
        let completed = sse(json!({ "type": "response.completed", "response": {} }));
        let out = t.push_bytes(completed.as_bytes());
        assert_eq!(message_phases(&out), vec![Some("final_answer".to_string())]);
        let text = String::from_utf8(out).unwrap();
        assert!(text.ends_with(&completed), "消息必须先于 completed 写出: {text}");
        assert!(t.finish().is_none());
    }

    #[test]
    fn standalone_browser_complete_directive_becomes_commentary() {
        // Codex 桌面端只在 commentary 消息里消费 `::browser-complete{…}`（issue #3244）。
        let directive = sse(json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{
                    "type": "output_text",
                    "text": "::browser-complete{title=\"Blocked GitHub banner upload\"}\n",
                    "annotations": []
                }]
            }
        }));
        let completed = sse(json!({ "type": "response.completed", "response": {} }));
        let mut t = ResponsesSseTransformer::for_request(None).filling_message_phase(true);
        assert!(t.push_bytes(directive.as_bytes()).is_empty());
        let out = t.push_bytes(completed.as_bytes());
        assert_eq!(message_phases(&out), vec![Some("commentary".to_string())]);

        assert_eq!(filled_message_phase("::browser-complete{title=\"x\"}", false), "commentary");
        // issue #3609：前导换行/空格、嵌套引号和通用独立 ::name{...} UI 指令也必须归为 commentary，
        // 永远不能漏成 final_answer。
        assert_eq!(
            filled_message_phase("\n  ::browser-complete{title=\"Rendered UI review boards\"}\n", false),
            "commentary"
        );
        assert_eq!(
            filled_message_phase("::browser-complete{title=\"Staged {review} \\\"comment\\\"\"}", false),
            "commentary"
        );
        assert_eq!(
            filled_message_phase("::file-preview{path=\"src/main.rs\"}", false),
            "commentary"
        );
        // 指令后面还有正文、两条拼接、或只是正文里提到它：仍是最终回答。
        assert_eq!(
            filled_message_phase("::browser-complete{title=\"x\"}\n已完成上传。", false),
            "final_answer"
        );
        assert_eq!(
            filled_message_phase("::browser-complete{title=\"x\"} 已完成", false),
            "final_answer"
        );
        assert_eq!(
            filled_message_phase("::a{x=\"1\"} ::b{y=\"2\"}", false),
            "final_answer"
        );
        assert_eq!(filled_message_phase("见 ::browser-complete{title=\"x\"}", false), "final_answer");
        assert_eq!(filled_message_phase("好的", false), "final_answer");
        assert_eq!(filled_message_phase("好的", true), "commentary");
    }

    #[test]
    fn standalone_ui_directive_never_leaks_as_final_answer_in_edge_cases() {
        // 1) 前导换行 + `content` 使用 `type: "text"`
        let directive_leading_ws = sse(json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "msg_ws",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{
                    "type": "text",
                    "text": "\n::browser-complete{title=\"Rendered UI review boards\"}"
                }]
            }
        }));
        let completed = sse(json!({ "type": "response.completed", "response": {} }));
        let mut t = ResponsesSseTransformer::for_request(None).filling_message_phase(true);
        assert!(t.push_bytes(directive_leading_ws.as_bytes()).is_empty());
        let out = t.push_bytes(completed.as_bytes());
        assert_eq!(message_phases(&out), vec![Some("commentary".to_string())]);

        // 2) `output_item.done` 的 `content` 为空，文本只通过 `output_text.delta` 下发
        let delta = sse(json!({
            "type": "response.output_text.delta",
            "delta": "::browser-complete{title=\"Staged regression comment\"}"
        }));
        let empty_content_done = sse(json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "msg_empty",
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": []
            }
        }));
        let mut t = ResponsesSseTransformer::for_request(None).filling_message_phase(true);
        let _ = t.push_bytes(delta.as_bytes());
        assert!(t.push_bytes(empty_content_done.as_bytes()).is_empty());
        let out = t.push_bytes(completed.as_bytes());
        assert_eq!(message_phases(&out), vec![Some("commentary".to_string())]);

        // 3) 上游把独立 UI 指令误标成 `phase: "final_answer"`（含 `response.completed.response.output`）
        let mislabeled_item = json!({
            "id": "msg_bad",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "phase": "final_answer",
            "content": [{
                "type": "output_text",
                "text": "::browser-complete{title=\"Rendered UI review boards\"}"
            }]
        });
        let mislabeled_done = sse(json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": mislabeled_item
        }));
        let mislabeled_completed = sse(json!({
            "type": "response.completed",
            "response": { "output": [mislabeled_item] }
        }));
        let mut t = ResponsesSseTransformer::for_request(None).filling_message_phase(true);
        let mut out = t.push_bytes(mislabeled_done.as_bytes());
        out.extend(t.push_bytes(mislabeled_completed.as_bytes()));
        assert_eq!(message_phases(&out), vec![Some("commentary".to_string())]);
        let out_str = String::from_utf8(out).unwrap();
        assert!(
            !out_str.contains("\"final_answer\""),
            "独立 UI 指令在 output_item.done 和 response.completed 中都不能保持 final_answer: {out_str}"
        );
    }

    #[test]
    fn phaseless_message_before_tool_call_becomes_commentary() {
        let mut t = ResponsesSseTransformer::for_request(None).filling_message_phase(true);
        assert!(t.push_bytes(message_done(None).as_bytes()).is_empty());
        let added = sse(json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": { "type": "function_call", "name": "shell", "call_id": "c1", "arguments": "" }
        }));
        let out = t.push_bytes(added.as_bytes());
        assert_eq!(message_phases(&out), vec![Some("commentary".to_string())]);
        assert!(String::from_utf8(out).unwrap().ends_with(&added));
    }

    #[test]
    fn message_after_tool_call_in_same_response_stays_commentary() {
        let mut t = ResponsesSseTransformer::for_request(None).filling_message_phase(true);
        let call = sse(json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": { "type": "function_call", "name": "shell", "call_id": "c1", "arguments": "{}" }
        }));
        t.push_bytes(call.as_bytes());
        assert!(t.push_bytes(message_done(None).as_bytes()).is_empty());
        let out = t.push_bytes(sse(json!({ "type": "response.completed" })).as_bytes());
        assert_eq!(message_phases(&out), vec![Some("commentary".to_string())]);
    }

    #[test]
    fn upstream_phase_is_forwarded_untouched_without_delay() {
        let mut t = ResponsesSseTransformer::for_request(None).filling_message_phase(true);
        let event = message_done(Some("commentary"));
        assert_eq!(t.push_bytes(event.as_bytes()), event.as_bytes());
    }

    #[test]
    fn phase_fill_is_off_unless_enabled() {
        // 设置里没打开时原样转发：不暂存、不补 phase。
        let mut t = ResponsesSseTransformer::for_request(None);
        let out = t.push_bytes(message_done(None).as_bytes());
        assert_eq!(message_phases(&out), vec![None]);
    }

    #[test]
    fn phase_fill_is_skipped_for_foreign_clients() {
        let mut t = ResponsesSseTransformer::for_request(None)
            .filling_message_phase(true)
            .stripping_backend_events(true);
        let event = message_done(None);
        assert_eq!(t.push_bytes(event.as_bytes()), event.as_bytes());
    }

    #[test]
    fn pending_message_is_released_unchanged_on_failure_or_eof() {
        let mut t = ResponsesSseTransformer::for_request(None).filling_message_phase(true);
        let event = message_done(None);
        t.push_bytes(event.as_bytes());
        let failed = sse(json!({ "type": "response.failed", "response": {} }));
        let out = String::from_utf8(t.push_bytes(failed.as_bytes())).unwrap();
        assert!(out.starts_with(&event), "{out}");
        assert!(t.finish().is_some());

        let mut t = ResponsesSseTransformer::for_request(None).filling_message_phase(true);
        t.push_bytes(event.as_bytes());
        assert_eq!(t.flush_pending(), event.as_bytes());
        assert!(t.flush_pending().is_empty());
    }

    #[test]
    fn test_context_compaction_event() {
        // 模拟上下文压缩时的事件
        let compaction_event = r#"event: response.compaction.delta
data: {"type":"response.compaction.delta","delta":"..."}

"#;
        let mut transformer = ResponsesSseTransformer::default();
        let result = transformer.push_bytes(compaction_event.as_bytes());
        assert_eq!(result, compaction_event.as_bytes());
    }

    #[test]
    fn backend_private_events_are_stripped_only_for_foreign_clients() {
        let stream = "event: codex.rate_limits\ndata: {\"type\":\"codex.rate_limits\"}\n\n\
event: response.metadata\ndata: {\"type\":\"response.metadata\"}\n\n\
event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n";
        // Codex 自己认得这些事件：默认原样转发。
        let mut codex = ResponsesSseTransformer::default();
        assert_eq!(codex.push_bytes(stream.as_bytes()), stream.as_bytes());

        let mut foreign = ResponsesSseTransformer::default().stripping_backend_events(true);
        let out = String::from_utf8(foreign.push_bytes(stream.as_bytes())).unwrap();
        assert!(!out.contains("codex.rate_limits"), "{out}");
        assert!(!out.contains("response.metadata"), "{out}");
        assert!(out.contains("response.output_text.delta"), "{out}");
    }

    #[test]
    fn test_non_apply_patch_tool_call() {
        let event = r#"event: response.output_item.done
data: {"type":"response.output_item.done","item":{"type":"function_call","name":"web_search","arguments":"{\"query\":\"test\"}"}}

"#;
        let mut transformer = ResponsesSseTransformer::default();
        let result = transformer.push_bytes(event.as_bytes());
        assert_eq!(result, event.as_bytes());
    }

    #[test]
    fn test_malformed_json() {
        let event = r#"event: response.output_item.done
data: {"type":"response.output_item.done","item":{"type":"function_call","name":"apply_patch"

"#;
        let mut transformer = ResponsesSseTransformer::default();
        let result = transformer.push_bytes(event.as_bytes());
        assert_eq!(result, event.as_bytes());
    }

    #[test]
    fn test_raw_text_passthrough() {
        let input = "*** Begin Patch\n*** Add File: test.txt\n+hello\n*** End Patch";
        assert_eq!(unwrap_apply_patch_arguments(input), input);
    }

    #[test]
    fn test_json_input_wrapper() {
        let inner = "*** Begin Patch\n*** Add File: test.txt\n+hello\n*** End Patch";
        let wrapped = serde_json::to_string(&serde_json::json!({"input": inner})).unwrap();
        assert_eq!(unwrap_apply_patch_arguments(&wrapped), inner);
    }

    #[test]
    fn test_json_data_wrapper() {
        let inner = "*** Begin Patch\n+line1\n*** End Patch";
        let wrapped = serde_json::to_string(&serde_json::json!({"data": inner})).unwrap();
        assert_eq!(unwrap_apply_patch_arguments(&wrapped), inner);
    }

    #[test]
    fn test_double_nested_json() {
        let inner = "*** Begin Patch\n+ok\n*** End Patch";
        let level1 = serde_json::to_string(&serde_json::json!({"data": inner})).unwrap();
        let level2 = serde_json::to_string(&serde_json::json!({"input": level1})).unwrap();
        assert_eq!(unwrap_apply_patch_arguments(&level2), inner);
    }

    #[test]
    fn test_json_string_double_serialization() {
        let inner = "*** Begin Patch\n+test\n*** End Patch";
        let wrapped = serde_json::to_string(&serde_json::json!(inner)).unwrap();
        assert_eq!(unwrap_apply_patch_arguments(&wrapped), inner);
    }

    #[test]
    fn test_unknown_field_with_patch_marker() {
        let inner = "*** Begin Patch\n+x\n*** End Patch";
        let wrapped =
            serde_json::to_string(&serde_json::json!({"custom_field": inner})).unwrap();
        assert_eq!(unwrap_apply_patch_arguments(&wrapped), inner);
    }

    #[test]
    fn test_non_patch_json_passthrough() {
        let input = r#"{"name":"other","value":42}"#;
        assert_eq!(unwrap_apply_patch_arguments(input), input);
    }

    #[test]
    fn test_non_apply_patch_event_passthrough() {
        let mut t = ResponsesSseTransformer::default();
        let event = b"data:{\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n";
        let result = t.push_bytes(event);
        assert_eq!(result, event.to_vec());
    }

    #[test]
    fn test_apply_patch_done_unwrapped() {
        let mut t = ResponsesSseTransformer::default();
        let event = b"data:{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"name\":\"apply_patch\",\"arguments\":\"{\\\"input\\\":\\\"*** Begin Patch\\\\n+hello\\\\n*** End Patch\\\"}\"}}\n\n";
        let result = t.push_bytes(event);
        let s = String::from_utf8_lossy(&result);
        assert!(s.contains("*** Begin Patch"), "got: {}", s);
        assert!(!s.contains("\\\"input\\\""), "wrapper still present: {}", s);
    }

    #[test]
    fn test_correct_format_not_modified() {
        let mut t = ResponsesSseTransformer::default();
        let event = b"data:{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"name\":\"apply_patch\",\"arguments\":\"*** Begin Patch\\n+hello\\n*** End Patch\"}}\n\n";
        let result = t.push_bytes(event);
        assert_eq!(result, event.to_vec());
    }

    #[test]
    fn test_incomplete_event_buffered() {
        let mut t = ResponsesSseTransformer::default();
        let result = t.push_bytes(b"data:{\"type\":\"response.output_text.delta\"");
        assert!(result.is_empty());
        let result = t.push_bytes(b"}\n\n");
        assert!(!result.is_empty());
    }

    #[test]
    fn test_crlf_events() {
        let mut t = ResponsesSseTransformer::default();
        let event = b"data:{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"name\":\"apply_patch\",\"arguments\":\"{\\\"data\\\":\\\"*** Begin Patch\\\\n+ok\\\\n*** End Patch\\\"}\"}}\r\n\r\n";
        let result = t.push_bytes(event);
        let s = String::from_utf8_lossy(&result);
        assert!(s.contains("*** Begin Patch"), "got: {}", s);
    }

    #[test]
    fn test_completed_detection() {
        let mut t = ResponsesSseTransformer::default();
        t.push_bytes(b"data:{\"type\":\"response.completed\"}\n\n");
        assert!(t.finish().is_none());
    }

    #[test]
    fn test_failed_detection() {
        let mut t = ResponsesSseTransformer::default();
        t.push_bytes(b"data:{\"type\":\"response.failed\",\"error\":{\"message\":\"x\"}}\n\n");
        assert!(t.finish().is_some());
    }

    #[test]
    fn test_terminal_failure_stops_forwarding_until_eof() {
        let mut t = ResponsesSseTransformer::default();
        let failure = b"data:{\"type\":\"response.failed\"}\n\n";
        assert_eq!(t.push_bytes(failure), failure.to_vec());
        assert!(t.has_failed());
        assert!(t.push_bytes(b"data:{\"type\":\"response.completed\"}\n\n").is_empty());
        assert!(t.finish().is_some());
    }

    #[test]
    fn test_multiple_events_in_chunk() {
        let mut t = ResponsesSseTransformer::default();
        let events = b"data:{\"type\":\"response.output_text.delta\",\"delta\":\"a\"}\n\ndata:{\"type\":\"response.output_text.delta\",\"delta\":\"b\"}\n\n";
        let result = t.push_bytes(events);
        assert_eq!(result, events.to_vec());
    }

    #[test]
    fn test_event_line_preserved() {
        let mut t = ResponsesSseTransformer::default();
        let event = b"event: msg\ndata:{\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n";
        let result = t.push_bytes(event);
        let s = String::from_utf8_lossy(&result);
        assert!(s.contains("event: msg"), "event line lost: {}", s);
    }

    #[test]
    fn test_replace_sse_data_crlf() {
        let original = "data:{\"old\":true}\r\n\r\n";
        let result = replace_sse_data_line(original, "{\"new\":true}");
        assert!(result.contains("data:{\"new\":true}"));
        assert!(result.ends_with("\r\n\r\n"), "CRLF not preserved: {:?}", result);
    }

    #[test]
    fn test_replace_sse_data_lf() {
        let original = "data:{\"old\":true}\n\n";
        let result = replace_sse_data_line(original, "{\"new\":true}");
        assert!(result.contains("data:{\"new\":true}"));
        assert!(result.ends_with("\n\n"), "LF not preserved: {:?}", result);
    }

    #[test]
    fn test_replace_preserves_event_line() {
        let original = "event: test\ndata:{\"old\":1}\n\n";
        let result = replace_sse_data_line(original, "{\"new\":2}");
        assert!(result.starts_with("event: test\n"), "event line lost: {:?}", result);
        assert!(result.contains("data:{\"new\":2}"));
    }

    #[test]
    fn mixed_sse_line_endings_keep_real_completion_across_chunks() {
        let mut transformer = ResponsesSseTransformer::default();
        let completed = b"data: {\"type\":\"response.completed\"}\n\r\n";
        let mut out = Vec::new();
        for byte in completed.chunks(1) {
            out.extend(transformer.push_bytes(byte));
        }
        assert_eq!(out, completed.as_slice());
        assert!(transformer.finish().is_none());

        let mut chat = super::ChatSseToResponsesConverter::default();
        let delta = b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\r\n";
        chat.push_bytes(delta);
        assert!(!chat.has_terminal_event(), "仅有增量不能判成功");
        let stop = b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\r\n";
        for byte in stop.chunks(1) {
            chat.push_bytes(byte);
        }
        assert!(chat.has_terminal_event());
        assert!(String::from_utf8(chat.finish()).unwrap().contains("response.completed"));
    }

    #[test]
    fn test_fragmented_byte_by_byte() {
        let mut t = ResponsesSseTransformer::default();
        let full = b"data:{\"type\":\"response.completed\"}\n\n";
        for b in full {
            t.push_bytes(&[*b]);
        }
        assert!(t.finish().is_none());
    }

    #[test]
    fn test_event_name_fallback_completed() {
        // data JSON 没有 type 字段，但 SSE event: 字段包含 response.completed
        let mut t = ResponsesSseTransformer::default();
        let event = b"event: response.completed\ndata:{\"response\":{}}\n\n";
        t.push_bytes(event);
        assert!(t.finish().is_none(), "should detect completed via event: fallback");
    }

    #[test]
    fn test_event_name_fallback_failed() {
        let mut t = ResponsesSseTransformer::default();
        let event = b"event: response.failed\ndata:{\"error\":{\"message\":\"x\"}}\n\n";
        t.push_bytes(event);
        assert!(t.finish().is_some(), "should detect failed via event: fallback");
    }

    #[test]
    fn completed_event_usage_is_captured_for_request_log() {
        let mut t = ResponsesSseTransformer::default();
        let event = b"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":123,\"output_tokens\":45,\"input_tokens_details\":{\"cached_tokens\":100},\"output_tokens_details\":{\"reasoning_tokens\":9}}}}\n\n";
        t.push_bytes(event);
        let usage = t.take_usage().expect("completed 事件应捕获 usage");
        assert_eq!(usage.input_tokens, 123);
        assert_eq!(usage.output_tokens, 45);
        assert_eq!(usage.cached_tokens, 100);
        assert_eq!(usage.reasoning_tokens, 9);
        assert!(t.take_usage().is_none(), "usage 只取一次");
        assert!(t.finish().is_none());
    }

    #[test]
    fn final_response_stream_evidence_requires_complete_terminal_payload() {
        let completed = b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":3,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n";
        let mut final_stream = ResponsesSseTransformer::default();
        for chunk in completed.chunks(7) {
            final_stream.push_bytes(chunk);
        }
        assert_eq!(
            final_stream.final_response_usage().unwrap().usage.input_tokens,
            12
        );
        assert!(final_stream.finish().is_none());

        for suffix in [
            &b"data: {\"type\":\"response.incomplete\"}\n\n"[..],
            &b"data: {\"type\":\"response.failed\"}\n\n"[..],
            &b"data: {\"type\":\"error\"}\n\n"[..],
            &b"data: {\"type\":\"response.completed\"}\n\n"[..],
            &b"event: response.failed\ndata: {\n\n"[..],
            &b"event: response.completed\ndata: {\n\n"[..],
            &b"data: {"[..],
        ] {
            let mut invalid = ResponsesSseTransformer::default();
            invalid.push_bytes(completed);
            invalid.push_bytes(suffix);
            assert!(invalid.final_response_usage().is_none(), "{suffix:?}");
        }
        let mut done = ResponsesSseTransformer::default();
        done.push_bytes(completed);
        done.push_bytes(b"data: [DONE]\n\n");
        assert_eq!(done.final_response_usage().unwrap().usage.input_tokens, 12);
        for body in [
            &completed[..completed.len() - 2],
            &b"data: [DONE]\n\n"[..],
            &b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":3}}}\n\n"[..],
        ] {
            let mut invalid = ResponsesSseTransformer::default();
            invalid.push_bytes(body);
            assert!(invalid.final_response_usage().is_none());
        }
        let mut oversized = ResponsesSseTransformer::default();
        oversized.push_bytes(completed);
        oversized.push_bytes(&oversized_event("response.completed", "fixture"));
        assert!(
            oversized.final_response_usage().is_none(),
            "oversized terminal cannot reuse earlier usage"
        );

        let mut discarded_attempt = ResponsesSseTransformer::default();
        discarded_attempt.push_bytes(b"data: {\"type\":\"response.failed\",\"response\":{\"usage\":{\"input_tokens\":999,\"output_tokens\":999}}}\n\n");
        assert!(discarded_attempt.final_response_usage().is_none());
        let mut returned_attempt = ResponsesSseTransformer::default();
        returned_attempt.push_bytes(completed);
        assert_eq!(
            returned_attempt
                .final_response_usage()
                .unwrap()
                .usage
                .input_tokens,
            12
        );
    }

    #[test]
    fn error_event_failure_detail_is_kept_out_of_client_facing_reason() {
        let mut t = ResponsesSseTransformer::default();
        t.push_bytes(b"event: error\ndata:{\"type\":\"error\",\"error\":{\"code\":\"server_error\",\"message\":\"upstream exploded\"}}\n\n");
        let detail = t.take_failure_detail().expect("error event detail");
        assert!(detail.contains("server_error"), "{detail}");
        assert!(detail.contains("upstream exploded"), "{detail}");
        let failure = t.finish().expect("error event must fail");
        assert_eq!(failure, "原生 Responses 上游返回 error 事件");
    }

    #[test]
    fn test_event_name_data_type_takes_priority() {
        // data JSON 的 type 应优先于 SSE event: 字段
        let mut t = ResponsesSseTransformer::default();
        let event = b"event: something_else\ndata:{\"type\":\"response.completed\"}\n\n";
        t.push_bytes(event);
        assert!(t.finish().is_none(), "data type should take priority");
    }

    /// 构造一个超过缓冲上限的事件（模拟高分辨率生图的 base64）。
    fn oversized_event(event_type: &str, secret: &str) -> Vec<u8> {
        let mut event = format!("event: {event_type}\ndata:{{\"type\":\"{event_type}\",\"note\":\"{secret}\",\"image\":\"").into_bytes();
        event.extend_from_slice(&vec![b'A'; RESPONSES_SSE_MAX_EVENT_BYTES + 1024]);
        event.extend_from_slice(b"\"}\n\n");
        event
    }

    #[test]
    fn apply_patch_unwrap_skips_mcp_tools_and_function_declared_apply_patch() {
        let wrapped = |kind: &str, name: &str| {
            format!("data:{{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"type\":\"{kind}\",\"name\":\"{name}\",\"arguments\":\"{{\\\"input\\\":\\\"*** Begin Patch\\\\n+hi\\\\n*** End Patch\\\"}}\"}}}}\n\n")
        };
        // MCP 工具名里带 apply_patch 也不能被改写。
        let mcp = wrapped("function_call", "mcp__gh__apply_patch_to_pr");
        let mut t = ResponsesSseTransformer::for_request(None);
        assert_eq!(t.push_bytes(mcp.as_bytes()), mcp.as_bytes());
        let namespaced = wrapped("function_call", "apply_patch")
            .replace("\"name\":", "\"namespace\":\"mcp__demo\",\"name\":");
        let mut t = ResponsesSseTransformer::for_request(None);
        assert_eq!(t.push_bytes(namespaced.as_bytes()), namespaced.as_bytes());

        // 声明成 function 的 apply_patch：JSON 参数就是正确格式。
        let function_request = json!({"tools": [{"type": "function", "name": "apply_patch", "parameters": {}}]});
        let event = wrapped("function_call", "apply_patch");
        let mut t = ResponsesSseTransformer::for_request(Some(&function_request));
        assert_eq!(t.push_bytes(event.as_bytes()), event.as_bytes());

        // 声明成 custom（freeform）时照旧解包（PR #2483 的场景）。
        let custom_request = json!({"tools": [{"type": "custom", "name": "apply_patch"}]});
        let mut t = ResponsesSseTransformer::for_request(Some(&custom_request));
        let out = String::from_utf8(t.push_bytes(event.as_bytes())).unwrap();
        assert!(!out.contains("\\\"input\\\""), "{out}");
        assert!(out.contains("*** Begin Patch"), "{out}");
    }

    #[test]
    fn oversized_completed_event_is_forwarded_intact_and_completes_the_stream() {
        // 超大事件不能截断：过去 fail closed 会让客户端收不到 response.completed，
        // Codex 按断流重试，每次重新生图、重复计费。
        let mut t = ResponsesSseTransformer::default();
        let event = oversized_event("response.completed", "x");
        let mut out = Vec::new();
        for chunk in event.chunks(64 * 1024) {
            out.extend(t.push_bytes(chunk));
        }
        assert_eq!(out, event, "超大事件必须逐字节原样转发");
        assert!(!t.has_failed());
        assert!(t.finish().is_none(), "超大的 response.completed 仍要被识别为完成");
    }

    #[test]
    fn events_around_an_oversized_event_keep_their_order_and_transforms() {
        let mut t = ResponsesSseTransformer::default();
        let good = b"data:{\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n";
        let big = oversized_event("response.output_item.done", "img");
        let tool_event = b"data:{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"custom_tool_call\",\"name\":\"apply_patch\",\"input\":\"{\\\"input\\\":\\\"*** Begin Patch\\\\n+hello\\\\n*** End Patch\\\"}\"}}\n\n";
        let completed = b"data:{\"type\":\"response.completed\"}\n\n";
        let mut payload = good.to_vec();
        payload.extend_from_slice(&big);
        let mut out = t.push_bytes(&payload);
        out.extend(t.push_bytes(tool_event));
        out.extend(t.push_bytes(completed));
        assert!(out.starts_with(good), "超大事件之前的事件照常转发");
        assert_eq!(&out[good.len()..good.len() + big.len()], &big[..], "超大事件原样转发");
        let tail = String::from_utf8_lossy(&out[good.len() + big.len()..]).to_string();
        assert!(tail.contains("*** Begin Patch\\n+hello"), "超大事件之后的 apply_patch 事件仍被改写：{tail}");
        assert!(tail.ends_with("data:{\"type\":\"response.completed\"}\n\n"));
        assert!(t.finish().is_none());
    }

    #[test]
    fn large_sse_message_envelope_does_not_mask_explicit_terminal_type() {
        for terminal in ["response.completed", "response.failed"] {
            let mut event = format!("event: message\r\ndata: {{\"type\":\"{terminal}\",\"image\":\"").into_bytes();
            event.extend(std::iter::repeat_n(b'A', RESPONSES_SSE_MAX_EVENT_BYTES));
            event.extend_from_slice(b"\"}\r\n\r\n");
            let mut t = ResponsesSseTransformer::default();
            let mut forwarded = Vec::new();
            for chunk in event.chunks(8191) { forwarded.extend(t.push_bytes(chunk)); }
            assert_eq!(forwarded.len(), event.len());
            assert!(forwarded == event);
            assert_eq!(t.has_failed(), terminal == "response.failed");
            assert_eq!(t.finish().is_none(), terminal == "response.completed");
        }
    }

    #[test]
    fn oversized_failure_event_is_reported_without_leaking_payload() {
        let mut t = ResponsesSseTransformer::default();
        let event = oversized_event("response.failed", "secret-upstream-content");
        let out = t.push_bytes(&event);
        assert_eq!(out, event, "失败事件本身也要交给客户端");
        assert!(t.has_failed());
        let reason = t.finish().expect("超大的 response.failed 要报失败");
        assert!(reason.contains("response.failed"), "{reason}");
        assert!(!reason.contains("secret-upstream-content"), "{reason}");
    }

    #[test]
    fn oversized_nested_error_does_not_cut_off_the_following_terminal_event() {
        let mut stream = b"data: {\"item\":{\"type\":\"error\"},\"type\":\"response.output_item.done\",\"image\":\"".to_vec();
        stream.extend(std::iter::repeat_n(b'A', RESPONSES_SSE_MAX_EVENT_BYTES));
        stream.extend_from_slice(b"\"}\r\n\r\ndata: {\"type\":\"response.completed\"}\r\n\r\n");
        let mut t = ResponsesSseTransformer::default();
        let mut forwarded = Vec::new();
        for chunk in stream.chunks(8191) {
            forwarded.extend(t.push_bytes(chunk));
        }
        assert_eq!(forwarded.len(), stream.len());
        assert_eq!(forwarded, stream);
        assert!(t.finish().is_none());
    }

    #[test]
    fn oversized_event_with_late_type_reports_unknown_instead_of_nested_completion() {
        let mut t = ResponsesSseTransformer::default();
        t.push_bytes(b"data: {\"item\":{\"type\":\"response.completed\"},\"image\":\"");
        t.push_bytes(&vec![b'A'; RESPONSES_SSE_MAX_EVENT_BYTES]);
        t.push_bytes(b"\",\"type\":\"response.output_item.done\"}\n\n");
        assert_eq!(t.finish().as_deref(), Some(UNKNOWN_LARGE_EVENT_STATUS));
    }

    #[test]
    fn event_type_is_read_from_prefix_with_or_without_event_line() {
        assert_eq!(sse_event_type_from_prefix(b"event: response.completed\ndata:{\"type\":\"x\""), "response.completed");
        assert_eq!(sse_event_type_from_prefix(b"data: { \"type\" : \"error\", \"a\": 1"), "error");
        assert_eq!(sse_event_type_from_prefix(b"data:{\"image\":\"AAAA"), "");
        assert_eq!(
            sse_event_type_from_prefix(
                br#"data: {"response":{"output":[{"type":"message"}]},"type":"response.completed","image":"AAAA"#
            ),
            "response.completed"
        );
    }

    #[test]
    fn test_large_event_under_limit_is_forwarded() {
        // 远大于旧 observer 的 64 KiB 诊断前缀、但低于上限的合法事件，
        // 必须原字节转发且仍能识别终止类型，不能被误判为超限。
        let mut t = ResponsesSseTransformer::default();
        let padding = "x".repeat(512 * 1024);
        let event = format!(
            "data:{{\"type\":\"response.completed\",\"response\":{{\"output\":\"{}\"}}}}\n\n",
            padding
        );
        assert!(
            event.len() < RESPONSES_SSE_MAX_EVENT_BYTES,
            "fixture must stay under the limit"
        );
        let out = t.push_bytes(event.as_bytes());
        assert_eq!(
            out,
            event.as_bytes(),
            "large but legal event must be forwarded byte-for-byte"
        );
        assert!(!t.has_failed());
        assert!(
            t.finish().is_none(),
            "completed must still be detected inside a large event"
        );
    }

    #[test]
    fn test_failed_after_completed_reports_failure_without_leaking_payload() {
        // failure 优先于 completed，且失败原因不得回显上游 payload。
        let mut t = ResponsesSseTransformer::default();
        t.push_bytes(b"data:{\"type\":\"response.completed\"}\n\n");
        t.push_bytes(b"data:{\"type\":\"response.failed\",\"error\":{\"message\":\"private-upstream-detail\"}}\n\n");
        let reason = t.finish().expect("failure must win over completed");
        assert!(reason.contains("response.failed"), "unexpected reason: {}", reason);
        assert!(
            !reason.contains("private-upstream-detail"),
            "failure reason must not leak upstream payload: {}",
            reason
        );
    }

    fn parse_sse_events(raw: &[u8]) -> Vec<(Option<String>, Value)> {
        let text = String::from_utf8_lossy(raw);
        let mut events = Vec::new();
        for block in text.split("\n\n") {
            let trimmed = block.trim();
            if trimmed.is_empty() {
                continue;
            }
            let event_name = trimmed
                .lines()
                .find_map(|line| line.strip_prefix("event:"))
                .map(|s| s.trim().to_string());
            let Some(data) = extract_sse_data(trimmed) else {
                continue;
            };
            if let Ok(value) = serde_json::from_str::<Value>(&data) {
                events.push((event_name, value));
            }
        }
        events
    }

    #[test]
    fn responses_sse_converts_split_think_tag_message_before_tool_call_to_reasoning() {
        let sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ds_1\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"status\":\"in_progress\",\"role\":\"assistant\",\"content\":[]}}\n\n",
            "event: response.content_part.added\n",
            "data: {\"type\":\"response.content_part.added\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"\",\"annotations\":[]}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"delta\":\"<th\"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"delta\":\"ink>step 1 \"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"delta\":\"step 2</thi\"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"delta\":\"nk>\"}\n\n",
            "event: response.output_text.done\n",
            "data: {\"type\":\"response.output_text.done\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"text\":\"<think>step 1 step 2</think>\"}\n\n",
            "event: response.content_part.done\n",
            "data: {\"type\":\"response.content_part.done\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"<think>step 1 step 2</think>\",\"annotations\":[]}}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"<think>step 1 step 2</think>\",\"annotations\":[]}]}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"status\":\"in_progress\",\"call_id\":\"call_1\",\"name\":\"shell\",\"arguments\":\"\"}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"output_index\":1,\"delta\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"status\":\"completed\",\"call_id\":\"call_1\",\"name\":\"shell\",\"arguments\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ds_1\",\"status\":\"completed\",\"output\":[{\"id\":\"msg_1\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"<think>step 1 step 2</think>\",\"annotations\":[]}]},{\"id\":\"fc_1\",\"type\":\"function_call\",\"status\":\"completed\",\"call_id\":\"call_1\",\"name\":\"shell\",\"arguments\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}]}}\n\n"
        );
        let mut t = ResponsesSseTransformer::default().filling_message_phase(true);
        let mut out = t.push_bytes(sse.as_bytes());
        out.extend(t.flush_eof());
        assert!(t.finish().is_none());

        let out_str = String::from_utf8_lossy(&out);
        assert!(
            !out_str.contains("<think>") && !out_str.contains("</think>"),
            "output must not leak <think> tags: {out_str}"
        );
        let events = parse_sse_events(&out);
        let reasoning_done = events
            .iter()
            .find(|(_, v)| {
                v.get("type").and_then(Value::as_str) == Some("response.output_item.done")
                    && v.pointer("/item/type").and_then(Value::as_str) == Some("reasoning")
            })
            .expect("must emit reasoning output_item.done");
        assert_eq!(reasoning_done.1["output_index"], 0);
        assert_eq!(
            reasoning_done.1.pointer("/item/summary/0/text").and_then(Value::as_str),
            Some("step 1 step 2")
        );
        assert!(
            !events.iter().any(|(_, v)| {
                v.get("type").and_then(Value::as_str) == Some("response.output_item.done")
                    && v.pointer("/item/type").and_then(Value::as_str) == Some("message")
            }),
            "pure <think> message must not emit an empty assistant message item"
        );
        let fc_done = events
            .iter()
            .find(|(_, v)| {
                v.get("type").and_then(Value::as_str) == Some("response.output_item.done")
                    && v.pointer("/item/type").and_then(Value::as_str) == Some("function_call")
            })
            .expect("must preserve function_call item");
        assert_eq!(fc_done.1["output_index"], 1);
        assert_eq!(fc_done.1.pointer("/item/call_id").and_then(Value::as_str), Some("call_1"));

        let completed = events
            .iter()
            .find(|(_, v)| v.get("type").and_then(Value::as_str) == Some("response.completed"))
            .expect("must emit response.completed");
        let output_items = completed.1.pointer("/response/output").and_then(Value::as_array).unwrap();
        assert_eq!(output_items.len(), 2);
        assert_eq!(output_items[0]["type"], "reasoning");
        assert_eq!(output_items[0].pointer("/summary/0/text").and_then(Value::as_str), Some("step 1 step 2"));
        assert_eq!(output_items[1]["type"], "function_call");
    }

    #[test]
    fn responses_sse_handles_multiple_think_blocks_and_visible_text_with_index_shift() {
        let sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ds_2\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"msg_2\",\"type\":\"message\",\"status\":\"in_progress\",\"role\":\"assistant\",\"content\":[]}}\n\n",
            "event: response.content_part.added\n",
            "data: {\"type\":\"response.content_part.added\",\"item_id\":\"msg_2\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"\",\"annotations\":[]}}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_2\",\"output_index\":0,\"content_index\":0,\"delta\":\"<think>first</think>\\n<th\"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_2\",\"output_index\":0,\"content_index\":0,\"delta\":\"ink>second</think>\\nVisible reply\"}\n\n",
            "event: response.output_text.done\n",
            "data: {\"type\":\"response.output_text.done\",\"item_id\":\"msg_2\",\"output_index\":0,\"content_index\":0,\"text\":\"<think>first</think>\\n<think>second</think>\\nVisible reply\"}\n\n",
            "event: response.content_part.done\n",
            "data: {\"type\":\"response.content_part.done\",\"item_id\":\"msg_2\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"<think>first</think>\\n<think>second</think>\\nVisible reply\",\"annotations\":[]}}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_2\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"<think>first</think>\\n<think>second</think>\\nVisible reply\",\"annotations\":[]}]}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"fc_2\",\"type\":\"function_call\",\"status\":\"in_progress\",\"call_id\":\"call_2\",\"name\":\"shell\",\"arguments\":\"\"}}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"fc_2\",\"type\":\"function_call\",\"status\":\"completed\",\"call_id\":\"call_2\",\"name\":\"shell\",\"arguments\":\"{}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ds_2\",\"status\":\"completed\",\"output\":[{\"id\":\"msg_2\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"<think>first</think>\\n<think>second</think>\\nVisible reply\",\"annotations\":[]}]},{\"id\":\"fc_2\",\"type\":\"function_call\",\"status\":\"completed\",\"call_id\":\"call_2\",\"name\":\"shell\",\"arguments\":\"{}\"}]}}\n\n"
        );
        let mut t = ResponsesSseTransformer::default().filling_message_phase(true);
        let mut out = t.push_bytes(sse.as_bytes());
        out.extend(t.flush_eof());
        assert!(t.finish().is_none());

        let events = parse_sse_events(&out);
        let done_items: Vec<&Value> = events
            .iter()
            .filter(|(_, v)| v.get("type").and_then(Value::as_str) == Some("response.output_item.done"))
            .map(|(_, v)| v)
            .collect();
        assert_eq!(done_items.len(), 4, "expected 2 reasoning + 1 message + 1 function_call");
        assert_eq!(done_items[0]["output_index"], 0);
        assert_eq!(done_items[0].pointer("/item/type").and_then(Value::as_str), Some("reasoning"));
        assert_eq!(done_items[0].pointer("/item/summary/0/text").and_then(Value::as_str), Some("first"));
        assert_eq!(done_items[1]["output_index"], 1);
        assert_eq!(done_items[1].pointer("/item/type").and_then(Value::as_str), Some("reasoning"));
        assert_eq!(done_items[1].pointer("/item/summary/0/text").and_then(Value::as_str), Some("second"));
        assert_eq!(done_items[2]["output_index"], 2);
        assert_eq!(done_items[2].pointer("/item/type").and_then(Value::as_str), Some("message"));
        assert_eq!(done_items[2].pointer("/item/content/0/text").and_then(Value::as_str), Some("Visible reply"));
        assert_eq!(done_items[2].pointer("/item/phase").and_then(Value::as_str), Some("commentary"));
        assert_eq!(done_items[3]["output_index"], 3);
        assert_eq!(done_items[3].pointer("/item/type").and_then(Value::as_str), Some("function_call"));

        let completed = events
            .iter()
            .find(|(_, v)| v.get("type").and_then(Value::as_str) == Some("response.completed"))
            .expect("must emit response.completed");
        let output_items = completed.1.pointer("/response/output").and_then(Value::as_array).unwrap();
        assert_eq!(output_items.len(), 4);
        assert_eq!(output_items[0]["type"], "reasoning");
        assert_eq!(output_items[1]["type"], "reasoning");
        assert_eq!(output_items[2]["type"], "message");
        assert_eq!(output_items[2].pointer("/content/0/text").and_then(Value::as_str), Some("Visible reply"));
        assert_eq!(output_items[3]["type"], "function_call");
    }

    #[test]
    fn responses_sse_preserves_literal_think_tags_in_prose_and_code_examples() {
        let prose = "示例：在 XML 中写 `<think>demo</think>` 不会被误判。\n```xml\n<think>code</think>\n```";
        let sse = format!(
            concat!(
                "event: response.created\n",
                "data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_ds_3\",\"status\":\"in_progress\",\"output\":[]}}}}\n\n",
                "event: response.output_item.added\n",
                "data: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"id\":\"msg_3\",\"type\":\"message\",\"status\":\"in_progress\",\"role\":\"assistant\",\"content\":[]}}}}\n\n",
                "event: response.content_part.added\n",
                "data: {{\"type\":\"response.content_part.added\",\"item_id\":\"msg_3\",\"output_index\":0,\"content_index\":0,\"part\":{{\"type\":\"output_text\",\"text\":\"\",\"annotations\":[]}}}}\n\n",
                "event: response.output_text.delta\n",
                "data: {{\"type\":\"response.output_text.delta\",\"item_id\":\"msg_3\",\"output_index\":0,\"content_index\":0,\"delta\":{delta}}}\n\n",
                "event: response.output_text.done\n",
                "data: {{\"type\":\"response.output_text.done\",\"item_id\":\"msg_3\",\"output_index\":0,\"content_index\":0,\"text\":{delta}}}\n\n",
                "event: response.output_item.done\n",
                "data: {{\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{{\"id\":\"msg_3\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":{delta},\"annotations\":[]}}]}}}}\n\n",
                "event: response.completed\n",
                "data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"resp_ds_3\",\"status\":\"completed\",\"output\":[{{\"id\":\"msg_3\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":{delta},\"annotations\":[]}}]}}]}}}}\n\n"
            ),
            delta = serde_json::to_string(prose).unwrap(),
        );
        let mut t = ResponsesSseTransformer::default();
        let mut out = t.push_bytes(sse.as_bytes());
        out.extend(t.flush_eof());
        assert!(t.finish().is_none());

        let events = parse_sse_events(&out);
        assert!(
            !events.iter().any(|(_, v)| v.pointer("/item/type").and_then(Value::as_str) == Some("reasoning")),
            "prose containing <think> must not be converted to reasoning"
        );
        let msg_done = events
            .iter()
            .find(|(_, v)| {
                v.get("type").and_then(Value::as_str) == Some("response.output_item.done")
                    && v.pointer("/item/type").and_then(Value::as_str) == Some("message")
            })
            .expect("must keep assistant message");
        assert_eq!(msg_done.1.pointer("/item/content/0/text").and_then(Value::as_str), Some(prose));
    }

    #[test]
    fn responses_sse_handles_message_done_without_deltas_and_empty_think_blocks() {
        let sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ds_4\",\"status\":\"in_progress\",\"output\":[]}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"msg_4\",\"type\":\"message\",\"status\":\"in_progress\",\"role\":\"assistant\",\"content\":[]}}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_4\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"<think>  </think>\\n<think>real thought</think>\\nAnswer\",\"annotations\":[]}]}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ds_4\",\"status\":\"completed\",\"output\":[{\"id\":\"msg_4\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"<think>  </think>\\n<think>real thought</think>\\nAnswer\",\"annotations\":[]}]}]}}\n\n"
        );
        let mut t = ResponsesSseTransformer::default().filling_message_phase(true);
        let mut out = t.push_bytes(sse.as_bytes());
        out.extend(t.flush_eof());
        assert!(t.finish().is_none());

        let events = parse_sse_events(&out);
        let done_items: Vec<&Value> = events
            .iter()
            .filter(|(_, v)| v.get("type").and_then(Value::as_str) == Some("response.output_item.done"))
            .map(|(_, v)| v)
            .collect();
        assert_eq!(done_items.len(), 2, "empty <think> must be dropped without empty reasoning item");
        assert_eq!(done_items[0]["output_index"], 0);
        assert_eq!(done_items[0].pointer("/item/type").and_then(Value::as_str), Some("reasoning"));
        assert_eq!(done_items[0].pointer("/item/summary/0/text").and_then(Value::as_str), Some("real thought"));
        assert_eq!(done_items[1]["output_index"], 1);
        assert_eq!(done_items[1].pointer("/item/type").and_then(Value::as_str), Some("message"));
        assert_eq!(done_items[1].pointer("/item/content/0/text").and_then(Value::as_str), Some("Answer"));
        assert_eq!(done_items[1].pointer("/item/phase").and_then(Value::as_str), Some("final_answer"));
    }

    #[test]
    fn responses_json_normalizes_leading_think_blocks_and_preserves_prose() {
        let raw = serde_json::to_vec(&json!({
            "id": "resp_json_1",
            "status": "completed",
            "output": [
                {
                    "id": "msg_think_only",
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{ "type": "output_text", "text": "<think>draft 1</think>", "annotations": [] }]
                },
                {
                    "id": "fc_1",
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "shell",
                    "arguments": "{}"
                },
                {
                    "id": "msg_prose",
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{ "type": "output_text", "text": "Use `<think>x</think>` in examples.", "annotations": [] }]
                }
            ]
        }))
        .unwrap();
        let normalized = inline_reasoning::normalize_bytes(raw);
        let parsed: Value = serde_json::from_slice(&normalized).unwrap();
        let output = parsed["output"].as_array().unwrap();
        assert_eq!(output.len(), 3);
        assert_eq!(output[0]["type"], "reasoning");
        assert_eq!(output[0]["summary"][0]["text"], "draft 1");
        assert_eq!(output[1]["type"], "function_call");
        assert_eq!(output[2]["type"], "message");
        assert_eq!(output[2]["content"][0]["text"], "Use `<think>x</think>` in examples.");
    }
}

#[cfg(test)]
mod parallel_tool_call_pairing_tests {
    use super::*;

    /// #2185：同一轮并行两个带图片的 view_image 与一个 exec 之后，出站请求里每个
    /// 工具输出都必须仍能找到对应调用；exec 适配器只改写 exec 那一对。
    #[tokio::test]
    async fn parallel_image_custom_tool_calls_keep_pairing_on_responses_path() {
        let relay = crate::settings::RelayProfile {
            protocol: RelayProtocol::Responses,
            base_url: "https://relay.example.test/v1".into(),
            api_key: "sk-test".into(),
            ..Default::default()
        };
        let image_output = json!([
            {"type": "input_text", "text": "img"},
            {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}
        ]);
        let body = json!({"model": "gpt-5.6-sol", "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "look"}]},
            {"type": "custom_tool_call", "id": "ctc_a", "call_id": "call_a", "name": "view_image", "input": "a.png"},
            {"type": "custom_tool_call", "id": "ctc_b", "call_id": "call_b", "name": "view_image", "input": "b.png"},
            {"type": "custom_tool_call", "id": "ctc_c", "call_id": "call_c", "name": "exec", "input": "ls"},
            {"type": "custom_tool_call_output", "id": "ctco_a", "call_id": "call_a", "output": image_output.clone()},
            {"type": "custom_tool_call_output", "id": "ctco_b", "call_id": "call_b", "output": image_output},
            {"type": "custom_tool_call_output", "id": "ctco_c", "call_id": "call_c", "output": "ok"},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "next"}]}
        ], "tools": [{"type": "custom", "name": "view_image"}, {"type": "custom", "name": "exec"}]});

        let (_, out, _, _) =
            upstream_request_parts(
                &relay,
                body,
                "/v1/responses",
                None,
                false,
                None,
                ProxySessionHeaders::default(),
                false,
            )
                .await
                .unwrap();
        assert_pairing(&out, 3);
        let adapted = crate::responses_exec::adapt_request(out).unwrap();
        assert_pairing(&adapted, 3);
        let input = adapted["input"].as_array().unwrap();
        assert_eq!(input[4]["type"], "custom_tool_call_output", "图片输出不应被改成 function_call_output");
        assert_eq!(input[6]["type"], "function_call_output");
    }

    /// issue #1446：配置了审批模型时把 codex-auto-review 改写成供应商模型；
    /// 未配置时原样转发，普通请求不受影响。
    #[tokio::test]
    async fn auto_review_model_is_rewritten_only_when_configured() {
        let mut relay = crate::settings::RelayProfile {
            protocol: RelayProtocol::Responses,
            base_url: "https://relay.example.test/v1".into(),
            api_key: "sk-test".into(),
            ..Default::default()
        };
        let review = || json!({"model": "codex-auto-review", "input": "review"});

        let (_, out, _, _) =
            upstream_request_parts(&relay, review(), "/v1/responses", None, false, None, ProxySessionHeaders::default(), false)
                .await
                .unwrap();
        assert_eq!(out["model"], "codex-auto-review");

        relay.auto_review_model = " deepseek-v4-flash ".into();
        let (_, out, _, _) =
            upstream_request_parts(&relay, review(), "/v1/responses", None, false, None, ProxySessionHeaders::default(), false)
                .await
                .unwrap();
        assert_eq!(out["model"], "deepseek-v4-flash");

        let normal = json!({"model": "deepseek-v4-pro", "input": "hi"});
        let (_, out, _, _) =
            upstream_request_parts(&relay, normal, "/v1/responses", None, false, None, ProxySessionHeaders::default(), false)
                .await
                .unwrap();
        assert_eq!(out["model"], "deepseek-v4-pro");
    }

    /// #228：开关关着时托管生图工具原样转发；打开后从 tools、additional_tools
    /// 与 tool_choice 里去掉，其它工具不动。
    #[tokio::test]
    async fn image_generation_tool_is_stripped_only_when_enabled() {
        let mut relay = crate::settings::RelayProfile {
            protocol: RelayProtocol::Responses,
            relay_mode: crate::settings::RelayMode::PureApi,
            base_url: "https://relay.example.test/v1".into(),
            api_key: "sk-test".into(),
            ..Default::default()
        };
        let body = || json!({
            "model": "gpt-5.5",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "additional_tools", "tools": [{"type": "image_generation"}, {"type": "function", "name": "mcp_x"}]}
            ],
            "tools": [
                {"type": "function", "name": "exec"},
                {"type": "image_generation", "output_format": "png"},
                {"type": "web_search"}
            ],
            "tool_choice": {"type": "image_generation"}
        });
        let run = |relay: crate::settings::RelayProfile, body: Value| async move {
            upstream_request_parts(&relay, body, "/v1/responses", None, false, None, ProxySessionHeaders::default(), false)
                .await
                .unwrap()
                .1
        };

        let out = run(relay.clone(), body()).await;
        assert!(out["tools"].as_array().unwrap().iter().any(is_image_generation_tool));
        assert_eq!(out["tool_choice"]["type"], "image_generation");

        relay.strip_image_generation_tool = true;
        let out = run(relay.clone(), body()).await;
        let tools: Vec<&str> = out["tools"].as_array().unwrap().iter()
            .map(|tool| tool["type"].as_str().unwrap()).collect();
        assert_eq!(tools, ["function", "web_search"]);
        assert!(out.get("tool_choice").is_none(), "{out}");
        let additional = out["input"].as_array().unwrap().iter()
            .find(|item| item["type"] == "additional_tools").unwrap();
        assert_eq!(additional["tools"], json!([{"type": "function", "name": "mcp_x"}]));

        // 只剩生图工具：tools 与 tool_choice 一起去掉。
        let only = json!({"model": "gpt-5.5", "input": "hi", "tools": [{"type": "image_generation"}], "tool_choice": "required"});
        let out = run(relay.clone(), only).await;
        assert!(out.get("tools").is_none() && out.get("tool_choice").is_none(), "{out}");

        // Chat 上游不认这个开关（协议转换本来就不带托管工具），判定函数为假。
        relay.protocol = RelayProtocol::ChatCompletions;
        assert!(!relay.strips_image_generation_tool());
    }

    #[test]
    fn strip_image_generation_tool_keeps_allowed_tools_choice_consistent() {
        let mut body = json!({
            "tools": [{"type": "function", "name": "exec"}, {"type": "image_generation"}],
            "tool_choice": {"type": "allowed_tools", "mode": "auto", "tools": [{"type": "image_generation"}, {"type": "function", "name": "exec"}]}
        });
        assert!(strip_image_generation_tool(&mut body));
        assert_eq!(body["tool_choice"]["tools"], json!([{"type": "function", "name": "exec"}]));
        let mut untouched = json!({"tools": [{"type": "function", "name": "exec"}], "tool_choice": "auto"});
        assert!(!strip_image_generation_tool(&mut untouched));
    }

    /// #2870：供应商开关打开时剥离 `input_image.detail`；默认关闭保持 OpenAI 语义。
    #[tokio::test]
    async fn responses_strips_input_image_detail_only_when_enabled() {
        let body = || json!({
            "model": "glm-5.3-flash",
            "input": [
                {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "look"},
                    {"type": "input_image", "image_url": "[image omitted]", "detail": "original"}
                ]}
            ]
        });

        let mut enabled = crate::settings::RelayProfile {
            protocol: RelayProtocol::Responses,
            relay_mode: crate::settings::RelayMode::PureApi,
            base_url: "https://open.bigmodel.cn/api/v1".into(),
            api_key: "sk-test".into(),
            ..Default::default()
        };
        assert!(!enabled.strips_responses_image_detail());
        let (_, out, _, _) = upstream_request_parts(
            &enabled,
            body(),
            "/v1/responses",
            None,
            false,
            None,
            ProxySessionHeaders::default(),
            false,
        ).await.unwrap();
        assert_eq!(out["input"][0]["content"][1]["detail"], "original");

        enabled.strip_responses_image_detail = true;
        assert!(enabled.strips_responses_image_detail());
        let (_, out, _, _) = upstream_request_parts(
            &enabled,
            body(),
            "/v1/responses",
            None,
            false,
            None,
            ProxySessionHeaders::default(),
            false,
        ).await.unwrap();
        let image = &out["input"][0]["content"][1];
        assert_eq!(image["type"], "input_image");
        assert!(image.get("detail").is_none(), "{image}");
    }

    /// 开关打开后，tool 输出里的 `input_image.detail` 也一并剥离；
    /// `function_call_output.output[]` 与普通消息一起剥离。
    #[tokio::test]
    async fn responses_strips_tool_output_image_detail_when_enabled() {
        let mut relay = crate::settings::RelayProfile {
            protocol: RelayProtocol::Responses,
            relay_mode: crate::settings::RelayMode::PureApi,
            base_url: "https://open.bigmodel.cn/api/v1".into(),
            api_key: "sk-test".into(),
            ..Default::default()
        };
        relay.strip_responses_image_detail = true;
        let body = json!({
            "model": "glm-5.3-flash",
            "input": [
                {"type": "function_call", "call_id": "call_read", "name": "view_image", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_read", "output": [
                    {"type": "input_text", "text": "screenshot"},
                    {"type": "input_image", "image_url": "[image omitted]", "detail": "original"}
                ]}
            ]
        });
        let (_, out, _, _) = upstream_request_parts(
            &relay,
            body,
            "/v1/responses",
            None,
            false,
            None,
            ProxySessionHeaders::default(),
            false,
        ).await.unwrap();

        assert_eq!(out["input"][1]["type"], "function_call_output");
        assert_eq!(out["input"][1]["output"][1]["type"], "input_image");
        assert!(out["input"][1]["output"][1].get("detail").is_none());
    }

    /// Chat 形态的 `image_url.detail` 不在 Responses `input[].content[]` 路径内，
    /// 兼容剥离不得碰它。
    #[test]
    fn image_detail_stripping_ignores_chat_image_blocks() {
        let mut body = json!({
            "messages": [
                {"role": "user", "content": [
                    {"type": "text", "text": "look"},
                    {"type": "image_url", "image_url": {"url": "[image omitted]", "detail": "high"}}
                ]}
            ]
        });
        assert!(!strip_input_image_details(&mut body));
        assert_eq!(
            body["messages"][0]["content"][1]["image_url"]["detail"],
            "high"
        );
    }

    /// #3878：Responses 转 Chat Completions 时，若 `image_url` 对象携带 Chat 协议不认的
    /// `detail: "original"`，应规范化为 `"high"`，不能原样透传给严格校验的 Chat/SGLang 上游。
    #[test]
    fn chat_conversion_normalizes_image_url_object_detail_original() {
        let part = json!({
            "type": "image_url",
            "image_url": {
                "url": "data:image/png;base64,iVBORw0KGgo=",
                "detail": "original"
            }
        });
        let converted = image_part_to_chat(&part).expect("应转换为 Chat image_url");
        assert_eq!(converted["image_url"]["detail"], "high", "{converted}");

        // 合法的 Chat detail 值保持不变。
        for valid in ["auto", "low", "high"] {
            let part = json!({
                "type": "image_url",
                "image_url": { "url": "data:image/png;base64,AA==", "detail": valid }
            });
            let converted = image_part_to_chat(&part).unwrap();
            assert_eq!(converted["image_url"]["detail"], valid);
        }
    }

    /// #3878：按模型覆盖协议为 Responses（供应商默认协议为 ChatCompletions）且开启
    /// `strip_responses_image_detail` 时，实际走 Responses 的模型同样应剥离 `input_image.detail`。
    #[tokio::test]
    async fn responses_strips_per_model_responses_image_detail() {
        let mut model_protocols = std::collections::BTreeMap::new();
        model_protocols.insert(
            "deepseek/deepseek-v4.1-flash-eco".to_string(),
            RelayProtocol::Responses,
        );
        let relay = crate::settings::RelayProfile {
            protocol: RelayProtocol::ChatCompletions,
            relay_mode: crate::settings::RelayMode::PureApi,
            base_url: "https://apis.opengateway.ai/v1".into(),
            api_key: "sk-test".into(),
            strip_responses_image_detail: true,
            model_protocols,
            ..Default::default()
        };
        let body = json!({
            "model": "deepseek/deepseek-v4.1-flash-eco",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "describe"},
                    {"type": "input_image", "image_url": "data:image/png;base64,AA==", "detail": "original"}
                ]
            }]
        });
        let (_, out, wire_api, _) = upstream_request_parts(
            &relay,
            body,
            "/v1/responses",
            None,
            false,
            None,
            ProxySessionHeaders::default(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(wire_api, UpstreamWireApi::Responses);
        assert!(
            out["input"][0]["content"][1].get("detail").is_none(),
            "按模型覆盖为 Responses 时也应剥离 detail: {out}"
        );
    }

    fn assert_pairing(body: &Value, expected: usize) {
        let input = body["input"].as_array().unwrap();
        let ids = |suffix: &str| -> Vec<(String, String)> {
            input
                .iter()
                .filter_map(|item| {
                    let kind = item["type"].as_str()?;
                    kind.ends_with(suffix).then(|| {
                        (kind.to_string(), item["call_id"].as_str().unwrap_or("").to_string())
                    })
                })
                .collect()
        };
        let calls = ids("_call");
        let outputs = ids("_output");
        assert_eq!(calls.len(), expected, "{body}");
        assert_eq!(outputs.len(), expected, "{body}");
        for (kind, call_id) in &outputs {
            let call_kind = kind.trim_end_matches("_output");
            assert!(
                calls.iter().any(|(k, id)| id == call_id && k == call_kind),
                "{kind} {call_id} 找不到同类型调用：{body}"
            );
        }
    }
}

#[cfg(test)]
mod callless_function_output_tests {
    use super::*;

    /// #2997 / #3000：Codex Desktop 的委派 / 定时任务 bootstrap 注入没有 call_id 的
    /// function_call_output，HTTP Responses 上游必然拒绝，原位降级成 user 消息。
    #[test]
    fn delegation_bootstrap_output_becomes_a_user_message() {
        let mut body = json!({"input": [
            {"type":"function_call_output","id":"fco_x","name":"create_thread","namespace":"codex_app",
             "output":"<codex_delegation>\n  <source_thread_id>t</source_thread_id>\n  <input>只回复 TEST_OK</input>\n</codex_delegation>"}
        ]});
        assert_eq!(downgrade_callless_function_outputs(&mut body), ["create_thread"]);
        let item = &body["input"][0];
        assert_eq!(item["type"], "message");
        assert_eq!(item["role"], "user");
        assert_eq!(item["content"][0]["type"], "input_text");
        assert_eq!(
            item["content"][0]["text"],
            "<codex_delegation>\n  <source_thread_id>t</source_thread_id>\n  <input>只回复 TEST_OK</input>\n</codex_delegation>"
        );
        for key in ["id", "name", "namespace", "call_id", "output"] {
            assert!(item.get(key).is_none(), "降级后不保留 {key}");
        }
    }

    /// 空串与纯空白 call_id 同样会被上游拒绝，一并降级。
    #[test]
    fn blank_call_id_outputs_are_downgraded() {
        for call_id in ["", "  "] {
            let mut body = json!({"input": [
                {"type":"function_call_output","call_id":call_id,"output":"x"}
            ]});
            assert_eq!(downgrade_callless_function_outputs(&mut body).len(), 1);
            assert_eq!(body["input"][0]["type"], "message");
        }
    }

    /// 带 call_id 的工具调用链原样保留。
    #[test]
    fn paired_function_call_output_is_untouched() {
        let mut body = json!({"input": [
            {"type":"function_call","call_id":"call_1","name":"exec","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_1","output":"ok"}
        ]});
        let before = body.clone();
        assert!(downgrade_callless_function_outputs(&mut body).is_empty());
        assert_eq!(body, before);
    }

    /// output 为部件数组时原样作为 message content（本来就是合法 content 类型）。
    #[test]
    fn array_output_is_reused_as_message_content() {
        let mut body = json!({"input": [
            {"type":"function_call_output","output":[
                {"type":"input_text","text":"a"},
                {"type":"input_image","image_url":"data:image/png;base64,AA"}
            ]}
        ]});
        assert_eq!(downgrade_callless_function_outputs(&mut body).len(), 1);
        assert_eq!(
            body["input"][0]["content"],
            json!([
                {"type":"input_text","text":"a"},
                {"type":"input_image","image_url":"data:image/png;base64,AA"}
            ])
        );
    }

    /// 混合顺序里只动缺 call_id 的那一条，长度与顺序不变。
    #[test]
    fn mixed_input_only_rewrites_callless_entries() {
        let mut body = json!({"input": [
            {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
            {"type":"function_call_output","name":"automation_update","output":"schedule"},
            {"type":"function_call","call_id":"call_1","name":"exec","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_1","output":"ok"}
        ]});
        assert_eq!(downgrade_callless_function_outputs(&mut body), ["automation_update"]);
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 4);
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[1]["type"], "message");
        assert_eq!(input[1]["role"], "user");
        assert_eq!(input[1]["content"][0]["text"], "schedule");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[3]["type"], "function_call_output");
    }

    /// input 不是数组时不改任何东西。
    #[test]
    fn non_array_input_is_ignored() {
        let mut body = json!({"input": "text"});
        let before = body.clone();
        assert!(downgrade_callless_function_outputs(&mut body).is_empty());
        assert_eq!(body, before);
    }

    /// 端到端：经 Responses 供应商转发后，上游收到的 input 里不再有缺 call_id 的输出。
    #[tokio::test]
    async fn responses_upstream_never_sees_a_callless_function_output() {
        let relay = crate::settings::RelayProfile {
            protocol: RelayProtocol::Responses,
            base_url: "https://relay.example.test/v1".into(),
            api_key: "sk-test".into(),
            ..Default::default()
        };
        let body = json!({"model": "gpt-5.6-sol", "input": [
            {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
            {"type":"function_call_output","id":"fco_x","name":"create_thread","namespace":"codex_app","output":"delegate"},
            {"type":"function_call","call_id":"call_1","name":"exec","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_1","output":"ok"}
        ]});
        let (_, out, _, _) = upstream_request_parts(
            &relay,
            body,
            "/v1/responses",
            None,
            false,
            None,
            ProxySessionHeaders::default(),
            false,
        )
        .await
        .unwrap();
        let input = out["input"].as_array().unwrap();
        assert_eq!(input.len(), 4);
        assert!(
            input.iter().all(|item| item["type"] != "function_call_output"
                || item["call_id"].as_str().is_some_and(|id| !id.trim().is_empty())),
            "上游收到的 input 里不应再有缺 call_id 的 function_call_output：{out}"
        );
        assert_eq!(input[1]["type"], "message");
        assert_eq!(input[1]["content"][0]["text"], "delegate");
    }

    /// issue #3289：历史中段孤立（无 output）的 function_call 会被 Responses 上游
    /// （含内部转 Chat 的中转）以 tool_call_id 校验拒绝整轮请求。出站前应降级成
    /// user 消息；末尾的未应答 call 是在途形态，必须保留。
    #[test]
    fn responses_upstream_never_sees_a_mid_history_orphan_function_call() {
        let mut body = json!({"model": "kimi", "input": [
            {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
            {"type":"function_call","id":"fc_a","call_id":"exec_command:51","name":"exec_command","arguments":"{}"},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"continue"}]}
        ]});
        assert_eq!(downgrade_orphan_function_calls(&mut body), 1);
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 3);
        assert_eq!(input[1]["type"], "message");
        assert_eq!(input[1]["role"], "user");
        assert_eq!(
            input[1]["content"][0]["text"],
            "Abandoned function call (exec_command:51): exec_command"
        );

        // 已配对的 call 不动。
        let mut body = json!({"input": [
            {"type":"function_call","call_id":"call_1","name":"exec","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_1","output":"ok"},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}
        ]});
        assert_eq!(downgrade_orphan_function_calls(&mut body), 0);
        assert_eq!(body["input"][0]["type"], "function_call");

        // 末尾未应答的 call 是在途形态，保留。
        let mut body = json!({"input": [
            {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
            {"type":"function_call","call_id":"call_2","name":"exec","arguments":"{}"}
        ]});
        assert_eq!(downgrade_orphan_function_calls(&mut body), 0);
        assert_eq!(body["input"][1]["type"], "function_call");

        // 末尾连续的并行调用整段都是在途形态，都保留。
        let mut body = json!({"input": [
            {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
            {"type":"function_call","call_id":"call_3","name":"exec","arguments":"{}"},
            {"type":"function_call","call_id":"call_4","name":"exec","arguments":"{}"}
        ]});
        assert_eq!(downgrade_orphan_function_calls(&mut body), 0);
        assert_eq!(body["input"][1]["type"], "function_call");
        assert_eq!(body["input"][2]["type"], "function_call");

        // input 非数组 / 单条时不改任何东西。
        let mut body = json!({"input": "text"});
        let before = body.clone();
        assert_eq!(downgrade_orphan_function_calls(&mut body), 0);
        assert_eq!(body, before);
    }

    #[test]
    fn copilot_chat_completions_omits_null_descriptions_reasoning_content_and_strict_false() {
        let relay = crate::settings::RelayProfile {
            protocol: RelayProtocol::ChatCompletions,
            base_url: "https://api.business.githubcopilot.com/chat/completions#".into(),
            api_key: "ghu_test".into(),
            auth_contents: json!({
                crate::gateway::accounts::ACCOUNT_KIND_FIELD: "copilot",
            })
            .to_string(),
            ..Default::default()
        };
        let anthropic = json!({
            "model": "gemini-4-carbon",
            "max_tokens": 4096,
            "thinking": { "type": "enabled", "budget_tokens": 4000 },
            "output_config": { "effort": "max" },
            "tools": [
                {
                    "name": "desktop_no_desc",
                    "input_schema": {
                        "type": "object",
                        "properties": {
                            "items": { "type": "array" }
                        },
                        "required": null
                    }
                }
            ],
            "messages": [
                { "role": "user", "content": "hi" },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "internal" },
                        { "type": "tool_use", "id": "call_1", "name": "desktop_no_desc", "input": null }
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        { "type": "tool_result", "tool_use_id": "call_1", "content": "ok" }
                    ]
                }
            ]
        });
        let responses = crate::gateway::anthropic_inbound::anthropic_to_responses(&anthropic).unwrap();
        let chat = responses_to_chat_completions_for_relay(responses, &relay).unwrap();
        // 不发送非 OpenAI 的 thinking/enable_thinking/reasoning_split，且 reasoning_effort 收敛到 high。
        assert!(chat.get("thinking").is_none());
        assert!(chat.get("enable_thinking").is_none());
        assert!(chat.get("reasoning_split").is_none());
        assert_eq!(chat.get("reasoning_effort").and_then(Value::as_str), Some("high"));
        // 工具不含 description: null 和 strict: false，null required 与缺失 items 的数组均已修复。
        let func = &chat["tools"][0]["function"];
        assert!(func.get("description").is_none(), "不应发出 description: null：{func}");
        assert!(func.get("strict").is_none(), "Copilot 不应发出 strict: false：{func}");
        assert_eq!(func["parameters"]["required"], json!([]));
        assert_eq!(func["parameters"]["properties"]["items"]["items"], json!({}));
        // assistant 消息不含 DeepSeek 专用 reasoning_content，且 null input 转成了 "{}"。
        let assistant = chat["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "assistant")
            .unwrap();
        assert!(assistant.get("reasoning_content").is_none(), "{assistant}");
        assert_eq!(assistant["tool_calls"][0]["function"]["arguments"], "{}");
    }
    #[test]
    fn degrade_unreadable_encrypted_agent_history_handles_top_level_encrypted_without_content() {
        let mut body = json!({
            "input": [
                { "type": "agent_message", "encrypted_content": "opaque-1" },
                { "type": "agent_message", "encrypted_content": "opaque-2", "content": null },
                {
                    "type": "agent_message",
                    "author": "/root/worker",
                    "recipient": "/root",
                    "content": [{ "type": "input_text", "text": "Message Type: FINAL_ANSWER\nPayload:\nOK" }]
                }
            ]
        });
        let count = degrade_unreadable_encrypted_agent_history(&mut body);
        assert_eq!(count, 2, "无 content 与 content: null 的顶层加密 agent_message 均应降级");
        assert_eq!(body["input"][0]["type"], "message");
        assert_eq!(body["input"][1]["type"], "message");
        assert_eq!(
            body["input"][2]["type"], "agent_message",
            "纯文本 FINAL_ANSWER 回程不应被误降级"
        );

        // 直接调用 append_responses_item（绕过前置降级）时，顶层加密 agent_message 仍 fail-closed。
        let mut messages = Vec::new();
        let mut pending_tool_calls = Vec::new();
        let mut pending_reasoning = Vec::new();
        let mut seen_tool_call_ids = std::collections::BTreeSet::new();
        let mut seen_tool_output_ids = std::collections::BTreeSet::new();
        let sealed_item = json!({
            "type": "agent_message",
            "encrypted_content": "opaque-sealed",
            "content": [{ "type": "input_text", "text": "must-not-leak" }]
        });
        let err = append_responses_item(
            &sealed_item,
            &mut messages,
            &mut pending_tool_calls,
            &mut pending_reasoning,
            &mut seen_tool_call_ids,
            &mut seen_tool_output_ids,
        )
        .expect_err("顶层加密 agent_message 在 append_responses_item 应 fail-closed");
        assert!(
            err.downcast_ref::<UnsupportedEncryptedAgentContent>().is_some(),
            "应返回 UnsupportedEncryptedAgentContent，实际：{err}"
        );
    }
}

/// #3879 上游 413 自动缩小重发、413 结构化错误；#3362 可失败序列化、零拷贝读体、Chat SSE 缓冲上限。
#[cfg(test)]
mod payload_too_large_tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const OPENRESTY_413: &str = "<html>\r\n<head><title>413 Request Entity Too Large</title></head>\r\n<body>\r\n<center><h1>413 Request Entity Too Large</h1></center>\r\n<hr><center>openresty</center>\r\n</body>\r\n</html>\r\n";

    type Seen = Arc<std::sync::Mutex<Vec<(bool, Value)>>>;

    fn http_response(status: &str, content_type: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn html_413() -> String {
        http_response("413 Request Entity Too Large", "text/html", OPENRESTY_413)
    }

    fn ok_json() -> String {
        http_response(
            "200 OK",
            "application/json",
            r#"{"id":"resp_413","object":"response","status":"completed","output":[]}"#,
        )
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(socket.read_u8().await.unwrap());
        }
        let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
        let len = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .map(|value| value.trim().parse::<usize>().unwrap())
            .unwrap_or(0);
        let mut body = vec![0; len];
        socket.read_exact(&mut body).await.unwrap();
        (head, body)
    }

    /// 按顺序回放响应（用完后重复最后一个），记下每次收到的（是否 zstd, 解压后的 JSON）。
    /// 一直接受连接，方便断言「没有多发」。
    fn serve(listener: tokio::net::TcpListener, responses: Vec<String>) -> (Seen, tokio::task::JoinHandle<()>) {
        let seen: Seen = Arc::default();
        let record = seen.clone();
        let task = tokio::spawn(async move {
            let mut index = 0;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let (head, body) = read_request(&mut socket).await;
                let zstd = head.contains("content-encoding: zstd");
                let raw = if zstd {
                    zstd::stream::decode_all(std::io::Cursor::new(&body)).unwrap()
                } else {
                    body
                };
                record.lock().unwrap().push((zstd, serde_json::from_slice(&raw).unwrap()));
                let response = responses.get(index).or(responses.last()).unwrap().clone();
                index += 1;
                socket.write_all(response.as_bytes()).await.unwrap();
                let _ = socket.shutdown().await;
            }
        });
        (seen, task)
    }

    fn relay_at(id: &str, addr: std::net::SocketAddr, zstd: bool) -> crate::settings::RelayProfile {
        crate::settings::RelayProfile {
            id: id.to_string(),
            name: id.to_string(),
            relay_mode: crate::settings::RelayMode::PureApi,
            protocol: RelayProtocol::Responses,
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-test".to_string(),
            zstd_request_compression: zstd,
            ..Default::default()
        }
    }

    /// 确定性的噪点 PNG：PNG 压不动噪点，转 JPEG 后明显变小。
    fn noise_png_data_url(size: u32) -> String {
        let mut state = 0x2545_F491_u32;
        let image = image::RgbImage::from_fn(size, size, |_, _| {
            let mut next = || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state & 0xff) as u8
            };
            image::Rgb([next(), next(), next()])
        });
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png.into_inner())
        )
    }

    fn image_body(url: &str) -> Value {
        json!({
            "model": "gpt-5",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "看图"},
                    {"type": "input_image", "image_url": url}
                ]
            }]
        })
    }

    async fn first_send(relay: &crate::settings::RelayProfile, endpoint: &str, body: &Value) -> reqwest::Response {
        let response = send_responses_upstream_request(
            relay, endpoint, body, UpstreamWireApi::Responses, false,
            None, None, ProxySessionHeaders::default(), None, Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(response.status().as_u16(), 413);
        response
    }

    async fn recover(
        relay: &crate::settings::RelayProfile,
        endpoint: &str,
        body: &Value,
        original: reqwest::Response,
    ) -> PayloadTooLargeRecovery {
        recover_payload_too_large(
            relay, endpoint, body, UpstreamWireApi::Responses, false,
            None, None, ProxySessionHeaders::default(), Some(Duration::from_secs(5)), original,
        )
        .await.unwrap()
    }

    #[tokio::test]
    async fn html_413_zstd_probe_succeeds_with_two_requests() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen, server) = serve(listener, vec![html_413(), ok_json()]);
        let relay = relay_at(&format!("p413-zstd-ok-{}", addr.port()), addr, false);
        let endpoint = format!("http://{addr}/v1/responses");
        let body = json!({"model": "gpt-5", "input": "x".repeat(4096)});

        let original = first_send(&relay, &endpoint, &body).await;
        let recovery = recover(&relay, &endpoint, &body, original).await;
        assert_eq!(recovery.response.status().as_u16(), 200);
        assert_eq!(recovery.action, "zstd_retry");
        assert_eq!(recovery.extra_sends, 1);
        assert!(recovery.zstd);
        assert!(recovery.shrunk_body.is_none());
        assert_eq!(recovery.raw_bytes, serde_json::to_vec(&body).unwrap().len() as u64);
        assert!(recovery.sent_bytes.unwrap() < recovery.raw_bytes);

        let seen = seen.lock().unwrap().clone();
        server.abort();
        assert_eq!(seen.len(), 2);
        assert!(!seen[0].0);
        assert!(seen[1].0, "第二次必须带 Content-Encoding: zstd");
        assert_eq!(seen[1].1, body, "解压后与原请求体逐字段一致");
    }

    #[tokio::test]
    async fn zstd_415_then_uncompressed_image_shrink_retry() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let unsupported = http_response("415 Unsupported Media Type", "text/plain", "unsupported");
        let (seen, server) = serve(listener, vec![html_413(), unsupported, ok_json()]);
        let relay = relay_at(&format!("p413-zstd-415-{}", addr.port()), addr, false);
        let endpoint = format!("http://{addr}/v1/responses");
        let url = noise_png_data_url(192);
        let body = image_body(&url);

        let original = first_send(&relay, &endpoint, &body).await;
        let recovery = recover(&relay, &endpoint, &body, original).await;
        assert_eq!(recovery.response.status().as_u16(), 200);
        assert_eq!(recovery.action, "image_shrink_retry_after_zstd_rejected");
        assert_eq!(recovery.extra_sends, 2);
        assert_eq!(recovery.images.inline_image_count, 1);
        assert_eq!(recovery.images_shrunk, 1);
        assert!(!recovery.zstd);
        assert!(zstd_recently_unsupported(&relay.id), "415 后记住不支持 Zstd");
        let shrunk = recovery.shrunk_body.expect("调用方要换成压小后的请求体");

        let seen = seen.lock().unwrap().clone();
        server.abort();
        assert_eq!(seen.len(), 3, "最初 413 + Zstd 探测 + 未压缩重发，不能再多");
        assert!(seen[1].0);
        assert!(!seen[2].0);
        assert_eq!(seen[2].1, shrunk);
        let sent_url = seen[2].1["input"][0]["content"][1]["image_url"].as_str().unwrap();
        assert!(sent_url.starts_with("data:image/jpeg;base64,"));
        assert!(sent_url.len() < url.len());
        // 非图片字段原样不动。
        assert_eq!(seen[2].1["input"][0]["content"][0], body["input"][0]["content"][0]);
        assert_eq!(seen[2].1["model"], "gpt-5");
    }

    #[tokio::test]
    async fn go_style_400_without_images_returns_original_413() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let go_400 = http_response(
            "400 Bad Request",
            "application/json",
            r#"{"error":{"message":"invalid character '(' looking for beginning of value","type":"invalid_request_error"}}"#,
        );
        let (seen, server) = serve(listener, vec![html_413(), go_400, ok_json()]);
        let relay = relay_at(&format!("p413-go400-{}", addr.port()), addr, false);
        let endpoint = format!("http://{addr}/v1/responses");
        let body = json!({"model": "gpt-5", "input": "plain text only"});

        let original = first_send(&relay, &endpoint, &body).await;
        let recovery = recover(&relay, &endpoint, &body, original).await;
        assert_eq!(recovery.action, "zstd_rejected_original_413");
        assert_eq!(recovery.extra_sends, 1);
        assert_eq!(recovery.response.status().as_u16(), 413, "不能把清楚的 413 换成 400");
        assert_eq!(recovery.response.text().await.unwrap(), OPENRESTY_413);
        assert!(zstd_recently_unsupported(&relay.id));

        let seen = seen.lock().unwrap().clone();
        server.abort();
        assert_eq!(seen.len(), 2);
    }

    #[tokio::test]
    async fn persistent_413_stops_after_three_requests_without_auto_retry_loop() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let unsupported = http_response("415 Unsupported Media Type", "text/plain", "unsupported");
        let (seen, server) = serve(listener, vec![html_413(), unsupported, html_413()]);
        let relay = relay_at(&format!("p413-exhausted-{}", addr.port()), addr, false);
        let settings = crate::settings::BackendSettings {
            protocol_proxy_auto_retry: true,
            protocol_proxy_auto_retry_max_attempts: 3,
            protocol_proxy_auto_retry_interval_seconds: 0,
            protocol_proxy_auto_retry_status_codes: vec![413],
            ..Default::default()
        };
        let body = image_body(&noise_png_data_url(160)).to_string();
        let response = tokio::time::timeout(
            Duration::from_secs(20),
            open_responses_proxy_request_for_relay(
                &body,
                settings,
                ForcedRelay { relay, upstream_model: None, auto_retry: true, gateway_retry: None },
                None,
                "/responses",
                ProxySessionHeaders::default(),
                None,
            ),
        )
        .await
        .expect("413 自救不能打转")
        .unwrap();
        assert_eq!(response.status_code, 413);
        let trace = response.request_trace.clone().unwrap();
        assert!(trace.retry_reasons.iter().any(|reason| reason == PAYLOAD_TOO_LARGE_SHRINK_REASON));
        assert!(trace.attempt_details.iter().any(|detail| {
            detail.code.as_deref() == Some("413")
                && detail.message.as_deref().is_some_and(|message| message.starts_with(PAYLOAD_TOO_LARGE_SHRINK_REASON))
        }));
        assert_eq!(trace.payload_shrunk, Some(true));
        assert_eq!(trace.inline_image_count, Some(1));
        assert!(trace.request_body_bytes.is_some_and(|bytes| bytes > 0));
        // 「请求避震」配了 413 也不再原样重发（payload_shrink_exhausted）。
        tokio::time::sleep(Duration::from_millis(400)).await;
        let count = seen.lock().unwrap().len();
        server.abort();
        assert_eq!(count, 3);
    }

    #[tokio::test]
    async fn user_enabled_zstd_only_retries_when_images_shrink() {
        // 开了 Zstd 且有图：不再探测 Zstd，只用压小的图（照旧带 Zstd）重发一次。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen, server) = serve(listener, vec![html_413(), ok_json()]);
        let relay = relay_at(&format!("p413-user-zstd-{}", addr.port()), addr, true);
        let endpoint = format!("http://{addr}/v1/responses");
        let body = image_body(&noise_png_data_url(160));
        let original = first_send(&relay, &endpoint, &body).await;
        let recovery = recover(&relay, &endpoint, &body, original).await;
        assert_eq!(recovery.action, "image_shrink_retry");
        assert_eq!(recovery.extra_sends, 1);
        assert_eq!(recovery.response.status().as_u16(), 200);
        assert!(recovery.zstd);
        let seen_now = seen.lock().unwrap().clone();
        server.abort();
        assert_eq!(seen_now.len(), 2);
        assert!(seen_now[0].0 && seen_now[1].0);

        // 开了 Zstd 但没有图：没有更小的东西可发，原 413 交回，不多发。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen, server) = serve(listener, vec![html_413(), ok_json()]);
        let relay = relay_at(&format!("p413-user-zstd-plain-{}", addr.port()), addr, true);
        let endpoint = format!("http://{addr}/v1/responses");
        let body = json!({"model": "gpt-5", "input": "plain"});
        let original = first_send(&relay, &endpoint, &body).await;
        let recovery = recover(&relay, &endpoint, &body, original).await;
        assert_eq!(recovery.action, "no_shrink_possible");
        assert_eq!(recovery.extra_sends, 0);
        assert_eq!(recovery.response.status().as_u16(), 413);
        assert_eq!(recovery.response.text().await.unwrap(), OPENRESTY_413);
        let count = seen.lock().unwrap().len();
        server.abort();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn user_enabled_zstd_image_shrink_falls_back_uncompressed_and_never_leaks_415_or_400() {
        // 开了 Zstd + 有图 413 -> 缩图带 Zstd 过网关后被后端回 415 -> 记住不支持 Zstd，未压缩再试一次成功。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let unsupported = http_response("415 Unsupported Media Type", "text/plain", "unsupported");
        let (seen, server) = serve(listener, vec![html_413(), unsupported, ok_json()]);
        let relay = relay_at(&format!("p413-user-zstd-415-{}", addr.port()), addr, true);
        let endpoint = format!("http://{addr}/v1/responses");
        let body = image_body(&noise_png_data_url(160));
        let original = first_send(&relay, &endpoint, &body).await;
        let recovery = recover(&relay, &endpoint, &body, original).await;
        assert_eq!(recovery.response.status().as_u16(), 200);
        assert_eq!(recovery.action, "image_shrink_retry_after_zstd_rejected");
        assert_eq!(recovery.extra_sends, 2);
        assert!(!recovery.zstd);
        assert!(recovery.shrunk_body.is_some());
        assert!(zstd_recently_unsupported(&relay.id));
        let seen_now = seen.lock().unwrap().clone();
        server.abort();
        assert_eq!(seen_now.len(), 3);
        assert!(seen_now[0].0 && seen_now[1].0 && !seen_now[2].0);

        // 缩图带 Zstd 被后端以 400 拒收，随后未压缩重发也失败（对端断连）：必须交回原 413，绝不泄漏 400。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let py_400 = http_response(
            "400 Bad Request",
            "application/json",
            r#"{"detail":"'utf-8' codec can't decode byte 0xb5 in position 1"}"#,
        );
        let (seen, server) = serve(listener, vec![html_413(), py_400, "INVALID_HTTP\r\n\r\n".to_string()]);
        let relay = relay_at(&format!("p413-user-zstd-400-eof-{}", addr.port()), addr, true);
        let endpoint = format!("http://{addr}/v1/responses");
        let original = first_send(&relay, &endpoint, &body).await;
        let recovery = recover(&relay, &endpoint, &body, original).await;
        assert_eq!(recovery.action, "image_shrink_send_failed");
        assert_eq!(recovery.extra_sends, 2);
        assert!(recovery.shrunk_body.is_none());
        assert!(zstd_recently_unsupported(&relay.id));
        assert_eq!(recovery.response.status().as_u16(), 413, "绝不能把 400/415 盖在原 413 上");
        assert_eq!(recovery.response.text().await.unwrap(), OPENRESTY_413);
        let seen_now = seen.lock().unwrap().clone();
        server.abort();
        assert_eq!(seen_now.len(), 3);
        assert!(seen_now[0].0 && seen_now[1].0 && !seen_now[2].0);
    }

    #[tokio::test]
    async fn no_shrink_possible_leaves_payload_shrunk_none_and_gateway_413_skips_auto_retry() {
        // 开了 Zstd 但无图可缩（extra_sends == 0）：trace.payload_shrunk 必须保持 None，不能误记 Some(false)。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen, server) = serve(listener, vec![html_413()]);
        let relay = relay_at(&format!("p413-no-shrink-{}", addr.port()), addr, true);
        let body = json!({"model": "gpt-5", "input": "plain"}).to_string();
        let response = tokio::time::timeout(
            Duration::from_secs(20),
            open_responses_proxy_request_for_relay(
                &body,
                crate::settings::BackendSettings::default(),
                ForcedRelay { relay, upstream_model: None, auto_retry: false, gateway_retry: None },
                None,
                "/responses",
                ProxySessionHeaders::default(),
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status_code, 413);
        let trace = response.request_trace.unwrap();
        assert_eq!(trace.payload_shrunk, None);
        assert!(trace.retry_reasons.is_empty());
        let count = seen.lock().unwrap().len();
        server.abort();
        assert_eq!(count, 1);

        // 本机网关第一跳收到 413（即便开启了含 413 的请求避震）：不触发通用退避重发。
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen, server) = serve(listener, vec![html_413()]);
        let relay = relay_at(crate::gateway::apply::CODEX_GATEWAY_RELAY_ID, addr, false);
        let settings = crate::settings::BackendSettings {
            protocol_proxy_auto_retry: true,
            protocol_proxy_auto_retry_max_attempts: 3,
            protocol_proxy_auto_retry_interval_seconds: 0,
            protocol_proxy_auto_retry_status_codes: vec![413],
            ..Default::default()
        };
        let response = tokio::time::timeout(
            Duration::from_secs(20),
            open_responses_proxy_request_for_relay(
                &body,
                settings,
                ForcedRelay { relay, upstream_model: None, auto_retry: true, gateway_retry: None },
                None,
                "/responses",
                ProxySessionHeaders::default(),
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status_code, 413);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let count = seen.lock().unwrap().len();
        server.abort();
        assert_eq!(count, 1, "网关第一跳 413 不能再触发通用自动重试");
    }

    #[test]
    fn payload_shrink_only_for_third_party_relays() {
        let relay = crate::settings::RelayProfile {
            id: "third-party".to_string(),
            ..Default::default()
        };
        assert!(payload_shrink_eligible(&relay, "https://relay.example/v1/responses", false));
        // 官方登录成员 / 官方端点不做。
        assert!(!payload_shrink_eligible(&relay, "https://relay.example/v1/responses", true));
        let official = responses_url(crate::official_login::OFFICIAL_LOGIN_BASE_URL);
        assert!(!payload_shrink_eligible(&relay, &official, false));
        // 本机网关这一跳 / 本机协议代理不做。
        let gateway = crate::settings::RelayProfile {
            id: crate::gateway::apply::CODEX_GATEWAY_RELAY_ID.to_string(),
            ..Default::default()
        };
        assert!(!payload_shrink_eligible(&gateway, "http://127.0.0.1:9/v1/responses", false));
        let local = format!("http://127.0.0.1:{}/v1/responses", protocol_proxy_port());
        assert!(!payload_shrink_eligible(&relay, &local, false));
    }

    #[test]
    fn inline_image_inspection_and_shrink_only_touch_image_strings() {
        let url = noise_png_data_url(128);
        let mut body = json!({
            "model": "gpt-5",
            "note": "data:image/png;base64 不是整串图片",
            "input": [{"type": "input_image", "image_url": url}],
            "tiny": "data:image/png;base64,AAAA"
        });
        let stats = inspect_inline_images(&body);
        assert_eq!(stats.inline_image_count, 2);
        assert_eq!(stats.inline_image_bytes, (url.len() + "data:image/png;base64,AAAA".len()) as u64);
        let before = body.clone();
        let (replaced, saved) = shrink_for_payload_limit(&mut body);
        assert_eq!(replaced, 1);
        assert!(saved > 0);
        assert!(body["input"][0]["image_url"].as_str().unwrap().starts_with("data:image/jpeg;base64,"));
        assert_eq!(body["note"], before["note"]);
        assert_eq!(body["tiny"], before["tiny"]);
        // 确定性：同一输入两次结果逐字节一致。
        let mut again = before.clone();
        shrink_for_payload_limit(&mut again);
        assert_eq!(again, body);
    }

    #[test]
    fn zstd_probe_rejection_matcher_covers_go_style_errors() {
        assert!(upstream_rejects_zstd_probe(415, b""));
        assert!(upstream_rejects_zstd_probe(
            400,
            br#"{"error":{"message":"invalid character '(' looking for beginning of value"}}"#
        ));
        assert!(upstream_rejects_zstd_probe(400, b"invalid character '\\x28' looking for beginning of value"));
        assert!(upstream_rejects_zstd_probe(400, br#"{"error":{"code":"invalid_json"}}"#));
        // Python / FastAPI / LiteLLM
        assert!(upstream_rejects_zstd_probe(
            400,
            br#"{"detail":"'utf-8' codec can't decode byte 0xb5 in position 1"}"#
        ));
        assert!(upstream_rejects_zstd_probe(
            400,
            br#"{"detail":[{"type":"json_invalid","msg":"JSON decode error"}]}"#
        ));
        assert!(upstream_rejects_zstd_probe(
            400,
            b"Expecting value: line 1 column 1 (char 0)"
        ));
        // Rust / serde_json
        assert!(upstream_rejects_zstd_probe(
            400,
            b"Failed to parse the request body as JSON: expected value at line 1 column 1"
        ));
        assert!(upstream_rejects_zstd_probe(
            400,
            b"invalid utf-8 sequence of 1 bytes from index 0"
        ));
        // Node
        assert!(upstream_rejects_zstd_probe(
            400,
            b"SyntaxError: Unexpected token ( in JSON at position 0"
        ));
        assert!(upstream_rejects_zstd_probe(
            400,
            br#"{"error":{"message":"\"(\x28\" is not valid JSON"}}"#
        ));
        assert!(!upstream_rejects_zstd_probe(400, br#"{"error":{"code":"invalid_model","message":"unknown model"}}"#));
        assert!(!upstream_rejects_zstd_probe(413, b"invalid character"));
    }

    #[test]
    fn upstream_error_parts_summarizes_only_413_html() {
        let (message, error_type, code, _) =
            upstream_error_parts(413, "text/html", OPENRESTY_413.as_bytes());
        assert_eq!(message, "413 Request Entity Too Large (openresty)");
        assert_eq!(error_type, None);
        assert_eq!(code.as_deref(), Some("413"));
        // 没有 Content-Type 但正文是 HTML 也认。
        let doctype = "<!DOCTYPE html><html><head><title>413 Payload Too Large</title></head><body></body></html>";
        assert_eq!(upstream_error_parts(413, "", doctype.as_bytes()).0, "413 Payload Too Large");
        // 502 的 HTML 原样保留（tests/all/protocol_proxy.rs 的回归断言）。
        let (message, _, code, _) = upstream_error_parts(502, "text/html", b"<html>bad gateway</html>");
        assert_eq!(message, "<html>bad gateway</html>");
        assert_eq!(code.as_deref(), Some("502"));
        // 413 的 JSON 错误不受影响。
        let (message, _, code, _) = upstream_error_parts(
            413,
            "application/json",
            br#"{"error":{"message":"too big","type":"request_too_large"}}"#,
        );
        assert_eq!(message, "too big");
        assert_eq!(code, None);
    }

    #[test]
    fn annotate_payload_too_large_adds_size_and_next_steps_without_touching_code() {
        let mut error = responses_error_from_upstream(413, "text/html", OPENRESTY_413.as_bytes());
        let trace = crate::request_log::RequestTrace {
            request_body_bytes: Some(12 * 1024 * 1024 + 300 * 1024),
            inline_image_count: Some(3),
            inline_image_bytes: Some(9 * 1024 * 1024),
            payload_shrunk: Some(true),
            ..Default::default()
        };
        annotate_payload_too_large(&mut error, &trace);
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("413 Request Entity Too Large (openresty)"), "{message}");
        assert!(message.contains("约 12.3 MiB"), "{message}");
        assert!(message.contains("内联图片 3 张"), "{message}");
        assert!(message.contains("约 9.0 MiB"), "{message}");
        assert!(message.contains("已自动压缩图片"), "{message}");
        assert!(message.contains("高级兼容选项"), "{message}");
        assert!(message.contains("/compact"), "{message}");
        assert!(message.contains("client_max_body_size"), "{message}");
        assert_eq!(error["error"]["code"], "413");
        assert_eq!(error["error"]["type"], "upstream_error");
        assert_ne!(error["error"]["code"], "context_length_exceeded");
        // 重复调用不叠加。
        let once = error.clone();
        annotate_payload_too_large(&mut error, &trace);
        assert_eq!(error, once);
        // 常见 JSON 413 没有 code 字段（type 为 invalid_request_error / upstream_error / api_error / 缺失）也要补说明。
        let no_shrink_trace = crate::request_log::RequestTrace {
            request_body_bytes: Some(5 * 1024 * 1024),
            payload_shrunk: None,
            ..Default::default()
        };
        let mut generic = json!({"error":{"message":"Request body too large","type":"invalid_request_error"}});
        annotate_payload_too_large(&mut generic, &no_shrink_trace);
        let generic_msg = generic["error"]["message"].as_str().unwrap();
        assert!(generic_msg.starts_with("Request body too large"), "{generic_msg}");
        assert!(generic_msg.contains("约 5.0 MiB"), "{generic_msg}");
        assert!(generic_msg.contains("client_max_body_size"), "{generic_msg}");
        assert!(!generic_msg.contains("已自动尝试缩小请求体重发"), "payload_shrunk 为 None 时不能误报已重发: {generic_msg}");
        assert_eq!(generic["error"]["type"], "invalid_request_error");
        assert!(generic["error"].get("code").is_none());
        for error_type in [Some("upstream_error"), Some("api_error"), None] {
            let mut candidate = match error_type {
                Some(kind) => json!({"error":{"message":"too big","type":kind}}),
                None => json!({"error":{"message":"too big"}}),
            };
            annotate_payload_too_large(&mut candidate, &no_shrink_trace);
            assert!(candidate["error"]["message"].as_str().unwrap().contains("client_max_body_size"));
        }
        // 明确带非 413 code 的错误跳过。
        for other_body in [
            json!({"error":{"message":"bad","code":"bad_model","type":"upstream_error"}}),
            json!({"error":{"message":"boom","code":"500","type":"upstream_error"}}),
            json!({"error":{"message":"slow down","code":"rate_limit_exceeded","type":"invalid_request_error"}}),
            json!({"error":{"message":"too long","code":"context_length_exceeded","type":"invalid_request_error"}}),
        ] {
            let mut other = other_body.clone();
            annotate_payload_too_large(&mut other, &trace);
            assert_eq!(other, other_body);
        }
    }

    #[test]
    fn fallible_json_serialization_reports_memory_pressure_instead_of_aborting() {
        let value = json!({"model": "gpt-5", "input": "x".repeat(1024)});
        let bytes = serialize_json_fallible(&value, 0).unwrap();
        assert_eq!(bytes, serde_json::to_vec(&value).unwrap());
        assert!(bytes.capacity() <= bytes.len() + 16, "精确预留后不保留翻倍容量");
        // 注入长度上限模拟申请失败：返回错误而不是 abort。
        let error = serialize_json_fallible_with_limit(&value, 0, 64).unwrap_err();
        assert!(error.written_bytes <= 64);
        // 真实的申请失败：预留 usize::MAX 必然失败（CapacityOverflow），同样只返回错误。
        assert!(serialize_json_fallible(&value, usize::MAX).is_err());
        // 映射成 503 local_memory_pressure。
        let response = local_memory_pressure_response(&error).unwrap();
        assert_eq!(response.status_code, 503);
        let body: Value = serde_json::from_slice(response.buffered_body.as_deref().unwrap()).unwrap();
        assert_eq!(body["error"]["code"], LOCAL_MEMORY_PRESSURE_CODE);
        // 带 context 包装的 anyhow 错误也认得出来。
        let wrapped = anyhow::Error::new(error).context("供应商「x」请求上游失败");
        assert_eq!(local_memory_pressure_of(&wrapped), Some(error));
    }

    #[tokio::test]
    async fn read_body_moves_buffered_body_without_cloning() {
        let body = vec![b'a'; 4096];
        let pointer = body.as_ptr();
        let mut response = UpstreamProxyResponse {
            web_search_context: None,
            status_code: 200,
            content_type: "application/json".to_string(),
            is_stream: false,
            wire_api: UpstreamWireApi::Responses,
            upstream_reasoning_included: false,
            compaction: false,
            native_compaction_passthrough: false,
            buffered_body: Some(body),
            stream_prefix: Vec::new(),
            request_trace: None,
            exec_adapted: false,
            exec_outcome: None,
            websocket: None,
            response: None,
        };
        let read = response.read_body().await.unwrap();
        assert_eq!(read.as_ptr(), pointer, "必须移交原缓冲，不能 clone");
        assert!(response.buffered_body.is_none());
    }

    #[test]
    fn chat_sse_converter_caps_unterminated_event_buffer() {
        let mut converter = ChatSseToResponsesConverter::default();
        let mut event = b"data: {\"choices\":[{\"delta\":{\"content\":\"".to_vec();
        event.extend(std::iter::repeat_n(b'A', CHAT_SSE_MAX_BUFFER_BYTES + 16));
        let output = String::from_utf8(converter.push_bytes(&event)).unwrap();
        assert!(converter.has_failed());
        assert!(output.contains("response.failed"), "{output}");
        assert!(output.contains(CHAT_SSE_EVENT_TOO_LARGE_CODE), "{output}");
        assert!(converter.buffer.is_empty(), "超限后释放缓冲");
        assert_eq!(converter.buffer.capacity(), 0);
        // 失败后不再缓冲新字节。
        assert!(converter.push_bytes(b"more").is_empty());
        assert!(converter.buffer.is_empty());
        assert_eq!(converter.buffer.capacity(), 0);
    }

    #[test]
    fn chat_sse_converter_discards_buffer_and_trailing_bytes_after_done() {
        let done_stream = b"data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"prompt_tokens_details\":{\"cached_tokens\":0}}}\n\ndata: [DONE]\n\n";
        let mut clean = ChatSseToResponsesConverter::default();
        assert!(!clean.push_bytes(done_stream).is_empty());
        assert!(clean.saw_done());
        assert!(clean.buffer.is_empty());
        assert_eq!(clean.buffer.capacity(), 0);
        assert!(clean.push_bytes(b"  \r\n").is_empty());
        assert!(clean.final_response_usage().is_some());

        // [DONE] 后出现非空白尾部（无论同块还是后续大块）：立即释放缓冲且拒绝回执。
        let mut dirty = ChatSseToResponsesConverter::default();
        dirty.push_bytes(done_stream);
        let huge_tail = vec![b'Z'; CHAT_SSE_MAX_BUFFER_BYTES + 128];
        assert!(dirty.push_bytes(&huge_tail).is_empty());
        assert!(dirty.buffer.is_empty());
        assert_eq!(dirty.buffer.capacity(), 0);
        assert!(dirty.final_response_usage().is_none());

        let mut same_chunk_dirty = ChatSseToResponsesConverter::default();
        let mut combined = done_stream.to_vec();
        combined.extend_from_slice(b"data: {\"error\":{\"message\":\"late\"}}\n\n");
        same_chunk_dirty.push_bytes(&combined);
        assert!(same_chunk_dirty.buffer.is_empty());
        assert_eq!(same_chunk_dirty.buffer.capacity(), 0);
        assert!(same_chunk_dirty.final_response_usage().is_none());
    }

    #[test]
    fn chat_sse_converter_message_phase_fill_is_per_instance() {
        let stream = b"data: {\"id\":\"chatcmpl-phase\",\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        // 显式关闭时，即便线程覆盖打开也不补 phase（对应非 Codex 客户端）。
        with_message_phase_fill_for_tests(true, || {
            let mut converter = ChatSseToResponsesConverter::default().with_message_phase_fill(false);
            let mut out = converter.push_bytes(stream);
            out.extend(converter.finish());
            let text = String::from_utf8(out).unwrap();
            assert!(!text.contains("\"phase\""), "{text}");
        });

        // 构造时已显式开启后，流中途切换覆盖不会影响该实例。
        let mut converter = with_message_phase_fill_for_tests(false, || {
            ChatSseToResponsesConverter::default().with_message_phase_fill(true)
        });
        let text = with_message_phase_fill_for_tests(false, || {
            let mut out = converter.push_bytes(stream);
            out.extend(converter.finish());
            String::from_utf8(out).unwrap()
        });
        assert!(text.contains("\"phase\":\"final_answer\""), "{text}");
    }

    #[test]
    fn compaction_sse_converter_caps_sse_and_summary_buffers() {
        // 未结束的单条 SSE 超过 4 MiB 时转为错误状态。
        let mut sse_overflow = CompactionSseConverter::new("gpt-5");
        let mut oversized_event = b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"".to_vec();
        oversized_event.extend(std::iter::repeat_n(b'a', COMPACTION_SSE_MAX_BUFFER_BYTES + 16));
        sse_overflow.push_upstream_bytes(&oversized_event);
        let outcome = sse_overflow.finish_with_outcome();
        assert!(!outcome.succeeded);
        let payload = String::from_utf8(outcome.payload).unwrap();
        assert!(payload.contains("compaction_buffer_overflow"), "{payload}");

        // 累计摘要正文超过 8 MiB 时转为错误状态。
        let mut summary_overflow = CompactionSseConverter::new("gpt-5");
        let chunk = "x".repeat(COMPACTION_SUMMARY_MAX_BYTES / 2 + 16);
        summary_overflow.push_summary_text(&chunk);
        summary_overflow.push_summary_text(&chunk);
        let outcome = summary_overflow.finish_with_outcome();
        assert!(!outcome.succeeded);
        let payload = String::from_utf8(outcome.payload).unwrap();
        assert!(payload.contains("compaction_summary_too_large"), "{payload}");
    }

    #[tokio::test]
    async fn anthropic_1m_suffix_preserves_context_1m_beta_header_after_stripping_model() {
        let relay = crate::settings::RelayProfile {
            protocol: RelayProtocol::AnthropicMessages,
            base_url: "https://api.anthropic.com".to_string(),
            api_key: "sk-ant-test".to_string(),
            ..crate::settings::RelayProfile::default()
        };
        let request = json!({
            "model": "claude-sonnet-5[1m]",
            "input": "hello",
            "stream": true
        });
        let (endpoint, upstream_body, wire_api, _, requested_context_1m) =
            upstream_request_parts_with_meta(
                &relay,
                None,
                request,
                "/v1/responses",
                None,
                false,
                None,
                ProxySessionHeaders::default(),
                false,
            )
            .await
            .unwrap();
        assert_eq!(upstream_body["model"], "claude-sonnet-5");
        assert!(requested_context_1m);

        let (builder, _) = build_responses_upstream_request_with_zstd_and_context_1m(
            &relay,
            &endpoint,
            &upstream_body,
            wire_api,
            true,
            None,
            None,
            ProxySessionHeaders::default(),
            None,
            false,
            requested_context_1m,
        )
        .unwrap();
        let built = builder.build().unwrap();
        assert_eq!(
            built
                .headers()
                .get("anthropic-beta")
                .and_then(|value| value.to_str().ok()),
            Some(crate::anthropic_bridge::ANTHROPIC_BETA_CONTEXT_1M),
        );
    }
}
