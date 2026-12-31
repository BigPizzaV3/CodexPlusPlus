//! 网关 OpenTelemetry OTLP/HTTP JSON 导出器（Traces + Metrics）。
//!
//! 职责：
//! - 维护 OTLP 导出配置（`OtlpSettings`）、敏感请求头脱敏与合并；
//! - 将网关 `RequestLogEntry` 序列化为符合 OTLP/HTTP JSON 1.x 规范的 Traces / Metrics 报文；
//! - 提供异步直发（`export_entry` / `test_connection`）与不阻塞请求路径的有界后台导出队列
//!   （`enqueue_request_log`）。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::request_log::{RequestLogEntry, RequestUsage};

/// 传给前端界面时敏感请求头值的脱敏占位符。
pub const HEADER_SECRET_MASK: &str = "********";
/// 默认 OpenTelemetry `service.name`。
pub const DEFAULT_SERVICE_NAME: &str = "codex-plus-gateway";
/// 默认单次 OTLP HTTP 导出超时（毫秒）。
pub const DEFAULT_TIMEOUT_MS: u64 = 5000;
/// 允许的最小导出超时（毫秒）。
pub const MIN_TIMEOUT_MS: u64 = 1000;
/// 允许的最大导出超时（毫秒）。
pub const MAX_TIMEOUT_MS: u64 = 30_000;
/// 后台异步导出队列容量；满载时直接丢弃并计入 `dropped_count`，绝不阻塞网关请求。
const QUEUE_CAPACITY: usize = 256;

fn default_service_name() -> String {
    DEFAULT_SERVICE_NAME.to_string()
}

fn default_true() -> bool {
    true
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

/// 单条自定义 OTLP HTTP 请求头（例如 `Authorization`、`X-API-Key` 等）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpHeader {
    pub key: String,
    #[serde(default)]
    pub value: String,
}

/// OpenTelemetry OTLP/HTTP JSON 导出配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpSettings {
    #[serde(default)]
    pub enabled: bool,
    /// Collector 基础地址或完整信号地址（如 `http://127.0.0.1:4318`）。
    #[serde(default)]
    pub endpoint: String,
    #[serde(default = "default_service_name")]
    pub service_name: String,
    #[serde(default = "default_true")]
    pub export_traces: bool,
    #[serde(default = "default_true")]
    pub export_metrics: bool,
    #[serde(default)]
    pub headers: Vec<OtlpHeader>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

impl Default for OtlpSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: String::new(),
            service_name: default_service_name(),
            export_traces: true,
            export_metrics: true,
            headers: Vec::new(),
            timeout_ms: default_timeout_ms(),
        }
    }
}

/// 判断请求头名称是否包含凭据敏感词。
pub fn is_sensitive_header_key(key: &str) -> bool {
    let lowered = key.trim().to_ascii_lowercase();
    ["auth", "token", "key", "secret", "cookie", "pass"]
        .iter()
        .any(|needle| lowered.contains(needle))
}

