use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine;
use futures_util::stream::FuturesUnordered;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

mod native_fast;

pub const BRIDGE_BINDING_NAME: &str = "codexSessionDeleteV2";
const CDP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CDP_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
#[derive(Debug, thiserror::Error)]
#[error("timed out waiting for CDP command {method} id {message_id} response after {seconds}s")]
pub(crate) struct CdpCommandTimeout {
    method: String,
    message_id: u64,
    seconds: u64,
}
/// `Runtime.evaluate` 交给页面的脚本抛了异常，或者整段脚本根本解析不了（语法错误，此时一行也没执行）。
#[derive(Debug, thiserror::Error)]
#[error("Runtime.evaluate raised an exception: {0}")]
pub(crate) struct RuntimeEvaluateException(Value);

impl RuntimeEvaluateException {
    /// 异常的第一行说明（如 `SyntaxError: Unexpected token ';'`），后面的调用栈不要。
    pub(crate) fn summary(&self) -> &str {
        let description = self
            .0
            .pointer("/exception/description")
            .and_then(Value::as_str)
            .or_else(|| self.0.get("text").and_then(Value::as_str))
            .unwrap_or("renderer exception");
        description.lines().next().unwrap_or(description)
    }
}
// 25MiB 音频的 base64 与 JSON 封装约 33.4MiB；限制单 frame 和完整 message 的内存上限。
pub const CDP_MAX_MESSAGE_BYTES: usize = 40 * 1024 * 1024;
/// 单个桥接会话内待处理 binding 队列与并发执行请求上限，防止渲染页异常洪泛耗尽内存。
const MAX_BRIDGE_BINDING_CALLS: usize = 64;
const MAX_BRIDGE_PENDING_CALLS: usize = 64;
/// 陈旧会话的 generation 轮询间隔。旧会话只会在"socket 再收到消息"时走到循环顶部的
/// generation 检查；bridge 失效场景下旧 socket 不会再有任何消息，没有这个轮询，
/// 被顶替的会话会带着 Runtime.enable 订阅和脚本注册无限期滞留。
pub const BRIDGE_GENERATION_POLL_INTERVAL: Duration = Duration::from_secs(1);

pub type BridgeHandler = Arc<
    dyn Fn(String, Value) -> Pin<Box<dyn Future<Output = anyhow::Result<Value>> + Send>>
        + Send
        + Sync,
>;

static NEXT_MESSAGE_ID: AtomicU64 = AtomicU64::new(100);

/// Bridge 会话按注入目标分代。
///
/// 同一目标再次安装 Bridge 时，旧会话会在下一次消息循环中退出并关闭 socket，
/// 避免多份 CDP 会话同时应答同一个页面请求。不同目标互不影响。
static NEXT_BRIDGE_GENERATION: AtomicU64 = AtomicU64::new(1);
static CURRENT_BRIDGE_GENERATIONS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, u64>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
static BRIDGE_CAPABILITIES: std::sync::LazyLock<std::sync::Mutex<HashMap<String, String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[derive(Clone)]
struct BridgeGeneration {
    target: String,
    id: u64,
}

type PendingBridgeCall = Pin<Box<dyn Future<Output = CompletedBridgeCall> + Send>>;

struct CompletedBridgeCall {
    request_id: String,
    generation: Option<BridgeGeneration>,
    response: Result<Value, String>,
}

fn next_bridge_generation(target: &str) -> BridgeGeneration {
    BridgeGeneration {
        target: target.to_string(),
        id: NEXT_BRIDGE_GENERATION.fetch_add(1, Ordering::SeqCst),
    }
}

fn publish_bridge_generation(generation: &BridgeGeneration) -> bool {
    let previous = {
        let mut generations = CURRENT_BRIDGE_GENERATIONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if generations
            .get(&generation.target)
            .is_some_and(|current| *current > generation.id)
        {
            return false;
        }
        generations.insert(generation.target.clone(), generation.id)
    };
    if let Some(old_id) = previous {
        if old_id != generation.id {
            release_capture_generation(old_id);
        }
    }
    true
}

fn bridge_generation_is_current(generation: &BridgeGeneration) -> bool {
    CURRENT_BRIDGE_GENERATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&generation.target)
        .is_some_and(|current| *current == generation.id)
}

fn release_bridge_generation(generation: &BridgeGeneration) {
    let mut generations = CURRENT_BRIDGE_GENERATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if generations
        .get(&generation.target)
        .is_some_and(|current| *current == generation.id)
    {
        generations.remove(&generation.target);
    }
    drop(generations);
    release_capture_generation(generation.id);
}

pub const BRIDGE_CAPABILITY_FIELD: &str = "__codexPlusBridgeCapability";
const BRIDGE_HOST_TOKEN_REGISTRATION: &str = "__codexPlusRegisterHostToken";

pub fn build_bridge_script(binding_name: &str, capability: &str) -> String {
    format!(
        r#"
(() => {{
  // Bridge 可能在请求进行中被重新注入。不要静默丢弃旧 resolver，
  // 否则调用方的 Promise 会永久 pending（服务模式会一直显示“正在读取”）。
  const previousCallbacks = window.__codexSessionDeleteCallbacks;
  if (previousCallbacks && typeof previousCallbacks.forEach === "function") {{
    previousCallbacks.forEach((callback) => {{
      try {{ callback.resolve({{ status: "failed", message: "桥接已重新连接" }}); }} catch {{}}
    }});
  }}
  window.__codexSessionDeleteCallbacks = new Map();
  const bridgeCapability = {capability};
  let hostToken = null;
  window.__codexSessionDeleteSeq = Number.isFinite(window.__codexSessionDeleteSeq)
    ? window.__codexSessionDeleteSeq
    : 0;
  window.__codexPlusBridgeHealth = window.__codexPlusBridgeHealth || {{}};
  window.__codexPlusBridgeHealth.lastInjectionAt = Date.now();
  window.__codexSessionDeleteResolve = (id, result) => {{
    const callback = window.__codexSessionDeleteCallbacks.get(id);
    if (!callback) return;
    window.__codexSessionDeleteCallbacks.delete(id);
    callback.resolve(result);
  }};
  window.__codexSessionDeleteReject = (id, message) => {{
    const callback = window.__codexSessionDeleteCallbacks.get(id);
    if (!callback) return;
    window.__codexSessionDeleteCallbacks.delete(id);
    callback.resolve({{ status: "failed", message }});
  }};
  window.__codexSessionDeleteBridge = (path, payload, authorization, requestedKind) => new Promise((resolve, reject) => {{
    const body = payload && typeof payload === "object" && !Array.isArray(payload)
      ? {{ ...payload }}
      : {{ value: payload }};
    const kind = requestedKind || body.__codexPlusBridgeKind;
    if (kind !== "extension" && kind !== "host") {{
      reject(new Error("桥接请求缺少调用方类型"));
      return;
    }}
    if ((kind === "host" || kind === "extension") && authorization !== hostToken && authorization !== bridgeCapability) {{
      reject(new Error("桥接请求未通过宿主授权"));
      return;
    }}
    const id = String(++window.__codexSessionDeleteSeq);
    window.__codexSessionDeleteCallbacks.set(id, {{ resolve }});
    body.__codexPlusBridgeKind = kind;
    body["{capability_field}"] = bridgeCapability;
    window.{binding_name}(JSON.stringify({{ id, path, payload: body }}));
  }});
  Object.defineProperty(window.__codexSessionDeleteBridge, "{host_token_registration}", {{
    configurable: true,
    value(token) {{
      if (hostToken !== null || (typeof token !== "object" && typeof token !== "function") || token === null) return false;
      hostToken = token;
      return true;
    }},
  }});
}})();
"#,
        capability_field = BRIDGE_CAPABILITY_FIELD,
        host_token_registration = BRIDGE_HOST_TOKEN_REGISTRATION,
        capability = serde_json::to_string(capability).expect("bridge capability is valid JSON"),
    )
}

pub fn bridge_capability_for_target(target: &str) -> Option<String> {
    BRIDGE_CAPABILITIES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(target)
        .cloned()
}

fn publish_bridge_capability(target: &str, capability: &str) {
    BRIDGE_CAPABILITIES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(target.to_string(), capability.to_string());
}

fn release_bridge_capability(target: &str, capability: &str) {
    let mut capabilities = BRIDGE_CAPABILITIES
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if capabilities
        .get(target)
        .is_some_and(|current| current == capability)
    {
        capabilities.remove(target);
    }
}

pub fn bridge_health_check_script() -> &'static str {
    r#"
(() => {
  // The renderer heartbeat records real bridge results. Reading this state
  // keeps the watchdog probe synchronous and cannot create a duplicate call.
  const bridge = window.__codexSessionDeleteBridge;
  const health = window.__codexPlusBridgeHealth;
  if (typeof bridge !== "function" || !health) return false;
  // 窗口隐藏时 Chromium 会把后台定时器钳到约每分钟一次，心跳时间戳必然过期。
  // 此时桥接对象仍在，不判定失效，避免看门狗按失败阈值每分钟重注入整份脚本
  // （issue #2330）。
  // 必须放在 bridge/health 存在性检查之后：页面重载后真丢桥时仍要能修复。
  if (typeof document !== "undefined" && document.visibilityState === "hidden") return true;
  const now = Date.now();
  const lastSuccessAt = Number(health.lastSuccessAt) || 0;
  const lastInjectionAt = Number(health.lastInjectionAt) || 0;
  const lastAttemptAt = Number(health.lastAttemptAt) || 0;
  const failures = Number(health.failures) || 0;
  if (lastInjectionAt > 0 && now - lastInjectionAt <= 5000) return true;
  if (lastSuccessAt > 0 && now - lastSuccessAt <= 15000) return true;
  // 连续失败且超过 15 秒没有一次成功：CDP 连接可能已经断了。此时不能只看
  // lastAttemptAt——挂死的 bridge 会一直“尝试”却永远不成功，心跳尝试反而
  // 会让看门狗永不重注入。重注入会把挂起的 resolver 统一 resolve 掉。
  if (failures >= 3 && (lastSuccessAt === 0 || now - lastSuccessAt > 15000)) return false;
  // 页面忙碌时状态请求会超时，但心跳仍在调用桥接。最近一次尝试也算活着，
  // 避免看门狗把整份脚本反复注入并触发整页刷新。
  return lastAttemptAt > 0 && now - lastAttemptAt <= 15000;
})()
"#
}

#[cfg(test)]
mod native_quota_settings_tests {
    use super::native_quota_settings_from;
    use crate::settings::{BackendSettings, RelayMode, RelayProfile};

    fn relay(id: &str, mode: RelayMode, mix: bool) -> RelayProfile {
        RelayProfile {
            id: id.to_string(),
            relay_mode: mode,
            official_mix_api_key: mix,
            api_key: "sk-secret".to_string(),
            ..RelayProfile::default()
        }
    }