impl OtlpSettings {
    /// 与默认值完全一致时跳过序列化，保持 `gateway.json` 精简。
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// 夹紧到允许区间后的实际超时（毫秒）。
    pub fn effective_timeout_ms(&self) -> u64 {
        self.timeout_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)
    }

    /// 规范化字段：去首尾空白、补齐默认服务名、丢弃空键请求头、夹紧超时。
    pub fn normalized(&self) -> Self {
        let service_name = self.service_name.trim();
        Self {
            enabled: self.enabled,
            endpoint: self.endpoint.trim().to_string(),
            service_name: if service_name.is_empty() {
                default_service_name()
            } else {
                service_name.to_string()
            },
            export_traces: self.export_traces,
            export_metrics: self.export_metrics,
            headers: self
                .headers
                .iter()
                .filter_map(|header| {
                    let key = header.key.trim();
                    if key.is_empty() {
                        None
                    } else {
                        Some(OtlpHeader {
                            key: key.to_string(),
                            value: header.value.clone(),
                        })
                    }
                })
                .collect(),
            timeout_ms: self.effective_timeout_ms(),
        }
    }

    /// 当前配置是否具备实际发送条件。
    fn is_active(&self) -> bool {
        self.enabled
            && !self.endpoint.trim().is_empty()
            && (self.export_traces || self.export_metrics)
    }

    /// 返回适合回显到前端界面的副本：对敏感请求头的非空值统一替换为 [`HEADER_SECRET_MASK`]。
    pub fn masked_for_ui(&self) -> Self {
        let mut cloned = self.clone();
        cloned.headers = cloned
            .headers
            .into_iter()
            .map(|mut header| {
                if is_sensitive_header_key(&header.key) && !header.value.is_empty() {
                    header.value = HEADER_SECRET_MASK.to_string();
                }
                header
            })
            .collect();
        cloned
    }

    /// 保存和测试走同一校验，地址改动时要求重新输入凭据或显式删除该请求头。
    pub fn checked_merge_from_ui(existing: &Self, incoming: Self) -> anyhow::Result<Self> {
        if incoming.endpoint.trim() != existing.endpoint.trim()
            && incoming.headers.iter().any(|header| {
                !header.key.trim().is_empty() && header.value.trim() == HEADER_SECRET_MASK
            })
        {
            bail!("OTLP 地址已变更，请重新填写或删除已脱敏的请求头。");
        }
        Ok(Self::merge_from_ui(existing, incoming))
    }

    /// 只有同一地址、同名（忽略大小写）的请求头才能用 [`HEADER_SECRET_MASK`] 保留原值。
    pub fn merge_from_ui(existing: &Self, incoming: Self) -> Self {
        let endpoint = incoming.endpoint.trim().to_string();
        let service_name = {
            let trimmed = incoming.service_name.trim();
            if trimmed.is_empty() {
                default_service_name()
            } else {
                trimmed.to_string()
            }
        };
        let timeout_ms = incoming.effective_timeout_ms();
        let mut merged_headers = Vec::with_capacity(incoming.headers.len());
        for header in incoming.headers {
            let key = header.key.trim().to_string();
            if key.is_empty() {
                continue;
            }
            let value = if header.value.trim() == HEADER_SECRET_MASK {
                if endpoint != existing.endpoint.trim() {
                    continue;
                }
                match existing
                    .headers
                    .iter()
                    .find(|prev| prev.key.trim().eq_ignore_ascii_case(&key))
                {
                    Some(prev) => prev.value.clone(),
                    // 历史上不存在该头时，不把脱敏占位符当作真实凭据保存。
                    None => continue,
                }
            } else {
                header.value
            };
            merged_headers.push(OtlpHeader { key, value });
        }
        Self {
            enabled: incoming.enabled,
            endpoint,
            service_name,
            export_traces: incoming.export_traces,
            export_metrics: incoming.export_metrics,
            headers: merged_headers,
            timeout_ms,
        }
    }
}

/// 将用户输入的 OTLP Endpoint 解析为指定信号（`/v1/traces` 或 `/v1/metrics`）的完整 URL。
fn resolve_signal_url(endpoint: &str, target_suffix: &str) -> anyhow::Result<String> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        bail!("OTLP endpoint 不能为空");
    }
    let mut url = reqwest::Url::parse(trimmed)
        .with_context(|| format!("无效的 OTLP endpoint 地址：{trimmed}"))?;
    match url.scheme() {
        "http" | "https" => {}
        scheme => bail!("OTLP endpoint 仅支持 http:// 或 https:// 协议，收到：{scheme}://"),
    }
    if url.host_str().is_none() {
        bail!("OTLP endpoint 缺少主机名：{trimmed}");
    }
    let trimmed_path = url.path().trim_end_matches('/');
    let base_path = trimmed_path
        .strip_suffix("/v1/traces")
        .or_else(|| trimmed_path.strip_suffix("/v1/metrics"))
        .or_else(|| trimmed_path.strip_suffix("/v1/logs"))
        .unwrap_or(trimmed_path);
    let new_path = format!("{base_path}{target_suffix}");
    url.set_path(&new_path);
    Ok(url.to_string())
}