    /// 独立门禁要按聚合成员判断，所以带上当前聚合的成员；Key 一类的字段不能进页面。
    #[test]
    fn active_aggregate_members_are_sent_without_secrets() {
        let mut settings = BackendSettings {
            relay_profiles_enabled: true,
            relay_profiles: vec![
                relay("agg", RelayMode::Aggregate, false),
                relay("login", RelayMode::Official, false),
                relay("api", RelayMode::PureApi, false),
            ],
            active_relay_id: "agg".to_string(),
            ..BackendSettings::default()
        };
        settings.aggregate_relay_profiles = vec![
            serde_json::from_value(serde_json::json!({
                "id": "agg", "name": "聚合",
                "members": [{"relayId": "login", "weight": 1}, {"relayId": "api", "weight": 1}],
                "defaultRelayId": "login"
            }))
            .unwrap(),
        ];
        let payload = native_quota_settings_from(&settings);
        let ids: Vec<&str> = payload["relayProfiles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|profile| profile["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["agg", "login", "api"]);
        assert_eq!(
            payload["aggregateRelayProfiles"][0]["members"][1]["relayId"],
            "api"
        );
        assert!(!payload.to_string().contains("sk-secret"), "{payload}");

        settings.active_relay_id = "login".to_string();
        let payload = native_quota_settings_from(&settings);
        assert_eq!(payload["relayProfiles"].as_array().unwrap().len(), 1);
        assert!(
            payload["aggregateRelayProfiles"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

#[cfg(test)]
mod bridge_health_script_tests {
    use super::bridge_health_check_script;

    /// 桥接挂死时 `lastAttemptAt` 仍会被心跳刷新；健康判定必须让「连续失败 +
    /// 长时间没有成功」优先于「最近尝试过」，否则看门狗永远不会重注入。
    #[test]
    fn repeated_failures_without_success_are_unhealthy() {
        let script = bridge_health_check_script();
        let failures_guard = script
            .find("failures >= 3")
            .expect("健康脚本应包含连续失败判定");
        let attempt_fallback = script
            .find("lastAttemptAt > 0")
            .expect("健康脚本应保留最近尝试兜底");
        assert!(
            failures_guard < attempt_fallback,
            "连续失败判定必须在 lastAttemptAt 兜底之前生效"
        );
    }
}

pub async fn evaluate_script(websocket_url: &str, script: &str) -> anyhow::Result<Value> {
    evaluate_script_with_await_promise(websocket_url, script, false).await
}

/// 拓展 `/cdp/evaluate` 专用。对象和数组必须按值返回，否则 CDP 只给 objectId。
pub async fn evaluate_script_return_by_value(
    websocket_url: &str,
    script: &str,
) -> anyhow::Result<Value> {
    let socket = connect_cdp_websocket(websocket_url).await?;
    let mut session = CdpSession::new(socket);
    let response = session
        .send_command(
            1,
            "Runtime.evaluate",
            runtime_evaluate_params_return_by_value(script),
        )
        .await?;
    ensure_runtime_evaluate_succeeded(response)
}

pub async fn evaluate_script_with_await_promise(
    websocket_url: &str,
    script: &str,
    await_promise: bool,
) -> anyhow::Result<Value> {
    evaluate_script_with_await_promise_timeout(
        websocket_url,
        script,
        await_promise,
        CDP_COMMAND_TIMEOUT,
    )
    .await
}

pub(crate) async fn evaluate_script_with_await_promise_timeout(
    websocket_url: &str,
    script: &str,
    await_promise: bool,
    timeout: Duration,
) -> anyhow::Result<Value> {
    let socket = connect_cdp_websocket(websocket_url).await?;
    let mut session = CdpSession::new(socket);
    let response = session
        .send_command_with_timeout(
            1,
            "Runtime.evaluate",
            runtime_evaluate_params_with_await_promise(script, await_promise),
            timeout,
        )
        .await?;
    ensure_runtime_evaluate_succeeded(response)
}

/// 同上，但自定截止时间：页面里要等用户操作（拓展弹框提问）时，默认的 5 秒不够。
pub async fn evaluate_script_with_timeout(
    websocket_url: &str,
    script: &str,
    timeout: Duration,
) -> anyhow::Result<Value> {
    evaluate_script_with_await_promise_timeout(websocket_url, script, true, timeout).await
}

pub fn capture_screenshot_params() -> Value {
    json!({
        "format": "png",
        "fromSurface": true,
        "captureBeyondViewport": false,
    })
}

pub async fn send_cdp_command(
    websocket_url: &str,
    method: &str,
    params: Value,
) -> anyhow::Result<Value> {
    let socket = connect_cdp_websocket(websocket_url).await?;
    let mut session = CdpSession::new(socket);
    session
        .send_command(next_message_id(), method, params)
        .await
}

pub async fn capture_page_screenshot(
    websocket_url: &str,
    output_path: &Path,
) -> anyhow::Result<u64> {
    let response = send_cdp_command(
        websocket_url,
        "Page.captureScreenshot",
        capture_screenshot_params(),
    )
    .await?;
    let encoded = response
        .get("result")
        .and_then(|result| result.get("data"))
        .and_then(Value::as_str)
        .filter(|data| !data.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Page.captureScreenshot returned no image data"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .context("failed to decode screenshot PNG")?;
    if !bytes.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]) {
        bail!("Page.captureScreenshot returned invalid PNG data");
    }
    crate::settings::atomic_write(output_path, &bytes)
        .with_context(|| format!("failed to save screenshot {}", output_path.display()))?;
    Ok(bytes.len() as u64)
}

pub async fn run_periodic_evaluations<F>(
    websocket_url: &str,
    period: Duration,
    mut next_expression: F,
) -> anyhow::Result<()>
where
    F: FnMut() -> anyhow::Result<Option<String>>,
{
    let socket = connect_cdp_websocket(websocket_url).await?;
    let mut session = CdpSession::new(socket);
    let mut interval = tokio::time::interval(period);
    loop {
        interval.tick().await;
        let Some(expression) = next_expression()? else {
            return Ok(());
        };
        let response = session
            .send_command(
                next_message_id(),
                "Runtime.evaluate",
                runtime_evaluate_params(&expression),
            )
            .await?;
        let response = ensure_runtime_evaluate_succeeded(response)?;
        if runtime_evaluate_result_is_false(&response) {
            bail!("periodic Runtime.evaluate reported unavailable capability");
        }
    }
}

pub async fn add_script_to_new_documents(
    websocket_url: &str,
    script: &str,
) -> anyhow::Result<Value> {
    let socket = connect_cdp_websocket(websocket_url).await?;
    let mut session = CdpSession::new(socket);
    session
        .send_command(
            1,
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": script }),
        )
        .await
}

/// 独立模式复用增强模式的 Query 发布逻辑；CDP 只响应设置请求，不轮询页面。
const NATIVE_QUOTA_SETTINGS_BINDING: &str = "codexPlusNativeQuotaSettings";

fn native_quota_settings() -> Value {
    let Ok(settings) = crate::settings::SettingsStore::default().load() else {
        return Value::Null;
    };
    native_quota_settings_from(&settings)
}

/// 只传额度策略必需字段，不能把 Key、configContents 或 authContents 放进页面。
/// 当前是聚合供应商时带上它的成员（同样只有模式与是否混入 Key），独立门禁和增强模式按同一标准判断。
fn native_quota_settings_from(settings: &crate::settings::BackendSettings) -> Value {
    let policy = |profile: &crate::settings::RelayProfile| {
        json!({
            "id": profile.id,
            "relayMode": profile.relay_mode,
            "officialMixApiKey": profile.official_mix_api_key,
        })
    };
    let profile = settings.active_relay_profile();
    let mut relay_profiles = vec![policy(&profile)];
    let mut aggregates = Vec::new();
    if let Some(aggregate) = settings.active_aggregate_relay_profile() {
        for member in &aggregate.members {
            if let Some(found) = settings
                .relay_profiles
                .iter()
                .find(|candidate| candidate.id == member.relay_id && candidate.id != profile.id)
            {
                relay_profiles.push(policy(found));
            }
        }
        let members: Vec<Value> = aggregate
            .members
            .iter()
            .map(|member| json!({ "relayId": member.relay_id }))
            .collect();
        aggregates.push(json!({ "id": aggregate.id, "members": members }));
    }
    json!({
        "codexAppStandaloneQuotaUnlock": settings.codex_app_standalone_quota_unlock,
        "relayProfilesEnabled": settings.relay_profiles_enabled,
        "activeRelayId": profile.id,
        "activeAggregateRelayId": settings.active_aggregate_relay_id,
        "relayProfiles": relay_profiles,
        "aggregateRelayProfiles": aggregates,
    })
}

fn native_quota_bootstrap_script() -> String {
    format!(
        "{}\n{}",
        crate::assets::api_quota_gate_script(),
        r#"
(() => {
  if (window.__codexPlusNativeQuotaBootstrap) {
    window.__codexPlusNativeQuotaBootstrap.request();
    return;
  }
  let sequence = 0;
  let timer = null;
  let disposed = false;
  // 已有策略时绝不清空：拿不到设置就沿用上一份，避免冷启动 / 重启窗口里被写回官方额度锁。
  let received = false;
  const request = () => state.request();
  const visible = () => {
    if (document.visibilityState === "visible") state.request();
  };
  const state = {
    request() {
      if (disposed) return;
      const seq = ++sequence;
      clearTimeout(timer);
      timer = setTimeout(() => {
        if (seq === sequence && !received) window.__codexPlusApiQuotaGate.installNative(null);
      }, 5000);
      try {
        window.codexPlusNativeQuotaSettings(JSON.stringify({ sequence: seq }));
      } catch {
        clearTimeout(timer);
        if (!received) window.__codexPlusApiQuotaGate.installNative(null);
      }
    },
    accept(seq, settings) {
      if (disposed || seq !== sequence) return;
      clearTimeout(timer);
      received = true;
      window.__codexPlusApiQuotaGate.installNative(settings);
    },
    // 只由管理器显式停止时调用；连接闪断不再触发这里，页面策略不会被打回官方额度锁。
    dispose() {
      disposed = true;
      sequence += 1;
      clearTimeout(timer);
      window.removeEventListener("focus", request);
      document.removeEventListener("visibilitychange", visible);
      document.removeEventListener("DOMContentLoaded", request);
      window.__codexPlusNativeQuotaRuntime?.update(null);
      delete window.__codexPlusNativeQuotaBootstrap;
    },
  };
  window.__codexPlusNativeQuotaBootstrap = state;
  window.addEventListener("focus", request);
  document.addEventListener("visibilitychange", visible);
  document.addEventListener("DOMContentLoaded", request, { once: true });
  state.request();
})();
"#,
    )
}

pub async fn supervise_isolated_api_quota_gate(
    debug_port: u16,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut retry_delay = std::time::Duration::from_millis(500);
    loop {
        if *shutdown.borrow() || shutdown.has_changed().is_err() {
            return;
        }
        match install_isolated_api_quota_gate_session(debug_port, shutdown.clone()).await {
            Ok(()) => {
                retry_delay = std::time::Duration::from_millis(500);
            }
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "bridge.native_quota_gate_retry",
                    json!({ "debug_port": debug_port, "error": error.to_string() }),
                );
            }
        }
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => return,
            _ = tokio::time::sleep(retry_delay) => {}
        }
        if retry_delay < std::time::Duration::from_secs(5) {
            retry_delay = retry_delay
                .saturating_mul(2)
                .min(std::time::Duration::from_secs(5));
        }
    }
}

async fn install_isolated_api_quota_gate_session(
    debug_port: u16,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let websocket_url = tokio::select! {
        biased;
        _ = shutdown.wait_for(|stop| *stop) => return Ok(()),
        result = async {
            let targets = crate::cdp::list_targets(debug_port).await?;
            let target = crate::cdp::pick_injectable_codex_page_target(&targets)?;
            target.web_socket_debugger_url.clone()
                .ok_or_else(|| anyhow::anyhow!("selected CDP target has no websocket URL"))
        } => result?,
    };
    install_isolated_api_quota_gate_target_url(&websocket_url, shutdown).await
}

pub async fn install_isolated_api_quota_gate(websocket_url: &str) -> anyhow::Result<()> {
    let (_shutdown, receiver) = tokio::sync::watch::channel(false);
    install_isolated_api_quota_gate_target_url(websocket_url, receiver).await
}

async fn install_isolated_api_quota_gate_target_url(
    websocket_url: &str,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let socket = tokio::select! {
        biased;
        _ = shutdown.wait_for(|stop| *stop) => return Ok(()),
        result = connect_cdp_websocket(websocket_url) => result?,
    };
    let mut session = CdpSession::new(socket);
    let mut registered_scripts = Vec::new();
    let mut binding_added = false;
    let mut pending_registration = None;
    let result = tokio::select! {
        biased;
        _ = shutdown.wait_for(|stop| *stop) => Ok(()),
        result = async {
            // 先 Page.enable：下面登记的新文档脚本只有本连接启用了 Page 域，页面刷新后才会执行（见 install_bridge）。
            // 不发的话刷新后的页面里没有额度策略，而这条连接并不会因刷新而断开重装，发送键就一直锁着。
            session.send_command(next_message_id(), "Page.enable", json!({})).await?;
            session.send_command(next_message_id(), "Runtime.enable", json!({})).await?;
            binding_added = true;
            session.send_command(
                next_message_id(), "Runtime.addBinding",
                json!({ "name": NATIVE_QUOTA_SETTINGS_BINDING }),
            ).await?;
            let script = native_quota_bootstrap_script();
            let registration_id = next_message_id();
            pending_registration = Some(registration_id);
            let registration = session.send_command(
                registration_id, "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": script }),
            ).await?;
            let identifier = registration.pointer("/result/identifier")
                .and_then(Value::as_str)
                .context("native quota new-document script was not registered")?
                .to_string();
            registered_scripts.push(identifier);
            pending_registration = None;
            let initialized = session.send_command(
                next_message_id(), "Runtime.evaluate", runtime_evaluate_params(&script),
            ).await?;
            ensure_runtime_evaluate_succeeded(initialized)?;
            serve_native_quota_settings(&mut session).await
        } => result,
    };
    // 会话结束（取消 / 页面重建 / 重连）只回收本会话登记的脚本与 binding，不再向页面下发
    // dispose()：一次闪断就把已解锁的发送键打回官方额度锁，正是「装好能用、用一会儿又锁住」的来源。
    // 页面里的策略会随新会话的注入重新握手覆盖，最坏情况也只是沿用上一份（见 bootstrap 的 received）。
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        if let Some(id) = pending_registration {
            if let Ok(Ok(reply)) = tokio::time::timeout(
                Duration::from_millis(500),
                session.wait_for_id(id, "Page.addScriptToEvaluateOnNewDocument".to_string()),
            )
            .await
            {
                if let Some(identifier) =
                    reply.pointer("/result/identifier").and_then(Value::as_str)
                {
                    registered_scripts.push(identifier.to_string());
                }
            }
        }
        session.remove_registered_scripts(&registered_scripts).await;
        if binding_added {
            let _ = session
                .send_command_without_wait(
                    next_message_id(),
                    "Runtime.removeBinding",
                    json!({ "name": NATIVE_QUOTA_SETTINGS_BINDING }),
                )
                .await;
        }
        session.close().await;
    })
    .await;
    result
}

async fn serve_native_quota_settings<S>(session: &mut CdpSession<S>) -> anyhow::Result<()>
where
    S: SinkExt<Message>
        + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin
        + Send,
    <S as futures_util::Sink<Message>>::Error: std::error::Error + Send + Sync + 'static,
{
    loop {
        // send_command 等待响应时收到的 binding 事件也必须处理。
        while let Some(event) = session.binding_calls.pop_front() {
            if event.pointer("/params/name").and_then(Value::as_str)
                != Some(NATIVE_QUOTA_SETTINGS_BINDING)
            {
                continue;
            }
            let Some(context_id) = event
                .pointer("/params/executionContextId")
                .and_then(Value::as_u64)
            else {
                continue;
            };
            let Some(payload) = event.pointer("/params/payload").and_then(Value::as_str) else {
                continue;
            };
            let Ok(payload) = serde_json::from_str::<Value>(payload) else {
                continue;
            };
            let Some(sequence) = payload.get("sequence").and_then(Value::as_u64) else {
                continue;
            };
            let expression = format!(
                "window.__codexPlusNativeQuotaBootstrap?.accept({}, {})",
                sequence,
                native_quota_settings(),
            );
            let mut params = runtime_evaluate_params(&expression);
            params["contextId"] = json!(context_id);
            // 导航可能销毁发起请求的上下文；其下一份文档会重新请求。
            let _ = session
                .send_command(next_message_id(), "Runtime.evaluate", params)
                .await;
        }
        if session.next_message().await?.is_none() {
            return Ok(());
        }
    }
}

/// issue #2177：AppServerRequestClient 在 Codex 26.908+ 被藏进模块闭包且不再导出，
/// 渲染层扫描无法触达，直接改写 dispatcher 又会撞上不可写的 RPC stub。
/// 分两段接管：渲染层用纯文本定位算出 sendRequest 的断点坐标并放到
/// `window.__codexPlusAppServerClientCapture`；这里用独立 CDP 会话按坐标下
/// 条件断点（`!window.__codexPlusAppServerClientClass`），命中时把类构造器挂到
/// `window.__codexPlusAppServerClientClass`，渲染层再对原型套用与旧版实例补丁
/// 一致的请求逻辑。条件断点保证页面重载后自动重新捕获、正常路径零暂停。
pub fn app_server_client_capture_condition() -> &'static str {
    "!window.__codexPlusAppServerClientClass"
}

pub fn app_server_client_capture_probe_script() -> &'static str {
    "JSON.stringify(window.__codexPlusAppServerClientCapture || null)"
}

pub fn parse_app_server_client_capture_location(value: &Value) -> Option<(String, u32, u32)> {
    let text = value.as_str()?;
    let parsed: Value = serde_json::from_str(text).ok()?;
    let url_regex = parsed.get("urlRegex")?.as_str()?.to_string();
    if url_regex.is_empty() {
        return None;
    }
    let line_number = parsed.get("lineNumber")?.as_u64()?;
    let column_number = parsed.get("columnNumber")?.as_u64()?;
    if line_number > u32::MAX as u64 || column_number > u32::MAX as u64 {
        return None;
    }
    Some((url_regex, line_number as u32, column_number as u32))
}

/// 与渲染层 `codexAppServerClientCaptureMarker` / `Anchor` 相同（00-prelude.js）。
const APP_SERVER_CLIENT_CAPTURE_MARKER: &str =
    "AppServerRequestClient is missing a message dispatcher";
const APP_SERVER_CLIENT_CAPTURE_ANCHOR: &str = "async sendRequest(";
/// 记录的资产脚本上限；新版 Codex 一页通常加载一两百个，按需 chunk 再多也够用。
const PARSED_ASSET_SCRIPT_LIMIT: usize = 16_384;
/// 渲染层迟迟报不出坐标时，改由调试器按内容找（#3052）：先给渲染层一点时间，之后定期重试，
/// 因为类所在的按需 chunk 可能还没加载。
const APP_SERVER_CLIENT_DEBUGGER_LOCATE_AFTER: Duration = Duration::from_secs(8);
const APP_SERVER_CLIENT_DEBUGGER_LOCATE_INTERVAL: Duration = Duration::from_secs(15);
const APP_SERVER_CLIENT_DEBUGGER_SEARCH_TIMEOUT: Duration = Duration::from_secs(5);
const APP_SERVER_CLIENT_DEBUGGER_SOURCE_TIMEOUT: Duration = Duration::from_secs(15);

fn is_codex_asset_script_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or("");
    path.contains("/assets/") && path.ends_with(".js")
}

/// 按 JS 正则字面量转义，与渲染层 `hit.url.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")` 一致。
fn escape_js_regex(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        if ".*+?^${}()|[]\\".contains(ch) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// 在脚本源码里找 `AppServerRequestClient.sendRequest` 方法体的 `{`，返回 V8 断点坐标
/// （行号从 0 起，列按 UTF-16 计）。规则与渲染层 `locateCodexAppServerClientBreakpoint` 相同。
pub fn locate_app_server_client_send_request(source: &str) -> Option<(u32, u32)> {
    let marker = source.find(APP_SERVER_CLIENT_CAPTURE_MARKER)?;
    let anchor = source[..marker].rfind(APP_SERVER_CLIENT_CAPTURE_ANCHOR)?;
    // 渲染层按 UTF-16 距离判 220，这里按字节；锚点和标记之间是 ASCII 代码，两者一致。
    if marker - anchor > 220 {
        return None;
    }
    let brace = anchor + source[anchor..].find('{')?;
    let before = &source[..brace];
    let line = before.bytes().filter(|byte| *byte == b'\n').count();
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let column: usize = before[line_start..].chars().map(char::len_utf16).sum();
    Some((u32::try_from(line).ok()?, u32::try_from(column).ok()?))
}

/// 渲染层只能看到入口脚本：新版 Codex 走 `app://` 协议，资源计时里没有记录，
/// 类所在的按需 chunk 永远进不了候选（#3052）。调试器的 `scriptParsed` 能列出所有已加载脚本，
/// 逐个按标记文本搜，命中后算出与渲染层相同格式的坐标。没找到时关掉调试器，下次重新 enable 会重放全部脚本。
async fn locate_app_server_client_via_debugger<S>(
    session: &mut CdpSession<S>,
    generation: &BridgeGeneration,
) -> anyhow::Result<Option<(String, u32, u32)>>
where
    S: SinkExt<Message>
        + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin
        + Send,
    <S as futures_util::Sink<Message>>::Error: std::error::Error + Send + Sync + 'static,
{
    session.parsed_asset_scripts.clear();
    if !enable_app_server_client_capture_debugger(
        session,
        generation,
        APP_SERVER_CLIENT_CAPTURE_ENABLE_TIMEOUT,
        APP_SERVER_CLIENT_CAPTURE_ENABLE_RETRY_DELAY,
    )
    .await?
    {
        return Ok(None);
    }
    let scripts = std::mem::take(&mut session.parsed_asset_scripts);
    let mut found = None;
    // 类在按需加载的大 chunk 里，通常排在入口脚本之后，倒着搜更快命中。
    for (script_id, url) in scripts.iter().rev() {
        if !bridge_generation_is_current(generation) {
            break;
        }
        let Ok(reply) = session
            .send_command_with_timeout(
                next_message_id(),
                "Debugger.searchInContent",
                json!({ "scriptId": script_id, "query": APP_SERVER_CLIENT_CAPTURE_MARKER }),
                APP_SERVER_CLIENT_DEBUGGER_SEARCH_TIMEOUT,
            )
            .await
        else {
            continue;
        };
        if reply
            .pointer("/result/result")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        {
            continue;
        }
        let Ok(source) = session
            .send_command_with_timeout(
                next_message_id(),
                "Debugger.getScriptSource",
                json!({ "scriptId": script_id }),
                APP_SERVER_CLIENT_DEBUGGER_SOURCE_TIMEOUT,
            )
            .await
        else {
            continue;
        };
        let Some(text) = source
            .pointer("/result/scriptSource")
            .and_then(Value::as_str)
        else {
            continue;
        };
        if let Some((line, column)) = locate_app_server_client_send_request(text) {
            found = Some((url.clone(), line, column));
            break;
        }
    }
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "bridge.app_server_client_debugger_locate",
        json!({
            "scripts": scripts.len(),
            "found": found.is_some(),
            "asset": found.as_ref().map(|(url, _, _)| url.rsplit('/').next().unwrap_or("").to_string()),
        }),
    );
    if found.is_none() {
        let _ = session
            .send_command_with_timeout(
                next_message_id(),
                "Debugger.disable",
                json!({}),
                APP_SERVER_CLIENT_CAPTURE_CLEANUP_TIMEOUT,
            )
            .await;
    }
    Ok(found.map(|(url, line, column)| (escape_js_regex(&url), line, column)))
}

const APP_SERVER_CLIENT_CAPTURE_LOCATION_TIMEOUT: Duration = Duration::from_secs(90);
const APP_SERVER_CLIENT_CAPTURE_LOCATION_POLL: Duration = Duration::from_secs(2);
const APP_SERVER_CLIENT_CAPTURE_WATCH_CAP: Duration = Duration::from_secs(8 * 60 * 60);
// Debugger.enable 冷启动时要枚举大型 bundle，仅放宽抓取会话，不改变普通 CDP 命令。
const APP_SERVER_CLIENT_CAPTURE_ENABLE_TIMEOUT: Duration = Duration::from_secs(15);
const APP_SERVER_CLIENT_CAPTURE_ENABLE_ATTEMPTS: usize = 3;
const APP_SERVER_CLIENT_CAPTURE_ENABLE_RETRY_DELAY: Duration = Duration::from_secs(2);
const APP_SERVER_CLIENT_CAPTURE_ON_CALL_FRAME: &str = "(()=>{try{const ctor=this.constructor;if(typeof ctor!=='function'||ctor===Object||ctor===Function)return false;if(typeof ctor.prototype?.sendRequest!=='function'&&typeof this.sendRequest!=='function')return false;window.__codexPlusAppServerClientClass=ctor;try{window.__codexPlusModelCatalogRuntime?.installAppServerClientPrototypePatch?.()}catch{}return window.__codexPlusAppServerClientClass===ctor}catch{return false}})()";
const APP_SERVER_CLIENT_CAPTURE_COMMAND_TIMEOUT: Duration = Duration::from_secs(1);
const APP_SERVER_CLIENT_CAPTURE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

async fn wait_for_stale_bridge_generation(generation: &BridgeGeneration) {
    while bridge_generation_is_current(generation) {
        tokio::time::sleep(BRIDGE_GENERATION_POLL_INTERVAL).await;
    }
}

async fn enable_app_server_client_capture_debugger<S>(
    session: &mut CdpSession<S>,
    generation: &BridgeGeneration,
    timeout: Duration,
    retry_delay: Duration,
) -> anyhow::Result<bool>
where
    S: SinkExt<Message>
        + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin
        + Send,
    <S as futures_util::Sink<Message>>::Error: std::error::Error + Send + Sync + 'static,
{
    for attempt in 1..=APP_SERVER_CLIENT_CAPTURE_ENABLE_ATTEMPTS {
        if !bridge_generation_is_current(generation) {
            return Ok(false);
        }
        let result = tokio::select! {
            result = session.send_command_with_timeout(
                next_message_id(), "Debugger.enable", json!({}), timeout
            ) => result,
            _ = wait_for_stale_bridge_generation(generation) => return Ok(false),
        };
        match result {
            Ok(_) => return Ok(bridge_generation_is_current(generation)),
            Err(error) => {
                // 协议错误/断连不能靠重复 enable 修复，只重试迟到或缺失的回包。
                if attempt == APP_SERVER_CLIENT_CAPTURE_ENABLE_ATTEMPTS
                    || !error.is::<tokio::time::error::Elapsed>()
                {
                    return Err(error);
                }
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "bridge.app_server_client_capture_enable_retry",
                    json!({ "attempt": attempt, "timeout_ms": timeout.as_millis() }),
                );
                tokio::select! {
                    _ = tokio::time::sleep(retry_delay) => {},
                    _ = wait_for_stale_bridge_generation(generation) => return Ok(false),
                }
            }
        }
    }
    Ok(false)
}

fn spawn_app_server_client_capture(websocket_url: &str, generation: BridgeGeneration) {
    spawn_app_server_client_capture_with(websocket_url, generation, false, false);
}

/// 同一桥接代际里已启动捕获（无论是桥接启动还是按需请求）的代际号。
/// 保证同一代际最多开一套 CDP Debugger，避免两套调试器在同一断点上竞争 pause/resume 把渲染页卡死（#3447）。
static ACTIVE_CAPTURE_GENERATIONS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<u64>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

fn try_claim_capture_generation(id: u64) -> bool {
    ACTIVE_CAPTURE_GENERATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(id)
}

fn release_capture_generation(id: u64) {
    ACTIVE_CAPTURE_GENERATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&id);
}

/// 拓展挂了 `codex/request` 中间件、而客户端类还没捕获时，由渲染层经内部路由请求补开捕获。
///
/// 平时捕获只在「模型白名单解锁 / 会话删除」开启时于桥接连接那一刻启动；这里复用该页面
/// 当前的桥接代际，页面重载后循环随代际退出。每个代际（含启动捕获与按需捕获）最多开一次。返回是否真的新开了。
pub fn request_app_server_client_capture(websocket_url: &str) -> bool {
    let Some(id) = CURRENT_BRIDGE_GENERATIONS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(websocket_url)
        .copied()
    else {
        return false;
    };
    if !try_claim_capture_generation(id) {
        return false;
    }
    let generation = BridgeGeneration {
        target: websocket_url.to_string(),
        id,
    };
    spawn_app_server_client_capture_with(websocket_url, generation, true, true);
    true
}

fn spawn_app_server_client_capture_with(
    websocket_url: &str,
    generation: BridgeGeneration,
    force: bool,
    already_claimed: bool,
) {
    let websocket_url = websocket_url.to_string();
    tokio::spawn(async move {
        if let Err(error) =
            run_app_server_client_capture(&websocket_url, generation, force, already_claimed).await
        {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "bridge.app_server_client_capture_failed",
                json!({ "message": format!("{error:#}") }),
            );
        }
    });
}