/// 解析 OTLP Traces 导出地址（校验 `http://` / `https://`，规范化为 `.../v1/traces`）。
pub fn traces_url(endpoint: &str) -> anyhow::Result<String> {
    resolve_signal_url(endpoint, "/v1/traces")
}

/// 解析 OTLP Metrics 导出地址（校验 `http://` / `https://`，规范化为 `.../v1/metrics`）。
pub fn metrics_url(endpoint: &str) -> anyhow::Result<String> {
    resolve_signal_url(endpoint, "/v1/metrics")
}

/// 进程内 OTLP 后台导出器的实时运行状态。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpExportStatus {
    pub enabled: bool,
    pub exported_count: u64,
    pub failed_count: u64,
    pub dropped_count: u64,
    pub last_export_at_ms: Option<u64>,
    pub last_error: Option<String>,
}

/// `test_connection` 返回的连接测试结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpTestResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub traces_sent: bool,
    pub metrics_sent: bool,
    pub message: String,
}

#[derive(Default)]
struct RuntimeMeta {
    last_export_at_ms: Option<u64>,
    last_error: Option<String>,
}

#[derive(Default)]
struct ActiveSettings {
    generation: u64,
    settings: OtlpSettings,
}

// 0 表示关闭。队列只保存代次，不复制每个请求入队时的凭据。
static ACTIVE_GENERATION: AtomicU64 = AtomicU64::new(0);
static EXPORTED_COUNT: AtomicU64 = AtomicU64::new(0);
static FAILED_COUNT: AtomicU64 = AtomicU64::new(0);
static DROPPED_COUNT: AtomicU64 = AtomicU64::new(0);
static ACTIVE_SETTINGS: OnceLock<Mutex<ActiveSettings>> = OnceLock::new();
static RUNTIME_META: OnceLock<Mutex<RuntimeMeta>> = OnceLock::new();

fn active_settings_lock() -> &'static Mutex<ActiveSettings> {
    ACTIVE_SETTINGS.get_or_init(Mutex::default)
}

fn runtime_meta_lock() -> &'static Mutex<RuntimeMeta> {
    RUNTIME_META.get_or_init(|| Mutex::new(RuntimeMeta::default()))
}

fn settings_for_job(generation: u64) -> Option<OtlpSettings> {
    let current = active_settings_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    (current.generation == generation && current.settings.is_active()).then(|| current.settings.clone())
}

/// 更新进程级 OTLP 运行配置。重复加载或只调整传输超时不改变代次。
pub fn configure(settings: &OtlpSettings) {
    let normalized = settings.normalized();
    let mut current = active_settings_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    current.settings.timeout_ms = normalized.timeout_ms;
    if current.settings != normalized {
        current.generation = current.generation.wrapping_add(1).max(1);
        current.settings = normalized;
        let active = if current.settings.is_active() { current.generation } else { 0 };
        ACTIVE_GENERATION.store(active, Ordering::Release);
    }
}

/// 查询当前进程级 OTLP 导出统计与最近一次导出结果。
pub fn status() -> OtlpExportStatus {
    let enabled = active_settings_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .settings
        .enabled;
    let meta = runtime_meta_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    OtlpExportStatus {
        enabled,
        exported_count: EXPORTED_COUNT.load(Ordering::Relaxed),
        failed_count: FAILED_COUNT.load(Ordering::Relaxed),
        dropped_count: DROPPED_COUNT.load(Ordering::Relaxed),
        last_export_at_ms: meta.last_export_at_ms,
        last_error: meta.last_error.clone(),
    }
}