async fn run_app_server_client_capture(
    websocket_url: &str,
    generation: BridgeGeneration,
    force: bool,
    already_claimed: bool,
) -> anyhow::Result<()> {
    // 模型白名单解锁被拓展顶替时按「关」处理（会话删除仍可能需要捕获）。
    let settings = crate::builtin_takeover::load_effective_settings().unwrap_or_default();
    if !force && !settings.codex_app_model_whitelist_unlock && !settings.codex_app_session_delete {
        return Ok(());
    }
    // 只有确认要启动捕获时才占住该代际（开关全关时不占位，允许后续拓展按需补开）；
    // 若已被按需请求抢先占住，则直接退出，避免同一代际叠出两套 Debugger。
    if !already_claimed && !try_claim_capture_generation(generation.id) {
        return Ok(());
    }
    let socket = connect_cdp_websocket(websocket_url).await?;
    let mut session = CdpSession::new(socket);
    let native_modules = crate::native_predictions::native_modules_requested(&settings);
    let probe_script = if native_modules {
        "window.__codexPlusNativeFastAssetPatchReady===true&&['armed','patched'].includes(window.__codexPlusNativeFastPatchState)&&window.__codexPlusNativeFastCompiled!=='v1'?null:JSON.stringify(window.__codexPlusAppServerClientCapture||null)"
    } else {
        app_server_client_capture_probe_script()
    };
    // 调试器兜底也要守同一道门：原生 Fast 资产补丁就绪但还没编译好时，类所在脚本即将被替换，先别下断点。
    let debugger_locate_gate = native_modules.then_some(
        "!(window.__codexPlusNativeFastAssetPatchReady===true&&['armed','patched'].includes(window.__codexPlusNativeFastPatchState)&&window.__codexPlusNativeFastCompiled!=='v1')",
    );
    let started = tokio::time::Instant::now();
    let mut last_debugger_locate: Option<tokio::time::Instant> = None;
    let location_wait = async {
        loop {
            if !bridge_generation_is_current(&generation) {
                return None;
            }
            tokio::time::sleep(APP_SERVER_CLIENT_CAPTURE_LOCATION_POLL).await;
            if let Ok(response) = session
                .send_command(
                    next_message_id(),
                    "Runtime.evaluate",
                    runtime_evaluate_params(probe_script),
                )
                .await
            {
                if let Some(location) = response
                    .pointer("/result/result/value")
                    .and_then(Value::as_str)
                    .and_then(|text| {
                        parse_app_server_client_capture_location(&Value::String(text.to_string()))
                    })
                {
                    return Some(location);
                }
            }
            // 渲染层还给不出坐标：可能是新版产物让它看不到类所在的 chunk（#3052），由调试器按内容找。
            let now = tokio::time::Instant::now();
            let due = now.duration_since(started) >= APP_SERVER_CLIENT_DEBUGGER_LOCATE_AFTER
                && last_debugger_locate.is_none_or(|at| {
                    now.duration_since(at) >= APP_SERVER_CLIENT_DEBUGGER_LOCATE_INTERVAL
                });
            let gate_open = due
                && match debugger_locate_gate {
                    None => true,
                    Some(gate) => {
                        session
                            .send_command(
                                next_message_id(),
                                "Runtime.evaluate",
                                runtime_evaluate_params(gate),
                            )
                            .await
                            .ok()
                            .and_then(|response| {
                                response
                                    .pointer("/result/result/value")
                                    .and_then(Value::as_bool)
                            })
                            == Some(true)
                    }
                };
            if gate_open {
                last_debugger_locate = Some(now);
                match locate_app_server_client_via_debugger(&mut session, &generation).await {
                    Ok(Some(location)) => return Some(location),
                    Ok(None) => {}
                    Err(error) => {
                        let _ = crate::diagnostic_log::append_diagnostic_log(
                            "bridge.app_server_client_debugger_locate_failed",
                            json!({ "message": format!("{error:#}") }),
                        );
                    }
                }
            }
        }
    };
    let Some((url_regex, line_number, column_number)) =
        tokio::time::timeout(APP_SERVER_CLIENT_CAPTURE_LOCATION_TIMEOUT, location_wait)
            .await
            .unwrap_or(None)
    else {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "bridge.app_server_client_capture_skipped",
            json!({ "reason": "capture_location_unavailable" }),
        );
        return Ok(());
    };
    capture_app_server_client_at_location(
        &mut session,
        &generation,
        (url_regex, line_number, column_number),
        APP_SERVER_CLIENT_CAPTURE_COMMAND_TIMEOUT,
        APP_SERVER_CLIENT_CAPTURE_WATCH_CAP,
        APP_SERVER_CLIENT_CAPTURE_CLEANUP_TIMEOUT,
    )
    .await
    .map(|_| ())
}

#[derive(Default)]
struct CaptureDebuggerState {
    breakpoint_id: Option<String>,
}

fn capture_owns_pause(message: &Value, breakpoint_id: Option<&str>) -> bool {
    let Some(breakpoint_id) = breakpoint_id else {
        return false;
    };
    if message.get("method").and_then(Value::as_str) != Some("Debugger.paused") {
        return false;
    }
    let Some(hits) = message
        .pointer("/params/hitBreakpoints")
        .and_then(Value::as_array)
    else {
        return false;
    };
    // 同时命中用户/其它 debugger 的断点时，不能替它们恢复页面。
    !hits.is_empty() && hits.iter().all(|hit| hit.as_str() == Some(breakpoint_id))
}

fn breakpoint_fingerprint(id: &str) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(id.as_bytes()).into()
}

fn paused_hit_fingerprint(message: &Value) -> Option<[u8; 32]> {
    let hits = message.pointer("/params/hitBreakpoints")?.as_array()?;
    let first = hits.first()?.as_str()?;
    hits.iter()
        .all(|hit| hit.as_str() == Some(first))
        .then(|| breakpoint_fingerprint(first))
}

fn is_cdp_connection_closed_error(error: &anyhow::Error) -> bool {
    for cause in error.chain() {
        if let Some(ws) = cause.downcast_ref::<tokio_tungstenite::tungstenite::Error>() {
            match ws {
                tokio_tungstenite::tungstenite::Error::ConnectionClosed
                | tokio_tungstenite::tungstenite::Error::AlreadyClosed => return true,
                tokio_tungstenite::tungstenite::Error::Protocol(
                    tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
                ) => return true,
                tokio_tungstenite::tungstenite::Error::Io(io)
                    if matches!(
                        io.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        let text = cause.to_string();
        if text.contains("Connection reset without closing handshake")
            || text.contains("Trying to work with closed connection")
        {
            return true;
        }
    }
    false
}

async fn capture_app_server_client_at_location<S>(
    session: &mut CdpSession<S>,
    generation: &BridgeGeneration,
    location: (String, u32, u32),
    command_timeout: Duration,
    watch_cap: Duration,
    cleanup_timeout: Duration,
) -> anyhow::Result<bool>
where
    S: SinkExt<Message>
        + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin
        + Send,
    <S as futures_util::Sink<Message>>::Error: std::error::Error + Send + Sync + 'static,
{
    let mut state = CaptureDebuggerState::default();
    let mut peer_closed = false;
    let result: anyhow::Result<bool> = async {
        if !enable_app_server_client_capture_debugger(
            session, generation, APP_SERVER_CLIENT_CAPTURE_ENABLE_TIMEOUT,
            APP_SERVER_CLIENT_CAPTURE_ENABLE_RETRY_DELAY,
        ).await? { return Ok(false); }
        let (url_regex, line_number, column_number) = location;
        let breakpoint = session.send_command_with_timeout(
            next_message_id(), "Debugger.setBreakpointByUrl",
            json!({ "lineNumber": line_number, "columnNumber": column_number, "urlRegex": url_regex,
                "condition": app_server_client_capture_condition() }), command_timeout,
        ).await?;
        state.breakpoint_id = breakpoint.pointer("/result/breakpointId")
            .and_then(Value::as_str).map(str::to_string);
        anyhow::ensure!(state.breakpoint_id.is_some(), "capture breakpoint response did not contain an id");
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "bridge.app_server_client_capture_armed", json!({ "lineNumber": line_number, "columnNumber": column_number }),
        );
        let watch_deadline = tokio::time::Instant::now() + watch_cap;
        let mut captured_once = false;
        loop {
            if !bridge_generation_is_current(generation) { break; }
            let message = tokio::select! {
                message = tokio::time::timeout_at(watch_deadline, session.next_message()) => message,
                _ = wait_for_stale_bridge_generation(generation) => break,
            };
            let Ok(message) = message else { break; };
            let message = match message {
                Ok(Some(message)) => message,
                Ok(None) => {
                    peer_closed = true;
                    break;
                }
                Err(error) if is_cdp_connection_closed_error(&error) => {
                    peer_closed = true;
                    break;
                }
                Err(error) => return Err(error),
            };
            if !capture_owns_pause(&message, state.breakpoint_id.as_deref())
                || !session.current_pause_is_owned(state.breakpoint_id.as_deref()) { continue; }
            let evaluation: anyhow::Result<()> = async {
                let frame = message.pointer("/params/callFrames/0/callFrameId")
                    .and_then(Value::as_str).context("owned capture pause has no call frame")?;
                let reply = session.send_command_with_timeout(
                    next_message_id(), "Debugger.evaluateOnCallFrame",
                    json!({ "callFrameId": frame, "expression": APP_SERVER_CLIENT_CAPTURE_ON_CALL_FRAME,
                        "returnByValue": true }), command_timeout,
                ).await?;
                anyhow::ensure!(reply.pointer("/result/exceptionDetails").is_none(), "capture frame evaluation raised an exception");
                anyhow::ensure!(reply.pointer("/result/result/value").and_then(Value::as_bool) == Some(true),
                    "capture frame evaluation did not publish the app-server client class");
                Ok(())
            }.await;
            // 求值等待期间其它 debugger 可能已恢复并再次暂停；不能恢复新用户暂停。
            anyhow::ensure!(session.current_pause_is_owned(state.breakpoint_id.as_deref()),
                "owned capture pause was resumed or replaced by another debugger");
            let resume_epoch = session.pause_epoch;
            // 求值失败也要先恢复；失败结果不可冒充 captured，且不能留着页面等下一次 RPC。
            session.send_command_with_timeout(
                next_message_id(), "Debugger.resume", json!({}), command_timeout,
            ).await.context("failed to resume owned app-server capture pause")?;
            session.clear_pause_if_epoch(resume_epoch);
            evaluation?;
            if !captured_once {
                captured_once = true;
                let _ = crate::diagnostic_log::append_diagnostic_log("bridge.app_server_client_captured", json!({}));
            }
        }
        Ok(captured_once)
    }.await;
    // 页面/应用关闭导致 CDP WebSocket 已断开时，对端会话已自动释放，不再往关闭的连接发
    // `Debugger.removeBreakpoint`/`Debugger.disable`，避免误报 `capture_failed`（#3619）。
    if peer_closed {
        return result;
    }
    let cleanup = tokio::time::timeout(
        cleanup_timeout,
        cleanup_capture_debugger(
            session,
            &mut state,
            command_timeout.min(cleanup_timeout / 4),
        ),
    )
    .await
    .context("capture debugger cleanup timed out")
    .and_then(|result| result);
    // 即便安装超时尚未拿到 id，disable 与关闭本会话也会移除本会话的 debugger 状态。
    let closed = tokio::time::timeout(cleanup_timeout, session.socket.close())
        .await
        .context("capture debugger socket close timed out")
        .and_then(|result| result.context("failed to close capture debugger socket"));
    let cleanup = match (cleanup, closed) {
        (Err(cleanup), Err(closed)) => {
            Err(cleanup.context(format!("socket close also failed: {closed:#}")))
        }
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    };
    match (result, cleanup) {
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("capture cleanup also failed: {cleanup:#}")))
        }
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(captured), Ok(())) => Ok(captured),
    }
}

async fn cleanup_capture_debugger<S>(
    session: &mut CdpSession<S>,
    state: &mut CaptureDebuggerState,
    timeout: Duration,
) -> anyhow::Result<()>
where
    S: SinkExt<Message>
        + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin
        + Send,
    <S as futures_util::Sink<Message>>::Error: std::error::Error + Send + Sync + 'static,
{
    let mut errors = Vec::new();
    if let Some(id) = state.breakpoint_id.as_deref() {
        if let Err(error) = session
            .send_command_with_timeout(
                next_message_id(),
                "Debugger.removeBreakpoint",
                json!({ "breakpointId": id }),
                timeout,
            )
            .await
        {
            errors.push(format!("{error:#}"));
        }
    }
    if session.current_pause_is_owned(state.breakpoint_id.as_deref()) {
        let resume_epoch = session.pause_epoch;
        if let Err(error) = session
            .send_command_with_timeout(next_message_id(), "Debugger.resume", json!({}), timeout)
            .await
        {
            errors.push(format!("{error:#}"));
        } else {
            session.clear_pause_if_epoch(resume_epoch);
        }
    }
    // 只 disable 自己的 CDP debugger session；未知 id 时不猜测其它会话的暂停归属。
    if let Err(error) = session
        .send_command_with_timeout(next_message_id(), "Debugger.disable", json!({}), timeout)
        .await
    {
        errors.push(format!("{error:#}"));
    }
    anyhow::ensure!(
        errors.is_empty(),
        "capture debugger cleanup failed: {}",
        errors.join("; ")
    );
    Ok(())
}