/// 重置进程级 OTLP 配置与统计（仅供测试隔离使用）。
pub fn reset_status_for_tests() {
    configure(&OtlpSettings::default());
    EXPORTED_COUNT.store(0, Ordering::Relaxed);
    FAILED_COUNT.store(0, Ordering::Relaxed);
    DROPPED_COUNT.store(0, Ordering::Relaxed);
    let mut meta = runtime_meta_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    meta.last_export_at_ms = None;
    meta.last_error = None;
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// 根据 `thread_id`（若存在且非空）或 `entry.id` 派生确定性、非全零的 32 位小写十六进制 `traceId`。
pub fn derive_trace_id(entry: &RequestLogEntry) -> String {
    let seed = entry
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(entry.id.as_str());
    let mut hasher = Sha256::new();
    hasher.update(b"codex-plus-trace:");
    hasher.update(seed.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    if bytes.iter().all(|byte| *byte == 0) {
        bytes[15] = 1;
    }
    encode_hex_lower(&bytes)
}

/// 根据 `entry.id` 派生确定性、非全零的 16 位小写十六进制 `spanId`。
pub fn derive_span_id(entry: &RequestLogEntry) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"codex-plus-span:");
    hasher.update(entry.id.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    if bytes.iter().all(|byte| *byte == 0) {
        bytes[7] = 1;
    }
    encode_hex_lower(&bytes)
}

fn attr_string(key: &str, value: impl Into<String>) -> Value {
    json!({ "key": key, "value": { "stringValue": value.into() } })
}

fn attr_int(key: &str, value: i64) -> Value {
    // OTLP ProtoJSON 规范中 int64 编码为十进制字符串。
    json!({ "key": key, "value": { "intValue": value.to_string() } })
}

fn attr_double(key: &str, value: f64) -> Value {
    json!({ "key": key, "value": { "doubleValue": value } })
}

fn attr_bool(key: &str, value: bool) -> Value {
    json!({ "key": key, "value": { "boolValue": value } })
}

fn build_resource(settings: &OtlpSettings) -> Value {
    let service_name = settings.service_name.trim();
    let service_name = if service_name.is_empty() {
        DEFAULT_SERVICE_NAME
    } else {
        service_name
    };
    json!({
        "attributes": [
            attr_string("service.name", service_name),
            attr_string("service.version", env!("CARGO_PKG_VERSION")),
        ]
    })
}

fn build_scope() -> Value {
    json!({
        "name": "codex-plus-core",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

fn entry_time_nanos(entry: &RequestLogEntry) -> (String, String) {
    let start_ms = if entry.started_at_ms > 0 {
        entry.started_at_ms
    } else {
        entry.timestamp_ms
    };
    let end_ms = start_ms
        .saturating_add(entry.duration_ms)
        .max(entry.timestamp_ms);
    let start_nano = (start_ms as u128).saturating_mul(1_000_000);
    let end_nano = (end_ms as u128).saturating_mul(1_000_000);
    (start_nano.to_string(), end_nano.to_string())
}

fn entry_models_and_relay(entry: &RequestLogEntry) -> (&str, &str, &str) {
    let request_model = if entry.model.trim().is_empty() {
        entry.usage_model()
    } else {
        entry.model.trim()
    };
    let response_model = entry.usage_model();
    let relay = if !entry.relay_name.trim().is_empty() {
        entry.relay_name.trim()
    } else {
        entry.relay_id.trim()
    };
    (request_model, response_model, relay)
}

/// 构建符合 OpenTelemetry OTLP/HTTP JSON 1.x 规范的 Traces 报文（`ExportTraceServiceRequest`）。
pub fn build_traces_payload(
    settings: &OtlpSettings,
    entry: &RequestLogEntry,
    cost_usd: Option<f64>,
) -> Value {
    let (start_nano, end_nano) = entry_time_nanos(entry);
    let (request_model, response_model, relay) = entry_models_and_relay(entry);

    let mut attributes = Vec::with_capacity(18);
    if !request_model.is_empty() {
        attributes.push(attr_string("gen_ai.request.model", request_model));
    }
    if !response_model.is_empty() {
        attributes.push(attr_string("gen_ai.response.model", response_model));
    }
    attributes.push(attr_string("codex_plus.agent", entry.agent_id()));
    if !relay.is_empty() {
        attributes.push(attr_string("codex_plus.relay", relay));
    }
    if !entry.wire_api.trim().is_empty() {
        attributes.push(attr_string("codex_plus.wire_api", entry.wire_api.trim()));
    }
    if !entry.method.trim().is_empty() {
        attributes.push(attr_string("http.request.method", entry.method.trim()));
    }
    if !entry.path.trim().is_empty() {
        attributes.push(attr_string("url.path", entry.path.trim()));
    }
    attributes.push(attr_int(
        "http.response.status_code",
        i64::from(entry.status_code),
    ));

    if let Some(usage) = entry.usage.as_ref() {
        attributes.push(attr_int(
            "gen_ai.usage.input_tokens",
            usage.input_tokens.min(i64::MAX as u64) as i64,
        ));
        attributes.push(attr_int(
            "gen_ai.usage.output_tokens",
            usage.output_tokens.min(i64::MAX as u64) as i64,
        ));
        attributes.push(attr_int(
            "gen_ai.usage.cached_tokens",
            usage.cached_tokens.min(i64::MAX as u64) as i64,
        ));
        attributes.push(attr_int(
            "gen_ai.usage.reasoning_tokens",
            usage.reasoning_tokens.min(i64::MAX as u64) as i64,
        ));
    }

    if let Some(first_token_ms) = entry.first_token_ms {
        attributes.push(attr_int(
            "codex_plus.first_token_ms",
            first_token_ms.min(i64::MAX as u64) as i64,
        ));
    }
    attributes.push(attr_int("codex_plus.attempts", i64::from(entry.attempts)));
    attributes.push(attr_bool("codex_plus.stream", entry.stream));
    if let Some(thread_id) = entry
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        attributes.push(attr_string("codex_plus.thread_id", thread_id));
    }
    if let Some(cost) = cost_usd.filter(|value| value.is_finite()) {
        attributes.push(attr_double("codex_plus.cost_usd", cost));
    }

    // OTLP Span Status: 1 = OK, 2 = ERROR。
    let status = if entry.success {
        json!({ "code": 1 })
    } else {
        let message = entry
            .error
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("request failed");
        json!({ "code": 2, "message": message })
    };

    json!({
        "resourceSpans": [
            {
                "resource": build_resource(settings),
                "scopeSpans": [
                    {
                        "scope": build_scope(),
                        "spans": [
                            {
                                "traceId": derive_trace_id(entry),
                                "spanId": derive_span_id(entry),
                                "name": "gen_ai.request",
                                // SPAN_KIND_CLIENT = 3
                                "kind": 3,
                                "startTimeUnixNano": start_nano,
                                "endTimeUnixNano": end_nano,
                                "attributes": attributes,
                                "status": status,
                            }
                        ]
                    }
                ]
            }
        ]
    })
}

/// 构建符合 OpenTelemetry OTLP/HTTP JSON 1.x 规范的 Metrics 报文（`ExportMetricsServiceRequest`）。
pub fn build_metrics_payload(
    settings: &OtlpSettings,
    entry: &RequestLogEntry,
    cost_usd: Option<f64>,
) -> Value {
    let (start_nano, end_nano) = entry_time_nanos(entry);
    let (request_model, response_model, relay) = entry_models_and_relay(entry);

    let mut base_attrs = Vec::with_capacity(6);
    if !request_model.is_empty() {
        base_attrs.push(attr_string("gen_ai.request.model", request_model));
    }
    if !response_model.is_empty() {
        base_attrs.push(attr_string("gen_ai.response.model", response_model));
    }
    base_attrs.push(attr_string("codex_plus.agent", entry.agent_id()));
    if !relay.is_empty() {
        base_attrs.push(attr_string("codex_plus.relay", relay));
    }
    base_attrs.push(attr_int(
        "http.response.status_code",
        i64::from(entry.status_code),
    ));
    base_attrs.push(attr_bool("codex_plus.success", entry.success));

    let mut metrics = Vec::with_capacity(4);

    // 1. 请求计数（Delta Monotonic Sum）
    metrics.push(json!({
        "name": "gen_ai.client.request.count",
        "unit": "1",
        "sum": {
            "aggregationTemporality": 1,
            "isMonotonic": true,
            "dataPoints": [
                {
                    "startTimeUnixNano": &start_nano,
                    "timeUnixNano": &end_nano,
                    "asInt": "1",
                    "attributes": &base_attrs,
                }
            ]
        }
    }));

    // 2. 请求耗时（毫秒，Gauge）
    metrics.push(json!({
        "name": "gen_ai.client.operation.duration",
        "unit": "ms",
        "gauge": {
            "dataPoints": [
                {
                    "startTimeUnixNano": &start_nano,
                    "timeUnixNano": &end_nano,
                    "asDouble": entry.duration_ms as f64,
                    "attributes": &base_attrs,
                }
            ]
        }
    }));

    // 3. Token 用量（按 gen_ai.token.type 拆分：input / output / cached / reasoning）
    if let Some(usage) = entry.usage.as_ref() {
        let mut token_points = Vec::with_capacity(4);
        let push_token_point = |points: &mut Vec<Value>, token_type: &str, count: u64| {
            let mut attrs = base_attrs.clone();
            attrs.push(attr_string("gen_ai.token.type", token_type));
            points.push(json!({
                "startTimeUnixNano": &start_nano,
                "timeUnixNano": &end_nano,
                "asInt": count.min(i64::MAX as u64).to_string(),
                "attributes": attrs,
            }));
        };
        push_token_point(&mut token_points, "input", usage.input_tokens);
        push_token_point(&mut token_points, "output", usage.output_tokens);
        if usage.cached_tokens > 0 || usage.cached_tokens_known {
            push_token_point(&mut token_points, "cached", usage.cached_tokens);
        }
        if usage.reasoning_tokens > 0 {
            push_token_point(&mut token_points, "reasoning", usage.reasoning_tokens);
        }
        metrics.push(json!({
            "name": "gen_ai.client.token.usage",
            "unit": "{token}",
            "sum": {
                "aggregationTemporality": 1,
                "isMonotonic": true,
                "dataPoints": token_points,
            }
        }));
    }

    // 4. 可选费用（USD，Delta Monotonic Sum）
    if let Some(cost) = cost_usd.filter(|value| value.is_finite()) {
        metrics.push(json!({
            "name": "codex_plus.request.cost_usd",
            "unit": "USD",
            "sum": {
                "aggregationTemporality": 1,
                "isMonotonic": true,
                "dataPoints": [
                    {
                        "startTimeUnixNano": &start_nano,
                        "timeUnixNano": &end_nano,
                        "asDouble": cost,
                        "attributes": &base_attrs,
                    }
                ]
            }
        }));
    }

    json!({
        "resourceMetrics": [
            {
                "resource": build_resource(settings),
                "scopeMetrics": [
                    {
                        "scope": build_scope(),
                        "metrics": metrics,
                    }
                ]
            }
        ]
    })
}

fn is_loopback_url(target_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(target_url) else {
        return false;
    };
    matches!(
        url.host_str().map(str::to_ascii_lowercase).as_deref(),
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
    )
}

fn build_otlp_client(target_url: &str, timeout_ms: u64) -> anyhow::Result<reqwest::Client> {
    let total_timeout = Duration::from_millis(timeout_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS));
    let connect_timeout = Duration::from_millis(timeout_ms.clamp(MIN_TIMEOUT_MS, 5000));
    let user_agent = format!("CodexPlusPlus-OTLP/{}", env!("CARGO_PKG_VERSION"));
    // 重定向也会改变接收端，不能跟随跳转转送自定义凭据和请求记录。
    let redirect = reqwest::redirect::Policy::none();
    if is_loopback_url(target_url) {
        // 本机 Collector（如 127.0.0.1:4318）始终直连，避免被系统代理劫持。
        let builder = reqwest::Client::builder()
            .user_agent(user_agent)
            .redirect(redirect)
            .connect_timeout(connect_timeout)
            .timeout(total_timeout);
        crate::http_client::build_with_relay_proxy(builder, Some("direct"))
    } else {
        crate::http_client::proxied_client_for_url_with_redirect(
            &user_agent,
            target_url,
            connect_timeout,
            total_timeout,
            redirect,
        )
    }
}

fn build_custom_headers(headers: &[OtlpHeader]) -> anyhow::Result<HeaderMap> {
    let mut map = HeaderMap::new();
    map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    for header in headers {
        let key = header.key.trim();
        if key.is_empty() || key.eq_ignore_ascii_case("content-type") {
            continue;
        }
        let name = HeaderName::from_bytes(key.as_bytes())
            .with_context(|| format!("无效的 OTLP 请求头名称：{key}"))?;
        let value = HeaderValue::from_str(&header.value)
            .with_context(|| format!("无效的 OTLP 请求头值：{key}"))?;
        map.insert(name, value);
    }
    Ok(map)
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let truncated: String = trimmed.chars().take(max_chars).collect();
        format!("{truncated}...")
    }
}

async fn post_otlp_json(
    client: &reqwest::Client,
    url: &str,
    headers: &HeaderMap,
    payload: &Value,
    signal: &str,
) -> anyhow::Result<()> {
    let body = serde_json::to_vec(payload)
        .with_context(|| format!("序列化 OTLP {signal} 报文失败"))?;
    let response = client
        .post(url)
        .headers(headers.clone())
        .body(body)
        .send()
        .await
        .with_context(|| format!("发送 OTLP {signal} 请求失败（{url}）"))?;
    let status = response.status();
    if !status.is_success() {
        let snippet = crate::http_client::read_response_text_limited(response, 64 * 1024)
            .await
            .map(|text| truncate_text(&text, 200))
            .unwrap_or_default();
        if snippet.is_empty() {
            bail!("OTLP {signal} 导出失败：HTTP {}", status.as_u16());
        }
        bail!("OTLP {signal} 导出失败：HTTP {} ({snippet})", status.as_u16());
    }
    Ok(())
}

/// 将单条请求日志异步导出到配置的 OTLP Collector（按配置发送 Traces 和/或 Metrics）。
pub async fn export_entry(
    settings: &OtlpSettings,
    entry: &RequestLogEntry,
    cost_usd: Option<f64>,
) -> anyhow::Result<()> {
    if !settings.export_traces && !settings.export_metrics {
        return Ok(());
    }
    let trace_endpoint = if settings.export_traces {
        Some(traces_url(&settings.endpoint)?)
    } else {
        None
    };
    let metric_endpoint = if settings.export_metrics {
        Some(metrics_url(&settings.endpoint)?)
    } else {
        None
    };
    let first_url = trace_endpoint
        .as_deref()
        .or(metric_endpoint.as_deref())
        .unwrap_or_default();
    let client = build_otlp_client(first_url, settings.effective_timeout_ms())?;
    let headers = build_custom_headers(&settings.headers)?;

    if let Some(url) = trace_endpoint {
        let payload = build_traces_payload(settings, entry, cost_usd);
        post_otlp_json(&client, &url, &headers, &payload, "traces").await?;
    }
    if let Some(url) = metric_endpoint {
        let payload = build_metrics_payload(settings, entry, cost_usd);
        post_otlp_json(&client, &url, &headers, &payload, "metrics").await?;
    }
    Ok(())
}

fn synthetic_test_entry(now_ms: u64) -> RequestLogEntry {
    RequestLogEntry {
        purpose: None,
        locally_rejected: false,
        id: format!("otlp-test-{now_ms}"),
        timestamp_ms: now_ms,
        started_at_ms: now_ms.saturating_sub(12),
        duration_ms: 12,
        method: "POST".to_string(),
        path: "/v1/responses".to_string(),
        status_code: 200,
        success: true,
        stream: false,
        model: "otlp_test".to_string(),
        thread_id: Some("otlp-test-thread".to_string()),
        upstream_model: "otlp_test".to_string(),
        relay_id: "otlp_test".to_string(),
        relay_name: "OTLP Connection Test".to_string(),
        account_identity: None,
        wire_api: "responses".to_string(),
        attempts: 1,
        auto_retries: 0,
        retry_reasons: Vec::new(),
        attempt_details: Vec::new(),
        state: Some("success".to_string()),
        first_token_ms: Some(5),
        upstream_started_at_ms: None,
        estimated_output_tokens: None,
        phase: None,
        error: None,
        stream_outcome: None,
        request_body_bytes: None,
        inline_image_count: None,
        inline_image_bytes: None,
        payload_shrunk: None,
        usage: Some(RequestUsage {
            input_tokens: 10,
            output_tokens: 5,
            cached_tokens: 0,
            cached_tokens_known: true,
            cache_write_tokens: 0,
            cache_write_tokens_known: false,
            reasoning_tokens: 0,
            service_tier: None,
        }),
        context_summary: None,
        route: None,
        cache_hit_ratio: Some(0.0),
        final_response_evidence: None,
        final_response_id: None,
        agent: Some("codex".to_string()),
    }
}

/// 校验配置并发送一条合成的 `otlp_test` 测试信号，返回延迟与发送情况。
pub async fn test_connection(settings: &OtlpSettings) -> anyhow::Result<OtlpTestResult> {
    if !settings.export_traces && !settings.export_metrics {
        bail!("请至少开启 Traces 或 Metrics 导出后再测试连接");
    }
    // 提前校验 URL，避免无效地址产生误导性报错。
    if settings.export_traces {
        let _ = traces_url(&settings.endpoint)?;
    }
    if settings.export_metrics {
        let _ = metrics_url(&settings.endpoint)?;
    }
    let entry = synthetic_test_entry(now_unix_ms());
    let started = Instant::now();
    export_entry(settings, &entry, Some(0.0)).await?;
    let latency_ms = started.elapsed().as_millis() as u64;
    let message = match (settings.export_traces, settings.export_metrics) {
        (true, true) => format!("连接成功，已发送 Traces 与 Metrics 测试数据（{latency_ms} ms）"),
        (true, false) => format!("连接成功，已发送 Traces 测试数据（{latency_ms} ms）"),
        (false, true) => format!("连接成功，已发送 Metrics 测试数据（{latency_ms} ms）"),
        (false, false) => unreachable!(),
    };
    Ok(OtlpTestResult {
        ok: true,
        latency_ms,
        traces_sent: settings.export_traces,
        metrics_sent: settings.export_metrics,
        message,
    })
}

struct ExportJob {
    generation: u64,
    entry: RequestLogEntry,
    cost_usd: Option<f64>,
}

fn export_sender() -> &'static SyncSender<ExportJob> {
    static SENDER: OnceLock<SyncSender<ExportJob>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<ExportJob>(QUEUE_CAPACITY);
        let _ = std::thread::Builder::new()
            .name("codex-plus-otlp".to_string())
            .spawn(move || worker_loop(rx));
        tx
    })
}