pub async fn install_bridge(
    websocket_url: &str,
    binding_name: &str,
    handler: BridgeHandler,
    new_document_scripts: &[String],
) -> anyhow::Result<()> {
    let socket = connect_cdp_websocket(websocket_url).await?;
    let capability = uuid::Uuid::new_v4().to_string();
    let capability_target = websocket_url.to_string();
    publish_bridge_capability(&capability_target, &capability);
    let handler_capability = capability.clone();
    let raw_handler = handler;
    let authorized_handler: BridgeHandler = Arc::new(move |path, payload| {
        let expected = handler_capability.clone();
        let raw_handler = raw_handler.clone();
        Box::pin(async move {
            let mut payload = payload;
            let Some(object) = payload.as_object_mut() else {
                bail!("桥接请求缺少授权载荷");
            };
            let provided = object
                .remove(BRIDGE_CAPABILITY_FIELD)
                .and_then(|value| value.as_str().map(str::to_owned));
            if provided.as_deref() != Some(expected.as_str()) {
                bail!("桥接请求授权已失效");
            }
            let kind = object
                .get("__codexPlusBridgeKind")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !matches!(kind, "host" | "extension") {
                bail!("桥接请求缺少调用方类型");
            }
            raw_handler(path, payload).await
        })
    });
    let mut session = CdpSession::new(socket).with_handler(authorized_handler);
    let generation = next_bridge_generation(websocket_url);
    session = session.with_generation(generation.clone());
    let mut registered_script_ids = Vec::new();

    let install_result: anyhow::Result<()> = async {
        // 必须先 Page.enable：下面用 Page.addScriptToEvaluateOnNewDocument 登记的脚本，只有本连接启用了 Page 域，
        // 页面刷新后才会真的执行（在 Codex 26.11 的 Chromium 158 上实测：不发就不执行）。以前只在开了原生 Fast /
        // 输入预测时才发，默认设置下页面一刷新 Codex++ 的注入就整个没了，要等看门狗几秒后重新注入；
        // 拓展的 preload（要赶在 Codex 自己的脚本之前）也因此根本跑不到。
        session
            .send_command(next_message_id(), "Page.enable", json!({}))
            .await?;
        session.send_command(1, "Runtime.enable", json!({})).await?;
        session
            .send_command(2, "Runtime.removeBinding", json!({ "name": binding_name }))
            .await?;
        session
            .send_command(3, "Runtime.addBinding", json!({ "name": binding_name }))
            .await?;

        let bridge_script = build_bridge_script(binding_name, &capability);
        let response = session
            .send_command(
                4,
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": bridge_script }),
            )
            .await?;
        collect_script_identifier(&response, &mut registered_script_ids);
        let response = session
            .send_command(
                5,
                "Runtime.evaluate",
                runtime_evaluate_params(&bridge_script),
            )
            .await?;
        check_install_evaluation(response, 5)?;

        for script in new_document_scripts {
            // 单个 preload 的语法错误只登记该拓展的报错脚本，避免回滚整个桥接和其余拓展。
            let fallback = crate::extension_launch::preload_parse_failure(script);
            let script = if let Some(failure) = fallback.as_ref() {
                let compiled = session.send_command(
                    next_message_id(),
                    "Runtime.compileScript",
                    json!({ "expression": script, "sourceURL": "codex-plus-preload.js", "persistScript": false }),
                ).await?;
                if compiled.pointer("/result/exceptionDetails").is_some() { failure } else { script }
            } else {
                script
            };
            let message_id = next_message_id();
            let response = session
                .send_command(
                    message_id,
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({ "source": script }),
                )
                .await?;
            collect_script_identifier(&response, &mut registered_script_ids);
            let message_id = next_message_id();
            let response = session
                .send_command(
                    message_id,
                    "Runtime.evaluate",
                    runtime_evaluate_params(script),
                )
                .await?;
            check_install_evaluation(response, message_id)?;
        }
        Ok(())
    }
    .await;
    if let Err(error) = install_result {
        release_bridge_capability(&capability_target, &capability);
        session
            .remove_registered_scripts(&registered_script_ids)
            .await;
        session.close().await;
        return Err(error);
    }

    if !publish_bridge_generation(&generation) {
        release_bridge_capability(&capability_target, &capability);
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "bridge.generation_superseded_before_publish",
            json!({ "generation": generation.id }),
        );
        session
            .remove_registered_scripts(&registered_script_ids)
            .await;
        session.close().await;
        return Ok(());
    }
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "bridge.generation_published",
        json!({ "generation": generation.id }),
    );

    // 拓展的启动请求可以先响应，模块探测在独立的 CDP 连接上进行。
    let binding_generation = generation.clone();
    let mut pending_calls = FuturesUnordered::new();
    session.enqueue_binding_calls(&mut pending_calls);
    tokio::spawn(async move {
        let generation = binding_generation;
        loop {
            if !bridge_generation_is_current(&generation) {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "bridge.generation_superseded",
                    json!({ "generation": generation.id }),
                );
                break;
            }

            session.enqueue_binding_calls(&mut pending_calls);
            if session.flush_rejected_binding_calls().await.is_err() {
                break;
            }
            tokio::select! {
                completed = pending_calls.next(), if !pending_calls.is_empty() => {
                    let Some(completed) = completed else {
                        continue;
                    };
                    if session.finish_binding_call(completed).await.is_err() {
                        break;
                    }
                }
                message = session.next_message() => {
                    match message {
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
                // 不依赖 socket 消息也能发现 generation 过期：旧会话最多
                // 一个轮询间隔内主动退出，避免失效场景下会话无限堆积。
                _ = tokio::time::sleep(BRIDGE_GENERATION_POLL_INTERVAL) => {}
            }
        }
        session
            .remove_registered_scripts(&registered_script_ids)
            .await;
        session.close().await;
        release_bridge_capability(&capability_target, &capability);
        release_bridge_generation(&generation);
    });

    if let Err(error) = native_fast::install(websocket_url, generation.clone()).await {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "bridge.native_fast_interceptor_failed",
            json!({ "message": error.to_string() }),
        );
    }
    if bridge_generation_is_current(&generation) {
        spawn_app_server_client_capture(websocket_url, generation);
    }

    Ok(())
}

// CDP 协议成功时脚本仍可能抛异常。发布新桥接前检查，错误日志不带页面内容或堆栈。
fn check_install_evaluation(response: Value, message_id: u64) -> anyhow::Result<()> {
    anyhow::ensure!(
        ensure_runtime_evaluate_succeeded(response).is_ok(),
        "Runtime.evaluate id {message_id} raised an exception during bridge installation"
    );
    Ok(())
}

fn collect_script_identifier(response: &Value, identifiers: &mut Vec<String>) {
    if let Some(identifier) = response
        .get("result")
        .and_then(|result| result.get("identifier"))
        .and_then(Value::as_str)
        && !identifier.is_empty()
    {
        identifiers.push(identifier.to_string());
    }
}

pub fn runtime_evaluate_params(script: &str) -> Value {
    runtime_evaluate_params_with_await_promise(script, false)
}

pub fn runtime_evaluate_params_return_by_value(script: &str) -> Value {
    let mut params = runtime_evaluate_params(script);
    if let Some(object) = params.as_object_mut() {
        object.insert("returnByValue".to_string(), Value::Bool(true));
    }
    params
}

pub fn runtime_evaluate_params_with_await_promise(script: &str, await_promise: bool) -> Value {
    json!({
        "expression": script,
        "awaitPromise": await_promise,
        "allowUnsafeEvalBlockedByCSP": true,
    })
}

pub fn resolve_bridge_expression(request_id: &str, result: &Value) -> anyhow::Result<String> {
    Ok(format!(
        "window.__codexSessionDeleteResolve({}, {})",
        serde_json::to_string(request_id)?,
        serde_json::to_string(result)?,
    ))
}

pub fn reject_bridge_expression(request_id: &str, message: &str) -> anyhow::Result<String> {
    Ok(format!(
        "window.__codexSessionDeleteReject({}, {})",
        serde_json::to_string(request_id)?,
        serde_json::to_string(message)?,
    ))
}

fn cdp_websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(CDP_MAX_MESSAGE_BYTES))
        .max_frame_size(Some(CDP_MAX_MESSAGE_BYTES))
}

/// 连 CDP WebSocket（校验地址是本机调试端口）。远程控制的桌面镜像也用它。
pub(crate) async fn connect_cdp_websocket(
    websocket_url: &str,
) -> anyhow::Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
> {
    let parsed = reqwest::Url::parse(websocket_url).context("invalid CDP WebSocket URL")?;
    let port = parsed
        .port()
        .ok_or_else(|| anyhow::anyhow!("CDP WebSocket URL must include an explicit port"))?;
    crate::cdp::validate_cdp_websocket_url(websocket_url, port)?;
    let (socket, _) = tokio::time::timeout(
        CDP_CONNECT_TIMEOUT,
        connect_async_with_config(websocket_url, Some(cdp_websocket_config()), false),
    )
    .await
    .with_context(|| {
        format!(
            "timed out connecting CDP websocket after {}s",
            CDP_CONNECT_TIMEOUT.as_secs()
        )
    })?
    .context("failed to connect CDP websocket")?;

    Ok(socket)
}

struct CdpSession<S> {
    socket: S,
    responses: HashMap<u64, Value>,
    binding_calls: VecDeque<Value>,
    rejected_binding_calls: VecDeque<(String, String)>,
    fetch_requests: VecDeque<Value>,
    paused_events: VecDeque<(Value, usize, u64)>,
    paused_event_bytes: usize,
    pause_epoch: u64,
    current_pause_hit: Option<[u8; 32]>,
    /// 开着 Debugger 时收到的 Codex 资产脚本 `(scriptId, url)`，供按内容定位客户端类用（#3052）。
    parsed_asset_scripts: Vec<(String, String)>,
    handler: Option<BridgeHandler>,
    generation: Option<BridgeGeneration>,
}

impl<S> CdpSession<S>
where
    S: SinkExt<Message>
        + StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin
        + Send,
    <S as futures_util::Sink<Message>>::Error: std::error::Error + Send + Sync + 'static,
{
    fn new(socket: S) -> Self {
        Self {
            socket,
            responses: HashMap::new(),
            binding_calls: VecDeque::new(),
            rejected_binding_calls: VecDeque::new(),
            fetch_requests: VecDeque::new(),
            paused_events: VecDeque::new(),
            paused_event_bytes: 0,
            pause_epoch: 0,
            current_pause_hit: None,
            parsed_asset_scripts: Vec::new(),
            handler: None,
            generation: None,
        }
    }

    fn with_handler(mut self, handler: BridgeHandler) -> Self {
        self.handler = Some(handler);
        self
    }

    fn with_generation(mut self, generation: BridgeGeneration) -> Self {
        self.generation = Some(generation);
        self
    }

    fn is_current(&self) -> bool {
        self.generation
            .as_ref()
            .is_none_or(bridge_generation_is_current)
    }

    fn current_pause_is_owned(&self, breakpoint_id: Option<&str>) -> bool {
        breakpoint_id.is_some_and(|id| self.current_pause_hit == Some(breakpoint_fingerprint(id)))
    }

    fn clear_pause_if_epoch(&mut self, epoch: u64) {
        if self.pause_epoch == epoch {
            self.pause_epoch = self.pause_epoch.wrapping_add(1);
            self.current_pause_hit = None;
            self.paused_events.clear();
            self.paused_event_bytes = 0;
        }
    }

    async fn close(&mut self) {
        let _ = self.socket.send(Message::Close(None)).await;
        let _ = self.socket.close().await;
    }

    async fn remove_registered_scripts(&mut self, identifiers: &[String]) {
        for identifier in identifiers {
            let _ = self
                .send_command_without_wait(
                    next_message_id(),
                    "Page.removeScriptToEvaluateOnNewDocument",
                    json!({ "identifier": identifier }),
                )
                .await;
        }
    }

    async fn send_command(
        &mut self,
        message_id: u64,
        method: &str,
        params: Value,
    ) -> anyhow::Result<Value> {
        self.send_command_with_timeout(message_id, method, params, CDP_COMMAND_TIMEOUT)
            .await
    }

    async fn send_command_with_timeout(
        &mut self,
        message_id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        // 发送本身也受截止时间约束，否则暂停中的页面可能卡在写 socket 阶段。
        tokio::time::timeout(timeout, async {
            self.socket
                .send(Message::Text(
                    json!({ "id": message_id, "method": method, "params": params })
                        .to_string()
                        .into(),
                ))
                .await
                .with_context(|| format!("failed to send CDP command {method} id {message_id}"))?;
            self.wait_for_id(message_id, method.to_string()).await
        })
        .await
        .map_err(|error| {
            anyhow::Error::new(error).context(CdpCommandTimeout {
                method: method.to_string(),
                message_id,
                seconds: timeout.as_secs(),
            })
        })?
    }

    async fn send_command_without_wait(
        &mut self,
        message_id: u64,
        method: &str,
        params: Value,
    ) -> anyhow::Result<()> {
        self.socket
            .send(Message::Text(
                json!({
                    "id": message_id,
                    "method": method,
                    "params": params,
                })
                .to_string()
                .into(),
            ))
            .await
            .with_context(|| format!("failed to send CDP command {method} id {message_id}"))?;
        Ok(())
    }

    async fn wait_for_id(&mut self, message_id: u64, method: String) -> anyhow::Result<Value> {
        loop {
            if let Some(response) = self.responses.remove(&message_id) {
                return command_result(response, &method, message_id);
            }

            // 这里只读 socket，不能重新消费 deferred queue 再放回，造成自喂循环。
            let Some(message) = self.read_socket_message().await? else {
                bail!("CDP websocket closed before response for {method} id {message_id}");
            };

            if let Some(response_id) = message.get("id").and_then(Value::as_u64) {
                if response_id == message_id {
                    return command_result(message, &method, message_id);
                }
                self.responses.insert(response_id, message);
            } else if message.get("method").and_then(Value::as_str) == Some("Debugger.paused") {
                let bytes = message.to_string().len();
                anyhow::ensure!(
                    self.paused_events.len() < 8 && bytes <= 1024 * 1024 - self.paused_event_bytes,
                    "CDP paused event queue exceeded its bounded capacity"
                );
                self.paused_event_bytes += bytes;
                self.paused_events
                    .push_back((message, bytes, self.pause_epoch));
            }
        }
    }

    async fn next_message(&mut self) -> anyhow::Result<Option<Value>> {
        while let Some((message, bytes, epoch)) = self.paused_events.pop_front() {
            self.paused_event_bytes -= bytes;
            if epoch == self.pause_epoch {
                return Ok(Some(message));
            }
        }
        self.read_socket_message().await
    }

    async fn read_socket_message(&mut self) -> anyhow::Result<Option<Value>> {
        let Some(message) = self.socket.next().await else {
            return Ok(None);
        };
        let message = message.context("failed to read CDP websocket message")?;
        let Message::Text(text) = message else {
            return Ok(Some(json!({})));
        };
        let value: Value = serde_json::from_str(&text).context("failed to parse CDP message")?;

        match value.get("method").and_then(Value::as_str) {
            Some("Debugger.paused") => {
                self.pause_epoch = self.pause_epoch.wrapping_add(1);
                // 只保留断点归属的固定尺寸摘要，不保存 scope/源码或复制巨大事件。
                self.current_pause_hit = paused_hit_fingerprint(&value);
            }
            Some("Debugger.resumed") => self.clear_pause_if_epoch(self.pause_epoch),
            Some("Debugger.scriptParsed") => {
                // 只记 Codex 自己的资产脚本，且有上限：新版有上万个按需 chunk，不能无限攒。
                if let (Some(id), Some(url)) = (
                    value.pointer("/params/scriptId").and_then(Value::as_str),
                    value.pointer("/params/url").and_then(Value::as_str),
                ) {
                    if is_codex_asset_script_url(url)
                        && self.parsed_asset_scripts.len() < PARSED_ASSET_SCRIPT_LIMIT
                    {
                        self.parsed_asset_scripts
                            .push((id.to_string(), url.to_string()));
                    }
                }
            }
            _ => {}
        }

        if value.get("method").and_then(Value::as_str) == Some("Runtime.bindingCalled") {
            if self.binding_calls.len() < MAX_BRIDGE_BINDING_CALLS {
                self.binding_calls.push_back(value.clone());
            } else if let Some(request_id) = binding_call_request_id(&value)
                && self.rejected_binding_calls.len() < MAX_BRIDGE_BINDING_CALLS
            {
                self.rejected_binding_calls.push_back((
                    request_id,
                    format!("bridge binding queue exceeded limit ({MAX_BRIDGE_BINDING_CALLS})"),
                ));
            }
        }
        if value.get("method").and_then(Value::as_str) == Some("Fetch.requestPaused") {
            anyhow::ensure!(
                self.fetch_requests.len() < 32,
                "CDP Fetch event queue exceeded its bounded capacity"
            );
            self.fetch_requests.push_back(value.clone());
        }

        Ok(Some(value))
    }

    fn enqueue_binding_calls(&mut self, pending_calls: &mut FuturesUnordered<PendingBridgeCall>) {
        while let Some(message) = self.binding_calls.pop_front() {
            self.enqueue_binding_call(message, pending_calls);
        }
    }

    fn enqueue_binding_call(
        &mut self,
        message: Value,
        pending_calls: &mut FuturesUnordered<PendingBridgeCall>,
    ) {
        let Some(handler) = self.handler.clone() else {
            return;
        };

        let Some(payload_text) = message
            .get("params")
            .and_then(|params| params.get("payload"))
            .and_then(Value::as_str)
        else {
            return;
        };

        let parsed: Value = match serde_json::from_str(payload_text) {
            Ok(parsed) => parsed,
            Err(error) => {
                let Some(request_id) = extract_string_field(payload_text, "id") else {
                    return;
                };
                if pending_calls.len() >= MAX_BRIDGE_PENDING_CALLS {
                    if self.rejected_binding_calls.len() < MAX_BRIDGE_BINDING_CALLS {
                        self.rejected_binding_calls.push_back((
                            request_id,
                            format!("failed to parse bridge payload: {error}"),
                        ));
                    }
                    return;
                }
                self.enqueue_completed_binding_call(
                    request_id,
                    Err(format!("failed to parse bridge payload: {error}")),
                    pending_calls,
                );
                return;
            }
        };
        let Some(request_id) = parsed.get("id").and_then(Value::as_str).map(str::to_string) else {
            return;
        };
        if !self.is_current() {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "bridge.stale_request_dropped",
                json!({
                    "request_id": request_id,
                    "generation": self.generation.as_ref().map(|generation| generation.id)
                }),
            );
            return;
        }
        if pending_calls.len() >= MAX_BRIDGE_PENDING_CALLS {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "bridge.concurrency_limit_rejected",
                json!({
                    "request_id": request_id,
                    "pending_calls": pending_calls.len(),
                    "limit": MAX_BRIDGE_PENDING_CALLS,
                }),
            );
            if self.rejected_binding_calls.len() < MAX_BRIDGE_BINDING_CALLS {
                self.rejected_binding_calls.push_back((
                    request_id,
                    format!("bridge concurrency limit ({MAX_BRIDGE_PENDING_CALLS}) exceeded"),
                ));
            }
            return;
        }
        let path = parsed
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let payload = parsed.get("payload").cloned().unwrap_or_else(|| json!({}));
        let generation = self.generation.clone();

        pending_calls.push(Box::pin(async move {
            CompletedBridgeCall {
                request_id,
                generation,
                response: handler(path, payload)
                    .await
                    .map_err(|error| error.to_string()),
            }
        }));
    }

    fn enqueue_completed_binding_call(
        &self,
        request_id: String,
        response: Result<Value, String>,
        pending_calls: &mut FuturesUnordered<PendingBridgeCall>,
    ) {
        let generation = self.generation.clone();
        pending_calls.push(Box::pin(async move {
            CompletedBridgeCall {
                request_id,
                generation,
                response,
            }
        }));
    }

    async fn flush_rejected_binding_calls(&mut self) -> anyhow::Result<()> {
        while let Some((request_id, message)) = self.rejected_binding_calls.pop_front() {
            if !self.is_current() {
                self.rejected_binding_calls.clear();
                return Ok(());
            }
            self.reject_bridge_request(&request_id, &message).await?;
        }
        Ok(())
    }

    async fn finish_binding_call(&mut self, completed: CompletedBridgeCall) -> anyhow::Result<()> {
        if completed
            .generation
            .as_ref()
            .is_some_and(|generation| !bridge_generation_is_current(generation))
        {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "bridge.stale_response_dropped",
                json!({
                    "request_id": completed.request_id,
                    "generation": completed.generation.as_ref().map(|generation| generation.id)
                }),
            );
            return Ok(());
        }

        match completed.response {
            Ok(result) => {
                self.resolve_bridge_request(&completed.request_id, &result)
                    .await
            }
            Err(message) => {
                self.reject_bridge_request(&completed.request_id, &message)
                    .await
            }
        }
    }

    async fn resolve_bridge_request(
        &mut self,
        request_id: &str,
        result: &Value,
    ) -> anyhow::Result<()> {
        let expression = resolve_bridge_expression(request_id, result)?;
        let message_id = next_message_id();
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "bridge.resolve_start",
            json!({
                "request_id": request_id,
                "message_id": message_id,
                "result_status": result.get("status").and_then(Value::as_str).unwrap_or("")
            }),
        );
        let sent = self
            .send_command_without_wait(
                message_id,
                "Runtime.evaluate",
                runtime_evaluate_params(&expression),
            )
            .await;
        match &sent {
            Ok(_) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "bridge.resolve_ok",
                    json!({
                        "request_id": request_id,
                        "message_id": message_id
                    }),
                );
            }
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "bridge.resolve_failed",
                    json!({
                        "request_id": request_id,
                        "message_id": message_id,
                        "message": error.to_string()
                    }),
                );
            }
        }
        sent.map(|_| ())
    }

    async fn reject_bridge_request(
        &mut self,
        request_id: &str,
        message: &str,
    ) -> anyhow::Result<()> {
        let expression = reject_bridge_expression(request_id, message)?;
        let message_id = next_message_id();
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "bridge.reject_start",
            json!({
                "request_id": request_id,
                "message_id": message_id,
                "message": message
            }),
        );
        let sent = self
            .send_command_without_wait(
                message_id,
                "Runtime.evaluate",
                runtime_evaluate_params(&expression),
            )
            .await;
        match &sent {
            Ok(_) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "bridge.reject_ok",
                    json!({
                        "request_id": request_id,
                        "message_id": message_id
                    }),
                );
            }
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "bridge.reject_failed",
                    json!({
                        "request_id": request_id,
                        "message_id": message_id,
                        "error": error.to_string()
                    }),
                );
            }
        }
        sent.map(|_| ())
    }
}

fn command_result(response: Value, method: &str, message_id: u64) -> anyhow::Result<Value> {
    if let Some(error) = response.get("error") {
        // error.data 可能含 frame/scope/源码；诊断只保留协议 code 和 message。
        let code = error.get("code").and_then(Value::as_i64);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unspecified protocol error");
        bail!("CDP command {method} id {message_id} failed (code {code:?}): {message}");
    }
    Ok(response)
}

fn ensure_runtime_evaluate_succeeded(response: Value) -> anyhow::Result<Value> {
    if let Some(exception) = response
        .get("result")
        .and_then(|result| result.get("exceptionDetails"))
    {
        return Err(RuntimeEvaluateException(exception.clone()).into());
    }
    Ok(response)
}

fn runtime_evaluate_result_is_false(response: &Value) -> bool {
    response
        .get("result")
        .and_then(|result| result.get("result"))
        .and_then(|result| result.get("value"))
        .is_some_and(|value| value == false)
}

fn binding_call_request_id(message: &Value) -> Option<String> {
    let payload_text = message
        .get("params")
        .and_then(|params| params.get("payload"))
        .and_then(Value::as_str)?;
    serde_json::from_str::<Value>(payload_text)
        .ok()
        .and_then(|parsed| parsed.get("id").and_then(Value::as_str).map(str::to_string))
        .or_else(|| extract_string_field(payload_text, "id"))
}

fn extract_string_field(input: &str, field: &str) -> Option<String> {
    let needle = format!("\"{field}\"");
    let mut index = input.find(&needle)? + needle.len();
    let bytes = input.as_bytes();

    while matches!(bytes.get(index), Some(b' ' | b'\n' | b'\r' | b'\t')) {
        index += 1;
    }
    if bytes.get(index) != Some(&b':') {
        return None;
    }
    index += 1;
    while matches!(bytes.get(index), Some(b' ' | b'\n' | b'\r' | b'\t')) {
        index += 1;
    }
    if bytes.get(index) != Some(&b'"') {
        return None;
    }
    index += 1;

    let mut output = String::new();
    let mut escaped = false;
    for ch in input[index..].chars() {
        if escaped {
            output.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => return Some(output),
            _ => output.push(ch),
        }
    }

    None
}

fn next_message_id() -> u64 {
    NEXT_MESSAGE_ID.fetch_add(1, Ordering::Relaxed) + 1
}