fn worker_loop(rx: Receiver<ExportJob>) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    while let Ok(job) = rx.recv() {
        let Some(settings) = settings_for_job(job.generation) else {
            DROPPED_COUNT.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        match runtime.block_on(export_entry(&settings, &job.entry, job.cost_usd)) {
            Ok(()) => {
                EXPORTED_COUNT.fetch_add(1, Ordering::Relaxed);
                let mut meta = runtime_meta_lock()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                meta.last_export_at_ms = Some(now_unix_ms());
                meta.last_error = None;
            }
            Err(error) => {
                FAILED_COUNT.fetch_add(1, Ordering::Relaxed);
                let mut meta = runtime_meta_lock()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                meta.last_error = Some(truncate_text(&error.to_string(), 300));
            }
        }
    }
}

/// 将已完成的请求日志投递到后台 OTLP 导出队列。
///
/// - 关闭时仅做一次原子读并立即返回；
/// - 同步非阻塞，可在任意线程（包括非 tokio 上下文）安全调用；
/// - 队列满时丢弃并递增 `dropped_count`，绝不拖慢网关请求响应。
pub fn enqueue_request_log(entry: &RequestLogEntry, cost_usd: Option<f64>) {
    let generation = ACTIVE_GENERATION.load(Ordering::Acquire);
    if generation == 0 {
        return;
    }
    let job = ExportJob {
        generation,
        entry: entry.clone(),
        cost_usd,
    };
    match export_sender().try_send(job) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
            DROPPED_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }
}