#[cfg(test)]
mod native_quota_lifecycle_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn native_quota_bootstrap_disposal_restores_policy_and_removes_callbacks() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/inject/native-api-quota-gate.test.cjs");
        let output = std::process::Command::new("node")
            .arg(path)
            .arg(native_quota_bootstrap_script())
            .output()
            .expect("node is required for renderer tests");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn cancelled_native_quota_supervisor_does_not_connect() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let (shutdown, receiver) = tokio::sync::watch::channel(true);
        supervise_isolated_api_quota_gate(listener.local_addr().unwrap().port(), receiver).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
        drop(shutdown);
    }

    #[tokio::test]
    async fn native_quota_supervisor_cancels_pending_discovery() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(supervise_isolated_api_quota_gate(
            listener.local_addr().unwrap().port(),
            receiver,
        ));
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 2048];
        assert!(stream.read(&mut request).await.unwrap() > 0);
        shutdown.send_replace(true);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stream.read(&mut request).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn native_quota_supervisor_cancels_backoff_without_reconnecting() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(supervise_isolated_api_quota_gate(
            listener.local_addr().unwrap().port(),
            receiver,
        ));
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 2048];
        stream.read(&mut request).await.unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]")
            .await
            .unwrap();
        stream.shutdown().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        shutdown.send_replace(true);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(550), listener.accept())
                .await
                .is_err()
        );
    }

    async fn cancelled_session(cancel_at: &str) -> Vec<String> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let cancel_at = cancel_at.to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut commands = Vec::new();
            let mut cancelled = false;
            while let Some(Ok(message)) = socket.next().await {
                let Message::Text(text) = message else {
                    if matches!(message, Message::Close(_)) {
                        break;
                    }
                    continue;
                };
                let command: Value = serde_json::from_str(&text).unwrap();
                let method = command["method"].as_str().unwrap();
                commands.push(method.to_string());
                if method == cancel_at && !cancelled {
                    cancelled = true;
                    shutdown.send_replace(true);
                    if method != "Page.addScriptToEvaluateOnNewDocument" {
                        continue;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let result = if method == "Page.addScriptToEvaluateOnNewDocument" {
                    json!({ "identifier": "owned-quota-script" })
                } else {
                    if method == "Page.removeScriptToEvaluateOnNewDocument" {
                        assert_eq!(command["params"]["identifier"], "owned-quota-script");
                    }
                    if method == "Runtime.removeBinding" {
                        assert_eq!(command["params"]["name"], NATIVE_QUOTA_SETTINGS_BINDING);
                    }
                    json!({})
                };
                let reply = json!({ "id": command["id"], "result": result });
                if cancelled && method != "Page.addScriptToEvaluateOnNewDocument" {
                    continue;
                }
                if socket
                    .send(Message::Text(reply.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
                if cancel_at == "serving" && method == "Runtime.evaluate" && !cancelled {
                    cancelled = true;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    shutdown.send_replace(true);
                }
            }
            assert!(cancelled);
            commands
        });
        tokio::time::timeout(
            Duration::from_secs(3),
            install_isolated_api_quota_gate_target_url(
                &format!("ws://{address}/devtools/page/quota-lifecycle"),
                receiver,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn native_quota_cancellation_during_initialization_closes_session() {
        assert_eq!(
            cancelled_session("Runtime.enable").await,
            ["Page.enable", "Runtime.enable"]
        );
    }

    #[tokio::test]
    async fn native_quota_cancellation_recovers_in_flight_registration() {
        let commands = cancelled_session("Page.addScriptToEvaluateOnNewDocument").await;
        assert!(commands.contains(&"Page.removeScriptToEvaluateOnNewDocument".to_string()));
        assert!(commands.contains(&"Runtime.removeBinding".to_string()));
    }

    #[tokio::test]
    async fn native_quota_cancellation_removes_registered_script_and_binding() {
        let commands = cancelled_session("Runtime.evaluate").await;
        // 取消（页面重建 / 重连）只回收本会话登记的脚本与 binding，
        // 不再向页面下发 dispose()：一次闪断不能把已解锁的发送键打回官方额度锁。
        assert_eq!(
            commands,
            [
                "Page.enable",
                "Runtime.enable",
                "Runtime.addBinding",
                "Page.addScriptToEvaluateOnNewDocument",
                "Runtime.evaluate",
                "Page.removeScriptToEvaluateOnNewDocument",
                "Runtime.removeBinding",
            ]
        );
    }

    #[tokio::test]
    async fn native_quota_cancellation_never_disposes_the_page_policy() {
        for cancel_at in [
            "Runtime.enable",
            "Page.addScriptToEvaluateOnNewDocument",
            "Runtime.evaluate",
            "serving",
        ] {
            let commands = cancelled_session(cancel_at).await;
            let evaluates = commands
                .iter()
                .filter(|method| method.as_str() == "Runtime.evaluate")
                .count();
            // 初始化那一次 Runtime.evaluate 是安装；之后不允许再出现任何页面脚本调用。
            assert!(
                evaluates <= 1,
                "cancel at {cancel_at} must not evaluate page cleanup, got {commands:?}"
            );
        }
    }

    #[tokio::test]
    async fn native_quota_cancellation_while_serving_removes_script_and_binding() {
        let commands = cancelled_session("serving").await;
        assert!(commands.contains(&"Page.removeScriptToEvaluateOnNewDocument".to_string()));
        assert!(commands.contains(&"Runtime.removeBinding".to_string()));
    }
}

#[cfg(test)]
mod app_server_capture_tests {
    use super::*;

    #[derive(Clone, Copy)]
    enum CaptureCase {
        Success,
        FrameError,
        FrameException,
        ResumeError,
        Stale,
        WatchTimeout,
        InstallTimeout,
        ForeignPause,
        MixedPause,
        RemoveError,
        QueueOverflow,
        HistoricalOwnedThenForeign,
        ForeignDuringFrameEvaluation,
    }

    async fn run_capture_case(case: CaptureCase) -> (anyhow::Result<bool>, Vec<String>, bool) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let generation = next_bridge_generation(&format!("capture-lifecycle-{address}"));
        assert!(publish_bridge_generation(&generation));
        let generation_for_server = generation.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut commands = Vec::new();
            let mut owned_pause = false;
            let mut replacement = None;
            while let Some(message) = socket.next().await {
                let message = message.unwrap();
                if matches!(message, Message::Close(_)) {
                    break;
                }
                let Message::Text(text) = message else {
                    continue;
                };
                let command: Value = serde_json::from_str(&text).unwrap();
                let method = command["method"].as_str().unwrap().to_string();
                commands.push(method.clone());
                let mut result = json!({});
                let mut error = None;
                match method.as_str() {
                    "Debugger.setBreakpointByUrl" => {
                        assert_eq!(
                            command["params"]["condition"],
                            app_server_client_capture_condition()
                        );
                        if matches!(case, CaptureCase::HistoricalOwnedThenForeign) {
                            for event in [
                                json!({ "method": "Debugger.paused", "params": { "hitBreakpoints": ["capture-owned"], "callFrames": [{ "callFrameId": "old-frame" }] } }),
                                json!({ "method": "Debugger.resumed", "params": {} }),
                                json!({ "method": "Debugger.paused", "params": { "hitBreakpoints": ["user-breakpoint"], "callFrames": [{ "callFrameId": "user-frame" }] } }),
                            ] {
                                socket
                                    .send(Message::Text(event.to_string().into()))
                                    .await
                                    .unwrap();
                            }
                        } else if !matches!(
                            case,
                            CaptureCase::WatchTimeout | CaptureCase::RemoveError
                        ) {
                            let hits = match case {
                                CaptureCase::ForeignPause => json!(["user-breakpoint"]),
                                CaptureCase::MixedPause => {
                                    json!(["capture-owned", "user-breakpoint"])
                                }
                                _ => json!(["capture-owned"]),
                            };
                            owned_pause = !matches!(
                                case,
                                CaptureCase::ForeignPause | CaptureCase::MixedPause
                            );
                            let pause = json!({ "method": "Debugger.paused", "params": {
                                "hitBreakpoints": hits, "callFrames": [{ "callFrameId": "capture-frame" }]
                            }});
                            for _ in 0..if matches!(case, CaptureCase::QueueOverflow) {
                                9
                            } else {
                                1
                            } {
                                socket
                                    .send(Message::Text(pause.to_string().into()))
                                    .await
                                    .unwrap();
                            }
                        }
                        if matches!(case, CaptureCase::Stale) {
                            let next = next_bridge_generation(&generation_for_server.target);
                            assert!(publish_bridge_generation(&next));
                            replacement = Some(next);
                        }
                        if matches!(case, CaptureCase::InstallTimeout) {
                            continue;
                        }
                        result = json!({ "breakpointId": "capture-owned" });
                    }
                    "Debugger.evaluateOnCallFrame" => {
                        if matches!(case, CaptureCase::ForeignDuringFrameEvaluation) {
                            for event in [
                                json!({ "method": "Debugger.resumed", "params": {} }),
                                json!({ "method": "Debugger.paused", "params": { "hitBreakpoints": ["user-breakpoint"], "callFrames": [{ "callFrameId": "user-frame" }] } }),
                            ] {
                                socket
                                    .send(Message::Text(event.to_string().into()))
                                    .await
                                    .unwrap();
                            }
                        }
                        if !matches!(case, CaptureCase::HistoricalOwnedThenForeign) {
                            assert_eq!(command["params"]["callFrameId"], "capture-frame");
                        }
                        if matches!(
                            case,
                            CaptureCase::FrameError
                                | CaptureCase::HistoricalOwnedThenForeign
                                | CaptureCase::ForeignDuringFrameEvaluation
                        ) {
                            error = Some(
                                json!({ "code": -32000, "message": "frame unavailable", "data": {
                                "scopeChain": [{ "description": "PRIVATE_SOURCE_SENTINEL" }]
                            } }),
                            );
                        } else if matches!(case, CaptureCase::FrameException) {
                            result = json!({ "exceptionDetails": { "text": "PRIVATE_SOURCE_SENTINEL", "stackTrace": { "callFrames": [] } } });
                        } else {
                            result = json!({ "result": { "type": "boolean", "value": true } });
                        }
                    }
                    "Debugger.resume" => {
                        if matches!(case, CaptureCase::ResumeError) {
                            error = Some(json!({ "code": -32000, "message": "resume refused" }));
                        } else {
                            owned_pause = false;
                        }
                    }
                    "Debugger.removeBreakpoint" => {
                        assert_eq!(command["params"]["breakpointId"], "capture-owned");
                        if matches!(case, CaptureCase::RemoveError) {
                            error = Some(json!({ "code": -32000, "message": "remove refused" }));
                        }
                    }
                    "Debugger.disable" => {
                        owned_pause = false;
                    }
                    "Debugger.enable" => {}
                    other => panic!("unexpected capture command {other}"),
                }
                let reply = if let Some(error) = error {
                    json!({ "id": command["id"], "error": error })
                } else {
                    json!({ "id": command["id"], "result": result })
                };
                socket
                    .send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
            if let Some(replacement) = replacement {
                release_bridge_generation(&replacement);
            }
            (commands, owned_pause)
        });
        let socket =
            connect_cdp_websocket(&format!("ws://{address}/devtools/page/capture-lifecycle"))
                .await
                .unwrap();
        let mut session = CdpSession::new(socket);
        let result = capture_app_server_client_at_location(
            &mut session,
            &generation,
            ("app-bundle".to_string(), 1, 24),
            Duration::from_millis(200),
            Duration::from_millis(250),
            Duration::from_millis(1000),
        )
        .await;
        let (commands, owned_pause) = server.await.unwrap();
        release_bridge_generation(&generation);
        (result, commands, owned_pause)
    }

    #[tokio::test]
    async fn early_owned_pause_is_captured_resumed_and_cleaned_on_watch_expiry() {
        let (result, commands, paused) = run_capture_case(CaptureCase::Success).await;
        assert!(result.unwrap());
        assert!(!paused);
        assert_eq!(
            commands,
            [
                "Debugger.enable",
                "Debugger.setBreakpointByUrl",
                "Debugger.evaluateOnCallFrame",
                "Debugger.resume",
                "Debugger.removeBreakpoint",
                "Debugger.disable"
            ]
        );
    }

    #[tokio::test]
    async fn failed_frame_evaluation_still_resumes_and_does_not_echo_exception_source() {
        for case in [CaptureCase::FrameError, CaptureCase::FrameException] {
            let (result, commands, paused) = run_capture_case(case).await;
            let error = format!("{:#}", result.unwrap_err());
            assert!(!error.contains("PRIVATE_SOURCE_SENTINEL"));
            assert!(commands.contains(&"Debugger.resume".to_string()));
            assert_eq!(commands.last().unwrap(), "Debugger.disable");
            assert!(!paused);
        }
    }

    #[tokio::test]
    async fn resume_failure_is_visible_and_cleanup_disables_owned_debugger() {
        let (result, commands, paused) = run_capture_case(CaptureCase::ResumeError).await;
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("Debugger.resume"));
        assert!(error.contains("resume refused"));
        assert_eq!(
            commands
                .iter()
                .filter(|method| method.as_str() == "Debugger.resume")
                .count(),
            2
        );
        assert_eq!(commands.last().unwrap(), "Debugger.disable");
        assert!(!paused);
    }

    #[tokio::test]
    async fn stale_and_timed_out_capture_sessions_cleanup_including_unknown_breakpoint_id() {
        for case in [
            CaptureCase::Stale,
            CaptureCase::WatchTimeout,
            CaptureCase::InstallTimeout,
        ] {
            let (result, commands, paused) = run_capture_case(case).await;
            assert!(!paused);
            assert_eq!(commands.last().unwrap(), "Debugger.disable");
            if matches!(case, CaptureCase::InstallTimeout) {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("setBreakpointByUrl")
                );
                assert!(!commands.contains(&"Debugger.removeBreakpoint".to_string()));
                assert!(!commands.contains(&"Debugger.resume".to_string()));
            } else {
                assert!(!result.unwrap());
                assert!(commands.contains(&"Debugger.removeBreakpoint".to_string()));
                assert_eq!(
                    commands.contains(&"Debugger.resume".to_string()),
                    matches!(case, CaptureCase::Stale)
                );
            }
        }
    }

    #[tokio::test]
    async fn user_or_mixed_breakpoints_are_not_captured_or_resumed() {
        for case in [CaptureCase::ForeignPause, CaptureCase::MixedPause] {
            let (result, commands, _) = run_capture_case(case).await;
            assert!(!result.unwrap());
            assert!(!commands.contains(&"Debugger.evaluateOnCallFrame".to_string()));
            assert!(!commands.contains(&"Debugger.resume".to_string()));
        }
    }

    #[tokio::test]
    async fn resumed_historical_owned_pause_cannot_capture_or_resume_current_foreign_pause() {
        let (result, commands, _) = run_capture_case(CaptureCase::HistoricalOwnedThenForeign).await;
        assert!(!result.expect("已恢复的历史暂停不能触碰当前用户暂停"));
        assert!(!commands.contains(&"Debugger.evaluateOnCallFrame".to_string()));
        assert!(!commands.contains(&"Debugger.resume".to_string()));
    }

    #[tokio::test]
    async fn foreign_pause_during_frame_reply_is_not_resumed_by_handler_or_cleanup() {
        let (result, commands, _) =
            run_capture_case(CaptureCase::ForeignDuringFrameEvaluation).await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("replaced by another debugger")
        );
        assert!(commands.contains(&"Debugger.evaluateOnCallFrame".to_string()));
        assert!(!commands.contains(&"Debugger.resume".to_string()));
        assert_eq!(commands.last().unwrap(), "Debugger.disable");
    }

    #[tokio::test]
    async fn failed_breakpoint_removal_is_visible_but_does_not_skip_debugger_disable() {
        let (result, commands, paused) = run_capture_case(CaptureCase::RemoveError).await;
        assert!(format!("{:#}", result.unwrap_err()).contains("Debugger.removeBreakpoint"));
        assert_eq!(commands.last().unwrap(), "Debugger.disable");
        assert!(!paused);
    }

    #[tokio::test]
    async fn overflowing_paused_event_queue_fails_boundedly_and_cleans_our_debugger() {
        let (result, commands, paused) = run_capture_case(CaptureCase::QueueOverflow).await;
        assert!(format!("{:#}", result.unwrap_err()).contains("bounded capacity"));
        assert_eq!(commands.last().unwrap(), "Debugger.disable");
        assert!(!paused);
    }

    #[test]
    fn frame_capture_expression_has_real_javascript_success_and_exception_semantics() {
        let expression = serde_json::to_string(APP_SERVER_CLIENT_CAPTURE_ON_CALL_FRAME).unwrap();
        let script = format!(
            r#"
const assert = require('node:assert/strict');
const expression = {expression};
function run(receiver, target) {{
  globalThis.window = target;
  return function() {{ return eval(expression); }}.call(receiver);
}}
class AppServerClient {{sendRequest() {{}}}}
const published = {{}};
assert.equal(run(new AppServerClient(), published), true);
assert.equal(published.__codexPlusAppServerClientClass, AppServerClient);
const ordinary = {{}};
assert.equal(run({{sendRequest() {{}}}}, ordinary), false);
assert.equal(ordinary.__codexPlusAppServerClientClass, undefined);
class NoRequestClient {{}}
const wrongClass = {{}};
assert.equal(run(new NoRequestClient(), wrongClass), false);
assert.equal(wrongClass.__codexPlusAppServerClientClass, undefined);
class OwnRequestClient {{constructor() {{this.sendRequest = () => {{}};}}}}
const ownMethod = {{}};
assert.equal(run(new OwnRequestClient(), ownMethod), true);
assert.equal(ownMethod.__codexPlusAppServerClientClass, OwnRequestClient);
const missing = {{}};
assert.equal(run(Object.create(null), missing), false);
assert.equal(missing.__codexPlusAppServerClientClass, undefined);
const throwingConstructor = Object.defineProperty({{}}, 'constructor', {{get() {{throw Error('unavailable');}}}});
assert.equal(run(throwingConstructor, {{}}), false);
const throwingSetter = Object.defineProperty({{}}, '__codexPlusAppServerClientClass', {{set() {{throw Error('readonly');}}}});
assert.equal(run(new AppServerClient(), throwingSetter), false);
assert.equal(run(new AppServerClient(), null), false);
let patchedClass = null;
let patchCalls = 0;
const withRuntime = {{
  __codexPlusModelCatalogRuntime: {{
    installAppServerClientPrototypePatch() {{
      patchCalls += 1;
      patchedClass = withRuntime.__codexPlusAppServerClientClass;
    }},
  }},
}};
assert.equal(run(new AppServerClient(), withRuntime), true);
assert.equal(withRuntime.__codexPlusAppServerClientClass, AppServerClient);
assert.equal(patchCalls, 1);
assert.equal(patchedClass, AppServerClient);
let throwingCalls = 0;
const throwingPatch = {{
  __codexPlusModelCatalogRuntime: {{
    installAppServerClientPrototypePatch() {{
      throwingCalls += 1;
      throw Error('patch failed');
    }},
  }},
}};
assert.equal(run(new AppServerClient(), throwingPatch), true);
assert.equal(throwingPatch.__codexPlusAppServerClientClass, AppServerClient);
assert.equal(throwingCalls, 1);
"#
        );
        let output = std::process::Command::new("node")
            .arg("--eval")
            .arg(script)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn paused_event_before_breakpoint_reply_is_preserved_for_capture() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let command: Value =
                serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                    .unwrap();
            assert_eq!(command["method"], "Debugger.setBreakpointByUrl");
            for message in [
                json!({ "method": "Debugger.paused", "params": { "hitBreakpoints": ["capture-1"], "callFrames": [{ "callFrameId": "frame-1" }] } }),
                json!({ "id": command["id"], "result": { "breakpointId": "capture-1" } }),
            ] {
                socket
                    .send(Message::Text(message.to_string().into()))
                    .await
                    .unwrap();
            }
            let _ = socket.next().await;
        });
        let socket = connect_cdp_websocket(&format!("ws://{address}/devtools/page/early-pause"))
            .await
            .unwrap();
        let mut session = CdpSession::new(socket);
        let reply = session
            .send_command(1, "Debugger.setBreakpointByUrl", json!({}))
            .await
            .unwrap();
        assert_eq!(
            reply.pointer("/result/breakpointId"),
            Some(&json!("capture-1"))
        );
        let paused = tokio::time::timeout(Duration::from_millis(200), session.next_message())
            .await
            .expect("等待断点回包不能丢失已经暂停的事件")
            .unwrap()
            .unwrap();
        assert_eq!(paused["method"], "Debugger.paused");
        assert_eq!(
            paused.pointer("/params/callFrames/0/callFrameId"),
            Some(&json!("frame-1"))
        );
        session.close().await;
        server.await.unwrap();
    }

    #[test]
    fn debugger_locate_matches_renderer_coordinates() {
        // 与 locateCodexAppServerClientBreakpoint 同规则：行从 0 起、列按 UTF-16，指向方法体的 `{`。
        let source = "first line\n\
            const 中文=\"😀\";class A{async sendRequest(e,t,n){if(null==this.dispatchMessage)throw Error(\"AppServerRequestClient is missing a message dispatcher\")}}";
        let (line, column) = locate_app_server_client_send_request(source).unwrap();
        assert_eq!(line, 1);
        let second_line = source.split('\n').nth(1).unwrap();
        // 方法体的 `{` 紧跟在参数表 `)` 后面；前面的中文和 emoji 让字节列与 UTF-16 列不同。
        let brace = second_line.find("){if(null").unwrap() + 1;
        let expected: usize = second_line[..brace].chars().map(char::len_utf16).sum();
        assert_eq!(column as usize, expected);
        // 锚点离标记太远（不是同一个方法）或缺失时不能乱定位。
        let far = format!(
            "async sendRequest(){{{}}}AppServerRequestClient is missing a message dispatcher",
            "x".repeat(300)
        );
        assert_eq!(locate_app_server_client_send_request(&far), None);
        assert_eq!(
            locate_app_server_client_send_request("no marker here"),
            None
        );
    }

    #[test]
    fn debugger_locate_helpers_escape_urls_and_filter_assets() {
        assert_eq!(
            escape_js_regex("app://-/assets/async/739301.37a39f26d6.js"),
            "app://-/assets/async/739301\\.37a39f26d6\\.js"
        );
        assert_eq!(
            escape_js_regex("a+b(c)[d]{e}|f^g$h?i*j\\k"),
            "a\\+b\\(c\\)\\[d\\]\\{e\\}\\|f\\^g\\$h\\?i\\*j\\\\k"
        );
        assert!(is_codex_asset_script_url(
            "app://-/assets/async/739301.37a39f26d6.js"
        ));
        assert!(is_codex_asset_script_url(
            "app://-/assets/app-shared-AbC.js?v=1"
        ));
        assert!(!is_codex_asset_script_url("blob:app://-/1234"));
        assert!(!is_codex_asset_script_url("app://-/index.html"));
        assert!(!is_codex_asset_script_url(""));
    }

    /// #3052：Codex 26.1106 的类在按需 chunk 里，渲染层看不到；调试器按 scriptParsed 列出的脚本逐个搜。
    #[tokio::test]
    async fn debugger_locate_finds_client_in_lazily_loaded_chunk() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let generation = next_bridge_generation(&format!("capture-locate-{address}"));
        assert!(publish_bridge_generation(&generation));
        let chunk_source = "x\nclass C{async sendRequest(e){if(null==this.dispatchMessage)throw Error(\"AppServerRequestClient is missing a message dispatcher\")}}";
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut searched = Vec::new();
            loop {
                let Some(Ok(message)) = socket.next().await else {
                    break;
                };
                let Ok(text) = message.to_text() else { break };
                let command: Value = serde_json::from_str(text).unwrap();
                let id = command["id"].clone();
                let reply = match command["method"].as_str().unwrap() {
                    "Debugger.enable" => {
                        // 真实 Chrome 在 enable 回包之前重放已加载脚本；非资产脚本要被过滤掉。
                        for (script_id, url) in [
                            ("1", "app://-/index.html"),
                            ("2", "app://-/assets/782259.7a3e865ee5.js"),
                            ("3", "app://-/assets/async/739301.37a39f26d6.js"),
                            ("4", "blob:app://-/abcd"),
                        ] {
                            socket
                                .send(Message::Text(
                                    json!({
                                        "method": "Debugger.scriptParsed",
                                        "params": { "scriptId": script_id, "url": url }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                        }
                        json!({ "id": id, "result": { "debuggerId": "mock" } })
                    }
                    "Debugger.searchInContent" => {
                        let script_id = command["params"]["scriptId"].as_str().unwrap().to_string();
                        assert_eq!(command["params"]["query"], APP_SERVER_CLIENT_CAPTURE_MARKER);
                        searched.push(script_id.clone());
                        let matches = if script_id == "3" {
                            json!([{ "lineNumber": 1, "lineContent": "" }])
                        } else {
                            json!([])
                        };
                        json!({ "id": id, "result": { "result": matches } })
                    }
                    "Debugger.getScriptSource" => {
                        assert_eq!(command["params"]["scriptId"], "3");
                        json!({ "id": id, "result": { "scriptSource": chunk_source } })
                    }
                    other => panic!("unexpected command {other}"),
                };
                socket
                    .send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
                if command["method"] == "Debugger.getScriptSource" {
                    break;
                }
            }
            // 只搜资产脚本，倒序：按需 chunk 先于入口脚本。
            assert_eq!(searched, vec!["3".to_string()]);
        });
        let socket = connect_cdp_websocket(&format!("ws://{address}/devtools/page/capture-locate"))
            .await
            .unwrap();
        let mut session = CdpSession::new(socket);
        let location = locate_app_server_client_via_debugger(&mut session, &generation)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(location.0, "app://-/assets/async/739301\\.37a39f26d6\\.js");
        assert_eq!(
            (location.1, location.2),
            locate_app_server_client_send_request(chunk_source).unwrap()
        );
        server.await.unwrap();
        release_bridge_generation(&generation);
    }

    #[tokio::test]
    async fn capture_enable_retries_timeout_and_accepts_late_response() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let generation = next_bridge_generation(&format!("capture-retry-{address}"));
        assert!(publish_bridge_generation(&generation));
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first: Value =
                serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                    .unwrap();
            let second: Value =
                serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                    .unwrap();
            assert_eq!(first["method"], "Debugger.enable");
            assert_eq!(second["method"], "Debugger.enable");
            assert_ne!(first["id"], second["id"]);
            // 第一条回包迟到，不能误认为第二条完成，也不能阻止真正的第二条响应。
            for command in [first, second] {
                socket
                    .send(Message::Text(
                        json!({ "id": command["id"], "result": {"debuggerId": "mock"} })
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
            }
        });
        let socket = connect_cdp_websocket(&format!("ws://{address}/devtools/page/capture-retry"))
            .await
            .unwrap();
        let mut session = CdpSession::new(socket);
        assert!(
            enable_app_server_client_capture_debugger(
                &mut session,
                &generation,
                Duration::from_millis(40),
                Duration::from_millis(5),
            )
            .await
            .unwrap()
        );
        server.await.unwrap();
        release_bridge_generation(&generation);
    }

    #[tokio::test]
    async fn capture_enable_stops_after_bounded_attempts() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let generation = next_bridge_generation(&format!("capture-bounded-{address}"));
        assert!(publish_bridge_generation(&generation));
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            for _ in 0..APP_SERVER_CLIENT_CAPTURE_ENABLE_ATTEMPTS {
                let command: Value =
                    serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                        .unwrap();
                assert_eq!(command["method"], "Debugger.enable");
            }
            // 保持连接，让最后一轮以超时结束，而不是断连。
            assert!(
                tokio::time::timeout(Duration::from_millis(100), socket.next())
                    .await
                    .is_err()
            );
        });
        let socket =
            connect_cdp_websocket(&format!("ws://{address}/devtools/page/capture-bounded"))
                .await
                .unwrap();
        let mut session = CdpSession::new(socket);
        let error = enable_app_server_client_capture_debugger(
            &mut session,
            &generation,
            Duration::from_millis(20),
            Duration::from_millis(5),
        )
        .await
        .unwrap_err();
        assert!(error.is::<tokio::time::error::Elapsed>());
        server.await.unwrap();
        release_bridge_generation(&generation);
    }

    #[tokio::test]
    async fn capture_enable_does_not_retry_protocol_error() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let generation = next_bridge_generation(&format!("capture-error-{address}"));
        assert!(publish_bridge_generation(&generation));
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let command: Value =
                serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                    .unwrap();
            socket
                .send(Message::Text(
                    json!({ "id": command["id"], "error": { "code": -32000, "message": "unavailable" } })
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(100), socket.next())
                    .await
                    .is_err()
            );
        });
        let socket = connect_cdp_websocket(&format!("ws://{address}/devtools/page/capture-error"))
            .await
            .unwrap();
        let mut session = CdpSession::new(socket);
        let error = enable_app_server_client_capture_debugger(
            &mut session,
            &generation,
            Duration::from_secs(5),
            Duration::from_millis(5),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("unavailable"));
        server.await.unwrap();
        release_bridge_generation(&generation);
    }

    #[tokio::test]
    async fn capture_enable_cancels_when_generation_is_replaced() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let generation = next_bridge_generation(&format!("capture-stale-{address}"));
        assert!(publish_bridge_generation(&generation));
        let replacement = next_bridge_generation(&generation.target);
        let replacement_for_server = replacement.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let command: Value =
                serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                    .unwrap();
            assert_eq!(command["method"], "Debugger.enable");
            assert!(publish_bridge_generation(&replacement_for_server));
            // 旧会话退出前不得重发 enable 或安装断点。
            assert!(
                tokio::time::timeout(Duration::from_millis(1500), socket.next())
                    .await
                    .is_err()
            );
        });
        let socket = connect_cdp_websocket(&format!("ws://{address}/devtools/page/capture-stale"))
            .await
            .unwrap();
        let mut session = CdpSession::new(socket);
        assert!(
            !enable_app_server_client_capture_debugger(
                &mut session,
                &generation,
                Duration::from_secs(5),
                Duration::from_millis(5),
            )
            .await
            .unwrap()
        );
        server.await.unwrap();
        release_bridge_generation(&replacement);
    }
}

#[cfg(test)]
mod websocket_size_tests {
    use super::*;

    #[test]
    fn cdp_websocket_limits_fit_maximum_dictation_payload_and_remain_bounded() {
        let config = cdp_websocket_config();
        let base64_bytes = crate::dictation::MAX_AUDIO_BODY_BYTES.div_ceil(3) * 4;
        assert_eq!(config.max_message_size, Some(40 * 1024 * 1024));
        assert_eq!(config.max_frame_size, Some(40 * 1024 * 1024));
        assert!(base64_bytes + 64 * 1024 < config.max_frame_size.unwrap());
    }

    #[tokio::test]
    async fn cdp_websocket_receives_maximum_dictation_base64_in_one_frame() {
        // 仅连接本地模拟服务器，不操作真实 app 或页面。
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let base64_bytes = crate::dictation::MAX_AUDIO_BODY_BYTES.div_ceil(3) * 4;
        let payload = json!({
            "method": "Runtime.bindingCalled",
            "params": {
                "payload": json!({
                    "id": "dictation-smoke",
                    "path": "/dictation/transcribe",
                    "payload": {"audioBase64": "A".repeat(base64_bytes)}
                }).to_string()
            }
        })
        .to_string();
        let payload_bytes = payload.len();
        assert!(payload_bytes > 16 * 1024 * 1024);
        assert!(payload_bytes < CDP_MAX_MESSAGE_BYTES);
        let sender = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.send(Message::Text(payload.into())).await.unwrap();
        });
        let mut socket =
            connect_cdp_websocket(&format!("ws://{address}/devtools/page/dictation-smoke"))
                .await
                .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(15), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(received.is_text());
        assert_eq!(received.len(), payload_bytes);
        sender.await.unwrap();
    }

    #[test]
    fn capture_generation_claim_blocks_duplicate_on_demand_debugger() {
        let target = "ws://127.0.0.1:0/devtools/page/capture-dedup-test";
        let generation = next_bridge_generation(target);
        assert!(publish_bridge_generation(&generation));
        // 模拟桥接启动捕获已占住该代际，后续按需请求必须被拦截，不再叠开第二套 Debugger。
        assert!(try_claim_capture_generation(generation.id));
        assert!(!request_app_server_client_capture(target));
        assert!(!try_claim_capture_generation(generation.id));

        // 释放代际后旧记录被清理，新代际可正常占位。
        release_bridge_generation(&generation);
        let next = next_bridge_generation(target);
        assert!(publish_bridge_generation(&next));
        assert!(try_claim_capture_generation(next.id));
        release_bridge_generation(&next);
    }

    #[tokio::test]
    async fn capture_session_exits_cleanly_when_peer_resets_websocket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let target = format!("ws://{address}/devtools/page/capture-peer-reset");
        let generation = next_bridge_generation(&target);
        assert!(publish_bridge_generation(&generation));
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let id = req["id"].as_u64().unwrap();
                let method = req["method"].as_str().unwrap();
                let reply = match method {
                    "Debugger.enable" => json!({ "id": id, "result": { "debuggerId": "dbg-1" } }),
                    "Debugger.setBreakpointByUrl" => {
                        json!({ "id": id, "result": { "breakpointId": "bp-1" } })
                    }
                    other => panic!("对端断开后不应继续发送清理命令: {other}"),
                };
                socket
                    .send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
                if method == "Debugger.setBreakpointByUrl" {
                    // 模拟页面/应用直接退出，未经 closing handshake 断开 TCP 连接。
                    drop(socket);
                    break;
                }
            }
        });
        let socket = connect_cdp_websocket(&target).await.unwrap();
        let mut session = CdpSession::new(socket);
        let result = capture_app_server_client_at_location(
            &mut session,
            &generation,
            ("app-bundle".to_string(), 1, 24),
            Duration::from_millis(200),
            Duration::from_secs(2),
            Duration::from_millis(500),
        )
        .await;
        server.await.unwrap();
        release_bridge_generation(&generation);
        assert_eq!(result.unwrap(), false);
    }
}
