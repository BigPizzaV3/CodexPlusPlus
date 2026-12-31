//! 请求日志：按请求记录代理转发的状态、模型、重试、token 用量与缓存命中。
//!
//! 存储为 `<state dir>/request-log.jsonl`；证据采集开启时，提交后再按大小裁剪。
//! 管理器「请求日志」页通过 Tauri 命令读取。日志里不保存提示词/回复正文，
//! 只保存模型名、token 计数和错误摘要，避免把会话内容写进明文日志。

use serde::{Deserialize, Serialize};
use serde_json::Value;
#[path = "request_log_context.rs"]
mod context;
pub use context::RequestContextSummary;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const REQUEST_LOG_FILE: &str = "request-log.jsonl";
pub const FINAL_RESPONSE_EVIDENCE_V1: &str = "final-response-v1";
pub const FINAL_RESPONSE_SUPPLIER_EVIDENCE_V1: &str = "final-response-supplier-v1";
/// 日志文件达到该大小后裁剪到约一半，避免无限增长。
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
const KEEP_LOG_BYTES: u64 = 1024 * 1024;
// 采集库长时间不可写时的应急暂存，不是正常轮转或单次请求的限制。
const MAX_CAPTURE_LOG_BYTES: u64 = 128 * 1024 * 1024;

static ENTRY_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static LOG_PATH_OVERRIDE: std::sync::OnceLock<std::sync::Mutex<Option<PathBuf>>> =
    std::sync::OnceLock::new();
#[derive(Default, Deserialize, Serialize)]
struct CapturePositions {
    generation: u64,
    identity: Option<(u64, u64)>,
    committed: BTreeMap<u64, u64>,
}

impl CapturePositions {
    fn load(path: &Path) -> std::io::Result<Self> {
        let data = match std::fs::read(path.with_added_extension("captures")) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let mut state: Self = match serde_json::from_slice(&data) {
            Ok(state) => state,
            Err(_) => {
                // 损坏的 .captures 文件不能永久阻塞日志裁剪或清空；推进 generation 令旧快照失效并自愈。
                let reset = Self {
                    generation: 1,
                    ..Self::default()
                };
                let _ = reset.save(path);
                return Ok(reset);
            }
        };
        // 每个槽位由采集器持锁到退出。进程异常退出后可重新取得锁，旧进度即失效。
        for id in state.committed.keys().copied().collect::<Vec<_>>() {
            let lease = open_log_lock(path, &format!("capture-{id}"))?;
            match fs2::FileExt::try_lock_exclusive(&lease) {
                Ok(()) => {
                    // 探测取得的旧槽位可能马上在 new 中重用，不让派生进程的副本延长探测锁。
                    fs2::FileExt::unlock(&lease)?;
                    state.committed.remove(&id);
                }
                Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {}
                Err(error) => return Err(error),
            }
        }
        Ok(state)
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        crate::settings::atomic_write(&path.with_added_extension("captures"), &serde_json::to_vec(self)?)
            .map_err(std::io::Error::other)
    }

    fn invalidate(&mut self, path: &Path) -> std::io::Result<()> {
        self.generation += 1;
        for offset in self.committed.values_mut() {
            *offset = 0;
        }
        self.save(path)
    }
}

fn open_log_lock(path: &Path, suffix: &str) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
        .open(path.with_added_extension(suffix))
}

// 锁文件独立于会被原子替换的日志。固定先取进程内锁，再取路径锁。
#[doc(hidden)]
pub fn lock_request_log_file(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = open_log_lock(path, "lock")?;
    fs2::FileExt::lock_exclusive(&lock)?;
    Ok(lock)
}

static REQUEST_LOG_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[doc(hidden)]
pub fn lock_request_log() -> std::io::Result<std::sync::MutexGuard<'static, ()>> {
    REQUEST_LOG_WRITE_LOCK
        .lock()
        .map_err(|_| std::io::Error::other("request log lock poisoned"))
}

/// 采集器负责在证据提交后裁剪日志；轮转不能抢在采集器之前。
#[doc(hidden)]
pub struct RequestLogCapture {
    path: PathBuf,
    id: u64,
    _lease: std::fs::File,
}

#[cfg(unix)]
impl Drop for RequestLogCapture {
    fn drop(&mut self) {
        // 清晰结束采集器的租期。仅关闭本句柄会让 fork 时继承的副本继续持有 flock。
        let _ = fs2::FileExt::unlock(&self._lease);
    }
}

impl RequestLogCapture {
    pub fn new(path: PathBuf) -> std::io::Result<Self> {
        let _guard = lock_request_log()?;
        let _lock = lock_request_log_file(&path)?;
        let mut positions = CapturePositions::load(&path)?;
        let id = (0..).find(|id| !positions.committed.contains_key(id)).unwrap();
        let lease = open_log_lock(&path, &format!("capture-{id}"))?;
        fs2::FileExt::try_lock_exclusive(&lease)?;
        let capture = Self { path, id, _lease: lease };
        positions.committed.insert(id, 0);
        positions.save(&capture.path)?;
        Ok(capture)
    }

    /// SQLite 提交后才更新可回收位置，按所有采集器已保存的前缀裁剪。
    pub fn commit(&self, snapshot: &RequestLogSnapshot) -> std::io::Result<bool> {
        use crate::codex_sqlite::opened_file_identity;
        use std::io::{Read, Seek, SeekFrom};

        let _guard = lock_request_log()?;
        let _lock = lock_request_log_file(&self.path)?;
        let mut positions = CapturePositions::load(&self.path)?;
        if positions.generation != snapshot.generation {
            return Ok(true);
        }
        let mut file = match std::fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error),
        };
        let len = file.metadata()?.len();
        if len < snapshot.len || opened_file_identity(&file)? != snapshot.identity {
            return Ok(true);
        }
        file.seek(SeekFrom::Start(snapshot.len - snapshot.anchor.len() as u64))?;
        let mut anchor = vec![0; snapshot.anchor.len()];
        file.read_exact(&mut anchor)?;
        if anchor != snapshot.anchor {
            return Ok(true);
        }
        // 同一路径可能已被外部轮转；旧文件的提交位置不能用于新文件。
        if positions.identity != Some(snapshot.identity) {
            positions.identity = Some(snapshot.identity);
            for offset in positions.committed.values_mut() {
                *offset = 0;
            }
        }
        let offset = positions.committed.get_mut(&self.id)
            .ok_or_else(|| std::io::Error::other("missing request log capture lease"))?;
        *offset = (*offset).max(snapshot.len);
        let committed = *positions.committed.values().min().expect("registered request log capture");
        if committed > MAX_LOG_BYTES {
            let mut start = committed.min(len.saturating_sub(KEEP_LOG_BYTES));
            if len == snapshot.len {
                start = start.min(len - snapshot.anchor.len() as u64);
            }
            if start > 0 {
                positions.invalidate(&self.path)?;
                trim_request_log(&self.path, file, start, None)?;
            }
        } else if snapshot.len > MAX_LOG_BYTES {
            positions.save(&self.path)?;
        }
        // 若首批还在等其他采集器，不要每 250 ms 重放相同的 16 MiB。
        Ok(len > snapshot.read_len && (snapshot.len <= MAX_LOG_BYTES || committed > MAX_LOG_BYTES))
    }
}

/// 一次上游请求的 token 用量。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    /// 缓存数是否由上游显式提供；旧日志和缺失字段不能当作精确零值。
    #[serde(default)]
    pub cached_tokens_known: bool,
    /// 缓存写入的输入 token。Anthropic 会单独上报，其他协议缺失时保持未知。
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens_known: bool,
    #[serde(default)]
    pub reasoning_tokens: u64,
    /// 上游实际返回的服务档位（如 `priority` / `default` / `flex`，#3065）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
}

/// 部分 Chat 中转将命中数单列（#3980）。仅在命中数超过输入时才能从这两个数确定需要补加。
/// 正常的含缓存输入及已修正的历史记录再次经过这里时保持原值。
pub(crate) fn input_including_cache(input: u64, cached: u64) -> u64 {
    if cached > input {
        input.saturating_add(cached)
    } else {
        input
    }
}

impl RequestUsage {
    /// 缓存命中率（cached / input），没有输入 token 时为 None。
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        let input = input_including_cache(self.input_tokens, self.cached_tokens);
        (self.cached_tokens_known && input > 0).then(|| self.cached_tokens as f64 / input as f64)
    }
}

/// 一次被代理自动重试的上游尝试摘要（请求日志详情用）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestAttemptDetail {
    /// 第几次上游尝试（从 1 开始）。
    pub attempt: u32,
    /// 触发重试的上游错误 code（若有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// 上游错误 message（最多 200 字符）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// 本次重试前的退避等待（毫秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u64>,
}

/// 代理内部的重试/路由痕迹，随 `UpstreamProxyResponse` 交给启动器写日志。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestTrace {
    pub relay_id: String,
    pub relay_name: String,
    /// 客户端请求的模型名（聚合前缀/后缀原样）。
    pub model: String,
    /// 真正发给上游的模型名。
    pub upstream_model: String,
    /// 仅由当前内置发送链绑定；反序列化的旧 trace 不能取得此资格。
    #[serde(skip)]
    pub upstream_model_bound: bool,
    /// Chat 已在上游阶段转成 Responses。交付时仍按 Chat 的含缓存口径记账。
    #[serde(skip)]
    pub buffered_chat_usage: Option<Box<BufferedChatUsage>>,
    pub wire_api: String,
    /// 上游请求总次数（含失败切换与自动重试）。
    pub attempts: u32,
    /// 代理自动重试次数（不含成员间失败切换）。
    pub auto_retries: u32,
    /// 上游第一段输出到达的 unix 毫秒时间（用于计算首字耗时）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_output_at_ms: Option<u64>,
    /// 成功那次上游请求真正发出的 unix 毫秒时间：首字耗时里转发前的排队/重试可据此单独统计（#3267）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_started_at_ms: Option<u64>,
    #[serde(default)]
    pub retry_reasons: Vec<String>,
    /// 每次自动重试前的失败尝试摘要。
    #[serde(default)]
    pub attempt_details: Vec<RequestAttemptDetail>,
    /// 发往上游的 JSON 请求体字节数（未压缩，#3879）。只记数字。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body_bytes: Option<u64>,
    /// 请求体里内联 base64 图片的张数（没有图片时为空）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_image_count: Option<u32>,
    /// 内联图片 data URL 的总字节数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_image_bytes: Option<u64>,
    /// 上游回 413 后是否用压小的请求体重发过；没有做过 413 自救时为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_shrunk: Option<bool>,
}

/// 仅保留固定用途，不把原始任务元数据或历史消息写入日志。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RequestPurpose {
    MemoryExtract,
    MemoryConsolidation,
    ThreadTitle,
}

pub(crate) fn request_purpose(request: &Value) -> Option<RequestPurpose> {
    use RequestPurpose::*;
    match request.get("model").and_then(Value::as_str).map(str::trim) {
        Some(crate::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL) => return Some(MemoryExtract),
        Some(crate::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL) => return Some(MemoryConsolidation),
        _ => {}
    }
    let metadata = request.get("client_metadata")?;
    let nested = metadata.get("x-codex-turn-metadata");
    let parsed = nested.and_then(Value::as_str).and_then(|s| serde_json::from_str::<Value>(s).ok());
    let mut purpose = None;
    for source in [Some(metadata), parsed.as_ref().or(nested)].into_iter().flatten() {
        for key in ["turn_trigger", "thread_source", "task_type"] {
            let candidate = match source.get(key).and_then(Value::as_str).map(str::trim) {
                Some("memory_stage1" | "memory_extract") => MemoryExtract,
                Some("memory_stage2" | "memory_consolidation") => MemoryConsolidation,
                Some("thread_title") => ThreadTitle,
                _ => continue,
            };
            if purpose.is_some_and(|previous| previous != candidate) {
                return None;
            }
            purpose = Some(candidate);
        }
    }
    purpose
}

/// 管理器「请求日志」页展示的一条记录。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogEntry {
    pub id: String,
    #[serde(default)]
    pub timestamp_ms: u64,
    #[serde(default)]
    pub started_at_ms: u64,
    pub duration_ms: u64,
    pub method: String,
    pub path: String,
    pub status_code: u16,
    pub success: bool,
    pub stream: bool,
    pub model: String,
    /// Codex 的会话/线程 id（来自请求头），用于把状态条限定在当前会话。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub upstream_model: String,
    pub relay_id: String,
    pub relay_name: String,
    /// 实际发送时的登录身份摘要。账号槽位和供应商短 ID 均可复用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_identity: Option<String>,
    pub wire_api: String,
    pub attempts: u32,
    pub auto_retries: u32,
    #[serde(default)]
    pub retry_reasons: Vec<String>,
    /// 每次自动重试前的失败尝试摘要（旧日志没有该字段）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempt_details: Vec<RequestAttemptDetail>,
    /// `running` 表示请求还在进行中；旧日志没有该字段时按已完成处理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// 首字耗时（从请求开始到第一段上游输出），毫秒。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
    /// 成功那次上游请求真正发出的 unix 毫秒时间：首字耗时 - (它 - started_at_ms) 即上游真实首字（#3267）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_started_at_ms: Option<u64>,
    /// 请求进行中按流式 delta 粗估的输出 token，完成后清空并写入准确 usage。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_output_tokens: Option<u64>,
    /// 请求进行中的阶段：requesting / waiting / retrying / generating。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<RequestUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<RequestPurpose>,
    /// 只记录明确的本地拒绝，不根据错误文本、模型名或 HTTP 状态码猜测。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub locally_rejected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_summary: Option<RequestContextSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<crate::gateway::activity::RouteRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_ratio: Option<f64>,
    /// `final-response-v1`：内置 Responses 或 Chat 转换链路已写出完整成功响应，
    /// input/output/cached 均显式存在，路由与模型绑定最后一次 middleware 后发送。
    /// `final-response-supplier-v1`：同样已送达且响应 ID、路由与模型明确，但缓存计数未知。
    /// 未验证的响应改写、压缩链路不发此标记；不证明失败尝试的计费。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_response_evidence: Option<String>,
    /// 已校验并送达客户端的最终响应 ID，不是本地请求日志的 id。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_response_id: Option<String>,
    /// 网关模式下发起请求的 Agent（claude / grok）；Codex 直连代理的旧记录为空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// 发往上游的 JSON 请求体字节数（未压缩，#3879）。只记数字，不记内容。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body_bytes: Option<u64>,
    /// 请求体里内联 base64 图片的张数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_image_count: Option<u32>,
    /// 内联图片 data URL 的总字节数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_image_bytes: Option<u64>,
    /// 上游回 413 后是否用压小的请求体重发过。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_shrunk: Option<bool>,
}

impl RequestTrace {
    pub(crate) fn bind_upstream_model(&mut self, body: &Value) {
        self.upstream_model = body.get("model").and_then(Value::as_str).unwrap_or("").to_string();
        self.upstream_model_bound = !self.upstream_model.trim().is_empty();
    }
}

impl RequestLogEntry {
    /// 把请求轨迹里的请求体大小 / 内联图片 / 413 缩小重发标记拷到日志条目上（#3879）。
    /// 轨迹里没有的字段不清掉已有值。
    pub(crate) fn apply_payload_stats(&mut self, trace: &RequestTrace) {
        self.request_body_bytes = trace.request_body_bytes.or(self.request_body_bytes);
        self.inline_image_count = trace.inline_image_count.or(self.inline_image_count);
        self.inline_image_bytes = trace.inline_image_bytes.or(self.inline_image_bytes);
        self.payload_shrunk = trace.payload_shrunk.or(self.payload_shrunk);
    }

    /// 从另一条快照补上这里还没有的请求体统计。
    fn merge_payload_stats_from(&mut self, other: &RequestLogEntry) {
        self.request_body_bytes = self.request_body_bytes.or(other.request_body_bytes);
        self.inline_image_count = self.inline_image_count.or(other.inline_image_count);
        self.inline_image_bytes = self.inline_image_bytes.or(other.inline_image_bytes);
        self.payload_shrunk = self.payload_shrunk.or(other.payload_shrunk);
    }

    /// 连接失败时没有上游响应携带的 trace，保留发送前登记的最后一家及累计尝试。
    fn merge_running_attempts(&mut self, running: &Self) {
        if running.attempts > self.attempts {
            self.attempts = running.attempts;
            self.upstream_started_at_ms = running.upstream_started_at_ms;
            self.stream = running.stream;
            if !running.relay_id.is_empty() {
                self.relay_id.clone_from(&running.relay_id);
                self.relay_name.clone_from(&running.relay_name);
                self.account_identity.clone_from(&running.account_identity);
                self.upstream_model.clone_from(&running.upstream_model);
                self.wire_api.clone_from(&running.wire_api);
            }
        }
        if self.account_identity.is_none() && (self.relay_id.is_empty() || self.relay_id == running.relay_id) {
            self.account_identity.clone_from(&running.account_identity);
        }
        if running.auto_retries > self.auto_retries {
            self.auto_retries = running.auto_retries;
            let mut reasons = running.retry_reasons.clone();
            reasons.extend(self.retry_reasons.drain(..).filter(|reason| !running.retry_reasons.contains(reason)));
            self.retry_reasons = reasons;
        }
        if self.attempt_details.len() < running.attempt_details.len() {
            self.attempt_details.clone_from(&running.attempt_details);
        } else if self.attempt_details.len() == running.attempt_details.len() {
            // 同一份重试摘要从协议层返回时仍按候选内编号，保留派发时记录的跨候选序号。
            for (detail, live) in self.attempt_details.iter_mut().zip(&running.attempt_details) {
                detail.attempt = detail.attempt.max(live.attempt);
            }
        }
    }

    pub fn new_id(started_at_ms: u64) -> String {
        let sequence = ENTRY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        format!("{started_at_ms}-{sequence}")
    }

    /// 发起请求的 Agent：没写的是 Codex 直连代理的旧记录。
    pub fn agent_id(&self) -> &str {
        self.agent
            .as_deref()
            .map(str::trim)
            .filter(|agent| !agent.is_empty())
            .unwrap_or("codex")
    }

    /// 用量统计按哪个模型名记：上游实际用的优先，没有时用客户端请求的。
    pub fn usage_model(&self) -> &str {
        if self.upstream_model.trim().is_empty() {
            self.model.trim()
        } else {
            self.upstream_model.trim()
        }
    }

    fn start_time_ms(&self) -> u64 {
        if self.started_at_ms > 0 { self.started_at_ms } else { self.timestamp_ms }
    }

    /// 已完成的请求按完成时间归入用量和明细，进行中按开始时间；旧日志可能只存一个时间。
    pub(crate) fn usage_timestamp_ms(&self) -> u64 {
        if self.state.as_deref() == Some("running") || self.timestamp_ms == 0 {
            self.start_time_ms()
        } else {
            self.timestamp_ms
        }
    }

    /// 状态条等展示层用的模型名：模型 slug 前缀是创建供应商时固定的稳定路由 ID
    /// （issue #3800），供应商改名后继续展示会把旧内部 ID 当成当前供应商名。
    /// 模型 slug 前缀与 `relay_id` 一致且供应商仍在时，用请求发生时的
    /// `relay_name`（当时的显示名）替换前缀；其余情况（无供应商、名称为空、
    /// 模型不带该前缀）原样返回，绝不改写非本供应商的模型名。
    pub fn display_model(&self) -> String {
        let model = self.model.trim();
        let relay_id = self.relay_id.trim();
        let relay_name = self.relay_name.trim();
        if relay_id.is_empty() || relay_name.is_empty() {
            return model.to_string();
        }
        match model
            .strip_prefix(relay_id)
            .filter(|rest| rest.starts_with('/') && rest.len() > 1)
        {
            Some(rest) => format!("{relay_name}{rest}"),
            None => model.to_string(),
        }
    }

    /// 生图请求（生成或编辑）。
    pub fn is_image(&self) -> bool {
        self.wire_api.starts_with("image")
    }

    pub fn finish(&mut self, finished_at_ms: u64) {
        self.timestamp_ms = finished_at_ms;
        self.duration_ms = finished_at_ms.saturating_sub(self.started_at_ms);
        self.normalize_cached_input();
        self.state = Some(if self.success { "success" } else { "failed" }.to_string());
        self.estimated_output_tokens = None;
    }

    fn normalize_cached_input(&mut self) {
        if let Some(usage) = self.usage.as_mut() {
            usage.input_tokens = input_including_cache(usage.input_tokens, usage.cached_tokens);
        }
        self.cache_hit_ratio = self.usage.as_ref().and_then(RequestUsage::cache_hit_ratio);
    }
}

// 整页、增量游标和实时 tail 统一修正旧日志，不改写原文件或游标字节偏移。
fn parse_log_entry(line: &[u8]) -> serde_json::Result<RequestLogEntry> {
    let mut entry: RequestLogEntry = serde_json::from_slice(line)?;
    if entry.usage.as_ref().is_some_and(|usage| usage.cached_tokens > usage.input_tokens) {
        entry.normalize_cached_input();
    }
    Ok(entry)
}

fn log_path_override() -> Option<PathBuf> {
    LOG_PATH_OVERRIDE
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

pub fn request_log_path() -> PathBuf {
    log_path_override().unwrap_or_else(|| crate::paths::default_app_state_dir().join(REQUEST_LOG_FILE))
}

fn live_requests() -> &'static std::sync::Mutex<std::collections::BTreeMap<String, RequestLogEntry>> {
    static LIVE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::BTreeMap<String, RequestLogEntry>>,
    > = std::sync::OnceLock::new();
    LIVE.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeMap::new()))
}

struct RequestControl {
    cancel: tokio::sync::watch::Sender<bool>,
    route: Option<crate::gateway::activity::RouteRecorder>,
}

fn live_controls() -> &'static std::sync::Mutex<std::collections::HashMap<String, RequestControl>> {
    static CONTROLS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, RequestControl>>,
    > = std::sync::OnceLock::new();
    CONTROLS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 同一外部请求可能先试压缩模型，再回退主模型。只结算最终返回给客户端的那次选路。
pub(crate) fn defer_running_route(
    id: &str,
    route: crate::gateway::activity::RouteRecorder,
) -> Option<crate::gateway::activity::RouteRecorder> {
    let mut controls = live_controls().lock().unwrap_or_else(|error| error.into_inner());
    if let Some(control) = controls.get_mut(id) {
        control.route = Some(route);
        return None;
    }
    Some(route)
}

/// 在请求日志里手动取消一条进行中的请求（#3250）。
/// 触发其取消通道后，正在等待上游连接或流式接收的任务会立即中断并释放连接。
pub fn cancel_live_request(id: &str) -> bool {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return false;
    }
    let sender = live_controls()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(trimmed)
        .map(|control| control.cancel.clone());
    let Some(sender) = sender else {
        return false;
    };
    // 用 send_replace 保证即使此刻尚未有 wait_cancelled 订阅者，取消状态也会立即生效。
    sender.send_replace(true);
    update_running_phase(trimmed, "cancelling");
    true
}

/// 等待指定进行中请求被手动取消；若不存在或未传 id 则永不返回。
pub async fn wait_cancelled(id: Option<&str>) {
    let Some(id) = id.map(str::trim).filter(|id| !id.is_empty()) else {
        return std::future::pending().await;
    };
    let rx = live_controls()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(id)
        .map(|control| control.cancel.subscribe());
    let Some(mut rx) = rx else {
        return std::future::pending().await;
    };
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending().await
}

/// 请求开始：先登记到内存里的进行中列表，管理器即可显示「运行中」并计时。
pub fn start_request(entry: &RequestLogEntry) {
    let mut live = live_requests()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut controls = live_controls()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    live.insert(entry.id.clone(), entry.clone());
    controls.entry(entry.id.clone()).or_insert_with(|| RequestControl {
        cancel: tokio::sync::watch::channel(false).0,
        route: None,
    });
}

pub(crate) fn mark_local_rejection(id: &str) {
    if let Ok(mut live) = live_requests().lock()
        && let Some(entry) = live.get_mut(id)
    {
        entry.locally_rejected = true;
    }
}

pub(crate) fn record_running_route(id: &str, route: crate::gateway::activity::RouteRecord) {
    if let Ok(mut live) = live_requests().lock()
        && let Some(entry) = live.get_mut(id)
    {
        entry.route = Some(route);
    }
}

pub(crate) fn update_running_context(id: &str, body: &Value) {
    let summary = RequestContextSummary::from_responses(body);
    if let Ok(mut live) = live_requests().lock()
        && let Some(entry) = live.get_mut(id)
    {
        entry.context_summary = summary;
    }
}

/// 请求结束：从进行中列表移除并写入 JSONL。
pub fn finish_request(entry: &RequestLogEntry) {
    // 此处拿到流的最终结果，网关据此一次性结算 Key 健康（#3563）。
    crate::gateway::pipeline::settle_stream(
        &entry.id,
        entry.success,
        entry.stream_outcome.as_deref(),
    );
    let control = live_controls().lock().unwrap_or_else(|error| error.into_inner()).remove(&entry.id);
    if let Some(route) = control.and_then(|control| control.route) {
        route.finish_delivery(entry);
    }
    let recorded = live_requests().lock().ok().and_then(|mut live| live.remove(&entry.id));
    let logged = recorded.map(|recorded| {
        let mut logged = entry.clone();
        // 请求体统计由协议代理直接写进进行中条目（#3879），调用方快照里没有时从这里补。
        // 要在下面按字段移走 recorded 之前做。
        logged.merge_payload_stats_from(&recorded);
        logged.merge_running_attempts(&recorded);
        logged.context_summary = logged.context_summary.or(recorded.context_summary);
        logged.route = logged.route.or(recorded.route);
        logged.locally_rejected |= recorded.locally_rejected;
        logged.first_token_ms = logged.first_token_ms.or(recorded.first_token_ms);
        if logged.relay_id.is_empty() {
            logged.relay_id = recorded.relay_id;
            logged.relay_name = recorded.relay_name;
            logged.upstream_model = recorded.upstream_model;
            logged.wire_api = recorded.wire_api;
        }
        logged
    });
    let logged = logged.as_ref().unwrap_or(entry);
    if let Err(error) = append_request_log(logged)
        && let Err(diagnostic_error) = crate::diagnostic_log::append_diagnostic_log(
            "request_log.write_or_trim_failed",
            serde_json::json!({ "error": error.to_string() }),
        )
    {
        eprintln!(
            "request log write or trim failed: {error}; diagnostic log failed: {diagnostic_error}"
        );
    }
    // 单元测试里默认路径指向真实用户状态目录，同样不写。
    if !(cfg!(test) && log_path_override().is_none()) {
        crate::gateway::usage::record_entry(logged);
        crate::gateway::otlp::enqueue_request_log(logged, None);
    }
}

/// 更新进行中请求的快照（例如上游地址/首字耗时在请求结束前就已知）。
pub fn update_running(entry: &RequestLogEntry) {
    if let Ok(mut live) = live_requests().lock()
        && let Some(current) = live.get_mut(&entry.id)
    {
        let mut updated = entry.clone();
        // 200 响应头可以公开，成败要等响应正文和下游交付结束后由 finish_request 确认。
        updated.success = false;
        // 预读/转发会直接发布进度，调用方持有的快照可能尚未同步，不能将其清掉。
        updated.first_token_ms = current.first_token_ms.or(updated.first_token_ms);
        updated.estimated_output_tokens = current
            .estimated_output_tokens
            .or(updated.estimated_output_tokens);
        if current.first_token_ms.is_some() {
            updated.phase = current.phase.clone();
        }
        updated.route = current.route.take().or(updated.route);
        updated.locally_rejected |= current.locally_rejected;
        updated.context_summary = current.context_summary.take().or(updated.context_summary);
        updated.merge_payload_stats_from(current);
        updated.merge_running_attempts(current);
        *current = updated;
    }
}

/// 协议代理算出请求体大小 / 内联图片 / 413 缩小重发后写进进行中条目（#3879）。
/// 只有数字；结束时 [`finish_request`] 会把它们带进落盘的日志。
pub(crate) fn update_running_payload_stats(id: &str, trace: &RequestTrace) {
    if let Ok(mut live) = live_requests().lock()
        && let Some(entry) = live.get_mut(id)
    {
        entry.apply_payload_stats(trace);
    }
}

/// 选定真实上游后只更新路由；不触碰预读/转发已发布的首字、阶段和输出估算。
pub(crate) fn update_running_route(id: &str, trace: &RequestTrace, stream: bool) {
    if crate::gateway::pipeline::stage_running_route(id, trace, stream) {
        return;
    }
    if let Ok(mut live) = live_requests().lock()
        && let Some(entry) = live.get_mut(id)
    {
        entry.relay_id = trace.relay_id.clone();
        entry.relay_name = trace.relay_name.clone();
        entry.upstream_model = trace.upstream_model.clone();
        entry.wire_api = trace.wire_api.clone();
        entry.stream = stream;
    }
}

pub(crate) fn publish_gateway_attempt(
    id: &str,
    trace: &RequestTrace,
    stream: bool,
    account_identity: Option<&str>,
) {
    if let Ok(mut live) = live_requests().lock()
        && let Some(entry) = live.get_mut(id)
    {
        entry.account_identity = account_identity.map(str::to_owned);
        entry.relay_id.clone_from(&trace.relay_id);
        entry.relay_name.clone_from(&trace.relay_name);
        entry.upstream_model.clone_from(&trace.upstream_model);
        entry.wire_api.clone_from(&trace.wire_api);
        entry.stream = stream;
        entry.upstream_started_at_ms = trace.attempt_started_at_ms;
        entry.attempts = trace.attempts;
        entry.auto_retries = trace.auto_retries;
        entry.retry_reasons.clone_from(&trace.retry_reasons);
    }
}

/// 更新进行中请求的阶段（供 Codex 应用内的状态条展示）。
pub fn update_running_phase(id: &str, phase: &str) {
    if let Ok(mut live) = live_requests().lock()
        && let Some(entry) = live.get_mut(id)
    {
        if entry.first_token_ms.is_some() && phase == "waiting" {
            return;
        }
        entry.phase = Some(phase.to_string());
    }
}

/// 缓冲读取到第一段输出时，立刻更新首字耗时与阶段。
pub fn update_running_first_token(id: &str) {
    if let Ok(mut live) = live_requests().lock()
        && let Some(entry) = live.get_mut(id)
    {
        if entry.first_token_ms.is_none() {
            entry.first_token_ms = Some(crate::request_log::current_time_ms_since(entry.started_at_ms));
        }
        entry.phase = Some("generating".to_string());
    }
}

fn current_time_ms_since(started_at_ms: u64) -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| (duration.as_millis() as u64).saturating_sub(started_at_ms))
        .unwrap_or(0)
}

/// 请求重试时实时更新进行中记录，管理器无需等请求结束就能看到重试次数递增。
pub fn update_running_retry(
    id: &str,
    attempts: u32,
    auto_retries: u32,
    retry_reasons: Vec<String>,
) {
    if crate::gateway::pipeline::stage_running_retry(id, attempts, auto_retries, &retry_reasons) {
        return;
    }
    if let Ok(mut live) = live_requests().lock()
        && let Some(entry) = live.get_mut(id)
    {
        entry.attempts = attempts;
        entry.auto_retries = auto_retries;
        entry.retry_reasons = retry_reasons;
    }
}

/// 运行中请求的输出 token 粗估（按已收到的流式 delta 字符数 / 4 计算）。
pub fn update_running_output_estimate(id: &str, tokens: u64) {
    if let Ok(mut live) = live_requests().lock()
        && let Some(entry) = live.get_mut(id)
    {
        entry.estimated_output_tokens = Some(tokens);
    }
}

/// 记录一次失败尝试摘要；进行中的请求详情即可看到重试原因。
pub fn update_running_attempt_detail(id: &str, mut detail: RequestAttemptDetail) {
    if let Ok(mut live) = live_requests().lock()
        && let Some(entry) = live.get_mut(id)
    {
        detail.attempt = entry.attempts.max(detail.attempt);
        entry.attempt_details.push(detail);
    }
}

pub fn running_requests() -> Vec<RequestLogEntry> {
    live_requests()
        .lock()
        .map(|live| live.values().cloned().collect())
        .unwrap_or_default()
}

/// 串行化会改全局日志路径/进行中列表的测试（Rust 测试默认并行）。
pub fn request_log_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 测试用：覆盖请求日志路径（传 None 恢复默认）。
pub fn set_request_log_path_for_tests(path: Option<PathBuf>) {
    *LOG_PATH_OVERRIDE
        .get_or_init(|| std::sync::Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

/// 追加一条请求日志；达到大小上限时保留最近的约一半。
pub fn append_request_log(entry: &RequestLogEntry) -> std::io::Result<()> {
    // 单元测试里默认路径指向真实用户状态目录，不让测试数据污染正式日志。
    if cfg!(test) && log_path_override().is_none() {
        return Ok(());
    }
    append_request_log_at(&request_log_path(), entry)
}

pub fn append_request_log_at(path: &Path, entry: &RequestLogEntry) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct PhysicalEntry<'a> {
        #[serde(flatten)]
        entry: &'a RequestLogEntry,
        appended_at_ms: u64,
    }
    let guard = lock_request_log()?;
    let lock = lock_request_log_file(path)?;
    // 完成时间取在锁外；只有这里的时间才能界定被轮转的物理前缀。
    let mut line = serde_json::to_vec(&PhysicalEntry {
        entry,
        appended_at_ms: crate::launcher::current_time_ms(),
    })
    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    line.push(b'\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    // 上次写入若在换行前中断，不让残行吞掉这次完整的请求。
    if file.metadata()?.len() != 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        if last != [b'\n'] {
            file.write_all(b"\n")?;
        }
    }
    file.write_all(&line)?;
    let len = file.metadata()?.len();
    drop(file);
    let last_line_start = len.saturating_sub(line.len() as u64);
    if len > MAX_LOG_BYTES && last_line_start > 0 {
        let mut positions = CapturePositions::load(path)?;
        if positions.committed.is_empty() {
            let start = (len - KEEP_LOG_BYTES).min(last_line_start);
            trim_request_log(path, std::fs::File::open(path)?, start, None)?;
        } else if len > MAX_CAPTURE_LOG_BYTES {
            let start = (len - MAX_CAPTURE_LOG_BYTES / 2).min(last_line_start);
            let gap = crate::launcher::current_time_ms();
            let file = std::fs::File::open(path)?;
            // 文件头保留缺口标记，采集器下次不能按完整覆盖确认这段证据。
            positions.invalidate(path)?;
            let removed = trim_request_log(path, file, start, Some(gap))?;
            drop(lock);
            drop(guard);
            if let Err(error) = crate::diagnostic_log::append_diagnostic_log(
                "request_log.capture_overflow",
                serde_json::json!({ "gapBeforeMs": gap, "removedBytes": removed }),
            ) {
                eprintln!("request evidence buffer overflowed; diagnostic log failed: {error}");
            }
        }
    }
    Ok(())
}

/// 采集快照只保留文件身份、边界和末行，不在 SQLite 提交期间持有文件。
#[doc(hidden)]
pub struct RequestLogSnapshot {
    identity: (u64, u64),
    generation: u64,
    read_len: u64,
    len: u64,
    anchor: Vec<u8>,
}

impl RequestLogSnapshot {
    pub fn new(
        path: &Path,
        _lock: &std::fs::File,
        file: &std::fs::File,
        contents: &[u8],
    ) -> std::io::Result<Option<Self>> {
        let Some(end) = contents.iter().rposition(|byte| *byte == b'\n') else {
            return Ok(None);
        };
        let start = contents[..end]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |position| position + 1);
        Ok(Some(Self {
            identity: crate::codex_sqlite::opened_file_identity(file)?,
            generation: CapturePositions::load(path)?.generation,
            read_len: contents.len() as u64,
            len: end as u64 + 1,
            anchor: contents[start..=end].to_vec(),
        }))
    }
}

// 同一供应商里的多个账号共享显示名。状态条只需区分实际发送的账号，不暴露完整身份摘要。
fn status_account_tag(identity: Option<&str>) -> Option<&str> {
    identity
        .filter(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|hash| &hash[..6])
}

/// 生成 `/proxy-status` 只读快照（进行中的代理请求按开始时间倒序），
/// 供本地 helper HTTP 路由与同进程桥接直读共用。
pub(crate) fn proxy_status_snapshot() -> Value {
    let mut active = running_requests();
    active.sort_by_key(|entry| std::cmp::Reverse(entry.started_at_ms));
    let requests = active
        .into_iter()
        .map(|mut entry| {
            // 只修改快照。先遮罩供应商名，避免 display_model 再把原始账号拼进模型前缀。
            entry.relay_name = crate::gateway::accounts::mask_account_name(&entry.relay_name);
            serde_json::json!({
                "id": entry.id,
                "model": entry.display_model(),
                "threadId": entry.thread_id,
                "relayName": entry.relay_name,
                "accountTag": status_account_tag(entry.account_identity.as_deref()),
                "startedAtMs": entry.started_at_ms,
                "attempts": entry.attempts,
                "autoRetries": entry.auto_retries,
                "retryReasons": entry.retry_reasons,
                "phase": entry.phase,
                "firstTokenMs": entry.first_token_ms,
                "estimatedOutputTokens": entry.estimated_output_tokens,
                "attemptDetails": entry.attempt_details,
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "status": "ok",
        "requests": requests
    })
}

fn trim_request_log(
    path: &Path,
    mut file: std::fs::File,
    start: u64,
    gap: Option<u64>,
) -> std::io::Result<u64> {
    use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};

    file.seek(SeekFrom::Start(start - 1))?;
    let mut reader = BufReader::new(file);
    let removed = start - 1 + reader.skip_until(b'\n')? as u64;
    crate::settings::atomic_write_stream(
        path,
        move |output| {
            if let Some(gap) = gap {
                writeln!(output, "{}", serde_json::json!({ "captureGapBeforeMs": gap }))?;
            }
            std::io::copy(&mut reader, output)?;
            #[cfg(test)]
            if std::env::var_os("CPP_LOG_ROTATION_CHILD").as_deref() == Some(path.as_os_str()) {
                std::fs::write(path.with_added_extension("copied"), [])?;
                tests::wait_for(&path.with_added_extension("contended"));
            }
            Ok(())
        },
        true,
    )
    .map_err(std::io::Error::other)?;
    invalidate_recent_tail_cache(path);
    Ok(removed)
}

/// 读取最近 `limit` 条请求日志（含正在进行的请求），按开始时间倒序返回。
pub fn read_request_logs(limit: usize) -> std::io::Result<Vec<RequestLogEntry>> {
    Ok(read_request_log_page(limit, &RequestLogFilter::default())?.entries)
}

/// 请求日志的筛选条件（从用量统计点进来时用）：空的不筛。
#[derive(Clone, Debug, Default)]
pub struct RequestLogFilter {
    /// 用量归属时间的下界（含）。
    pub since_ms: Option<u64>,
    /// 用量归属时间的上界（不含）。
    pub until_ms: Option<u64>,
    pub agent: Option<String>,
    pub relay_id: Option<String>,
    /// 只要没有供应商归属（`relay_id` 为空）的请求：对应用量统计「按供应商」里的「未知」行，和不筛供应商是两回事。
    pub relay_unknown: bool,
    /// 按用量统计的模型名（[`RequestLogEntry::usage_model`]）筛，空字符串只匹配未知模型。
    pub model: Option<String>,
}

impl RequestLogFilter {
    pub fn matches(&self, entry: &RequestLogEntry) -> bool {
        let timestamp = entry.usage_timestamp_ms();
        self.since_ms.is_none_or(|since| timestamp >= since)
            && self.until_ms.is_none_or(|until| timestamp < until)
            && self.agent.as_deref().is_none_or(|agent| entry.agent_id() == agent)
            && self.relay_id.as_deref().is_none_or(|relay| {
                entry.relay_id == relay
                    || crate::gateway::credentials::usage_identity(&entry.relay_id, relay)
                        .is_some_and(|identity| identity == entry.account_identity.as_deref().unwrap_or("legacy"))
            })
            && (!self.relay_unknown || entry.relay_id.trim().is_empty())
            && self
                .model
                .as_deref()
                .is_none_or(|model| entry.usage_model().eq_ignore_ascii_case(model.trim()))
    }
}

/// 按条件读出的一页请求日志。
#[derive(Clone, Debug, Default)]
pub struct RequestLogPage {
    /// 按开始时间倒序，最多 `limit` 条。
    pub entries: Vec<RequestLogEntry>,
    /// 符合条件的不止这些（更早的没返回）。
    pub more: bool,
    /// 日志文件里最早一条的开始时间：日志按大小滚动，更早的请求只留在用量统计里。
    pub oldest_ms: Option<u64>,
    /// 文件里最后一条记录的位置，下一轮拿它增量读；空文件时没有。
    pub cursor: Option<RequestLogCursor>,
}

/// 增量读请求日志的游标：文件里最后读到的那一行的起始字节和它的请求 id。
/// 下次从这一行读起，先核对还是不是同一条记录——日志被清空或按大小裁剪后对不上，就整页重读。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogCursor {
    pub offset: u64,
    pub id: String,
}

/// 游标之后新写入的请求日志（已按条件筛过）。
#[derive(Clone, Debug, Default)]
pub struct RequestLogDelta {
    /// 新完成的请求 + 现在仍在进行的请求，按开始时间倒序。
    pub entries: Vec<RequestLogEntry>,
    /// 所有新落盘行里最早的开始时间，包含被筛掉的记录。
    pub oldest_ms: Option<u64>,
    /// 新的游标；没有新记录时和传入的相同。
    pub cursor: RequestLogCursor,
}

/// 读取符合条件的最近 `limit` 条请求日志（含正在进行的请求）。
pub fn read_request_log_page(limit: usize, filter: &RequestLogFilter) -> std::io::Result<RequestLogPage> {
    let mut page = read_request_log_page_at(&request_log_path(), limit, filter)?;
    page.entries
        .extend(running_requests().into_iter().filter(|entry| filter.matches(entry)));
    page.entries.sort_by_key(|entry| std::cmp::Reverse(entry.start_time_ms()));
    if page.entries.len() > limit {
        page.entries.truncate(limit);
        page.more = true;
    }
    Ok(page)
}

pub fn read_request_log_page_at(
    path: &Path,
    limit: usize,
    filter: &RequestLogFilter,
) -> std::io::Result<RequestLogPage> {
    let contents = match {
        let _guard = lock_request_log()?;
        std::fs::read(path)
    } {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(RequestLogPage::default()),
        Err(error) => return Err(error),
    };
    let mut page = RequestLogPage::default();
    // 长请求可能很晚才追加。只保留开始时间最近的 limit 条，同毫秒时按物理顺序打破平局。
    let mut entries = BTreeMap::new();
    let mut offset = 0u64;
    for raw in contents.split_inclusive(|byte| *byte == b'\n') {
        let start = offset;
        offset += raw.len() as u64;
        let line = raw.trim_ascii();
        if line.is_empty() {
            continue;
        }
        let Ok(entry) = parse_log_entry(line) else {
            continue;
        };
        let started = entry.start_time_ms();
        page.oldest_ms = Some(page.oldest_ms.unwrap_or(u64::MAX).min(started.max(1)));
        page.cursor = Some(RequestLogCursor { offset: start, id: entry.id.clone() });
        if !filter.matches(&entry) {
            continue;
        }
        entries.insert((started, start), entry);
        if entries.len() > limit {
            entries.pop_first();
            page.more = true;
        }
    }
    page.entries = entries.into_values().rev().collect();
    Ok(page)
}

/// 只读游标之后新写入的请求日志（含正在进行的请求），给请求日志页的自动刷新用：
/// 不再每轮把整个日志读一遍、解析一遍。游标对不上时返回 `None`，调用方改为整页重读。
pub fn read_request_logs_after(
    filter: &RequestLogFilter,
    cursor: &RequestLogCursor,
) -> std::io::Result<Option<RequestLogDelta>> {
    let Some(mut delta) = read_request_logs_after_at(&request_log_path(), filter, cursor)? else {
        return Ok(None);
    };
    delta
        .entries
        .extend(running_requests().into_iter().filter(|entry| filter.matches(entry)));
    delta.entries.sort_by_key(|entry| std::cmp::Reverse(entry.start_time_ms()));
    Ok(Some(delta))
}

pub fn read_request_logs_after_at(
    path: &Path,
    filter: &RequestLogFilter,
    cursor: &RequestLogCursor,
) -> std::io::Result<Option<RequestLogDelta>> {
    use std::io::{Read, Seek, SeekFrom};
    let guard = lock_request_log()?;
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if file.metadata()?.len() <= cursor.offset {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(cursor.offset))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    drop(file);
    drop(guard);
    let mut chunks = bytes.split_inclusive(|byte| *byte == b'\n');
    // 游标那一行必须还是同一条记录，否则日志被清空或裁剪过，偏移已经不作数。
    let first = chunks.next().unwrap_or_default();
    let first_offset = first.len() as u64;
    match parse_log_entry(first.trim_ascii()) {
        Ok(entry) if entry.id == cursor.id => {}
        _ => return Ok(None),
    }
    let mut delta = RequestLogDelta { cursor: cursor.clone(), ..Default::default() };
    let mut offset = cursor.offset + first_offset;
    for chunk in chunks {
        let start = offset;
        offset += chunk.len() as u64;
        // 写入方整行加锁追加，这里仍只认带换行的完整行，半行留到下一轮。
        if !chunk.ends_with(b"\n") {
            break;
        }
        let line = chunk.trim_ascii();
        if line.is_empty() {
            continue;
        }
        let Ok(entry) = parse_log_entry(line) else {
            continue;
        };
        delta.oldest_ms = Some(delta.oldest_ms.unwrap_or(u64::MAX).min(entry.start_time_ms().max(1)));
        delta.cursor = RequestLogCursor { offset: start, id: entry.id.clone() };
        if filter.matches(&entry) {
            delta.entries.push(entry);
        }
    }
    delta.entries.reverse();
    Ok(Some(delta))
}

pub fn read_request_logs_at(path: &Path, limit: usize) -> std::io::Result<Vec<RequestLogEntry>> {
    let contents = match {
        let _guard = lock_request_log()?;
        std::fs::read(path)
    } {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut entries = VecDeque::with_capacity(limit.min(1024));
    for line in contents.split(|byte| *byte == b'\n') {
        if let Ok(entry) = parse_log_entry(line.trim_ascii()) {
            entries.push_back(entry);
            if entries.len() > limit {
                entries.pop_front();
            }
        }
    }
    Ok(entries.into_iter().rev().collect())
}

/// 实时请求流只读日志末尾这么多字节，够放几百条记录。
const RECENT_TAIL_BYTES: u64 = 256 * 1024;
/// 增量 tail 缓存最多保留的最近条目数（覆盖 `/request-log/recent` 最大 limit=100）。
const RECENT_TAIL_CACHE_LIMIT: usize = 128;
const RECENT_TAIL_CACHE_PATHS: usize = 16;
const RECENT_TAIL_ANCHOR_BYTES: usize = 64;

#[cfg(test)]
thread_local! {
    static TEST_RECENT_TAIL_FULL_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct RecentTailCacheEntry {
    identity: (u64, u64),
    parsed_offset: u64,
    file_len: u64,
    modified: Option<std::time::SystemTime>,
    head_anchor: Vec<u8>,
    anchor: Vec<u8>,
    end_anchor: Vec<u8>,
    entries: VecDeque<RequestLogEntry>,
    /// 缓存中的不带换行的末尾完整 JSON 条目（下次增量读取时仍从 `parsed_offset` 重读，避免截断半行）。
    trailing_entry: Option<RequestLogEntry>,
    exhausted: bool,
}

static RECENT_TAIL_CACHE: std::sync::LazyLock<
    std::sync::Mutex<(std::collections::HashMap<PathBuf, RecentTailCacheEntry>, VecDeque<PathBuf>)>,
> = std::sync::LazyLock::new(Default::default);

fn invalidate_recent_tail_cache(path: &Path) {
    let mut cache = RECENT_TAIL_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.0.remove(path).is_some() {
        cache.1.retain(|existing| existing != path);
    }
}

fn store_recent_tail_cache(path: &Path, entry: RecentTailCacheEntry) {
    let mut cache = RECENT_TAIL_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (map, order) = &mut *cache;
    let key = path.to_path_buf();
    if map.insert(key.clone(), entry).is_none() {
        order.push_back(key);
    }
    while order.len() > RECENT_TAIL_CACHE_PATHS {
        if let Some(oldest) = order.pop_front() {
            map.remove(&oldest);
        }
    }
}

fn read_anchor_at(file: &mut std::fs::File, end_pos: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let start = end_pos.saturating_sub(RECENT_TAIL_ANCHOR_BYTES as u64);
    let len = (end_pos - start) as usize;
    if len == 0 {
        return Ok(Vec::new());
    }
    file.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

fn read_head_anchor(file: &mut std::fs::File, file_len: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let len = (file_len.min(RECENT_TAIL_ANCHOR_BYTES as u64)) as usize;
    if len == 0 {
        return Ok(Vec::new());
    }
    file.seek(SeekFrom::Start(0))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

fn collect_recent_entries(
    entries: &VecDeque<RequestLogEntry>,
    trailing: Option<&RequestLogEntry>,
    limit: usize,
) -> Vec<RequestLogEntry> {
    let mut out = Vec::with_capacity(limit.min(entries.len() + usize::from(trailing.is_some())));
    if let Some(last) = trailing
        && out.len() < limit
    {
        out.push(last.clone());
    }
    for item in entries.iter().rev() {
        if out.len() >= limit {
            break;
        }
        out.push(item.clone());
    }
    out
}

/// 读取最近 `limit` 条请求日志（含正在进行的请求），按开始时间倒序返回。
/// 给托盘、总览这种每秒轮询的实时请求流用：只读文件末尾，不每次解析整个日志。
pub fn read_recent_request_logs(limit: usize) -> std::io::Result<Vec<RequestLogEntry>> {
    let mut entries = read_recent_request_logs_at(&request_log_path(), limit)?;
    entries.extend(running_requests());
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.started_at_ms));
    entries.truncate(limit);
    Ok(entries)
}

/// 增量 tail 读取最近 `limit` 条请求日志：文件未变化直接复用缓存，纯追加时仅解析新增字节，
/// 截断、轮转、原地覆写或末尾窗口不足时自动回退重读。
pub fn read_recent_request_logs_at(path: &Path, limit: usize) -> std::io::Result<Vec<RequestLogEntry>> {
    use std::io::{Read, Seek, SeekFrom};
    if limit == 0 {
        return Ok(Vec::new());
    }
    let guard = lock_request_log()?;
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            invalidate_recent_tail_cache(path);
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    let meta = file.metadata()?;
    let file_len = meta.len();
    let modified = meta.modified().ok();
    let identity = crate::codex_sqlite::opened_file_identity(&file)?;

    // limit 在缓存容量内时优先尝试命中缓存或增量读取。
    if limit <= RECENT_TAIL_CACHE_LIMIT {
        let cached = {
            let mut cache = RECENT_TAIL_CACHE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // 取出与写回必须同时维护淘汰顺序，避免重复路径淘汰刚写回的缓存。
            cache.1.retain(|existing| existing != path);
            cache.0.remove(path)
        };
        if let Some(mut cached) = cached {
            let enough_history = cached.entries.len() + usize::from(cached.trailing_entry.is_some()) >= limit
                || cached.exhausted;
            if cached.identity == identity && enough_history {
                // 分支 1：长度与修改时间均未变，核对首尾各 64 字节锚点防同毫秒原地覆写。
                if cached.file_len == file_len && cached.modified == modified {
                    let current_head_anchor = read_head_anchor(&mut file, file_len)?;
                    let current_end_anchor = read_anchor_at(&mut file, file_len)?;
                    if current_head_anchor == cached.head_anchor
                        && current_end_anchor == cached.end_anchor
                    {
                        let result = collect_recent_entries(
                            &cached.entries,
                            cached.trailing_entry.as_ref(),
                            limit,
                        );
                        store_recent_tail_cache(path, cached);
                        return Ok(result);
                    }
                }
                // 分支 2：文件确实变长且已解析偏移处锚点一致，只读新增字节。
                if file_len > cached.file_len && file_len >= cached.parsed_offset {
                    let current_anchor = read_anchor_at(&mut file, cached.parsed_offset)?;
                    if current_anchor == cached.anchor {
                        file.seek(SeekFrom::Start(cached.parsed_offset))?;
                        let mut delta = Vec::new();
                        file.read_to_end(&mut delta)?;
                        let end_anchor = read_anchor_at(&mut file, file_len)?;
                        drop(file);
                        drop(guard);

                        let mut new_parsed_offset = cached.parsed_offset;
                        let mut trailing_entry = None;
                        for chunk in delta.split_inclusive(|byte| *byte == b'\n') {
                            if chunk.ends_with(b"\n") {
                                new_parsed_offset += chunk.len() as u64;
                                if let Ok(entry) = parse_log_entry(chunk.trim_ascii()) {
                                    cached.entries.push_back(entry);
                                    if cached.entries.len() > RECENT_TAIL_CACHE_LIMIT {
                                        cached.entries.pop_front();
                                        cached.exhausted = false;
                                    }
                                }
                            } else if let Ok(entry) = parse_log_entry(chunk.trim_ascii()) {
                                trailing_entry = Some(entry);
                            }
                        }

                        if new_parsed_offset > cached.parsed_offset {
                            let consumed = (new_parsed_offset - cached.parsed_offset) as usize;
                            let new_anchor = if consumed >= RECENT_TAIL_ANCHOR_BYTES {
                                delta[consumed - RECENT_TAIL_ANCHOR_BYTES..consumed].to_vec()
                            } else {
                                let keep = RECENT_TAIL_ANCHOR_BYTES - consumed;
                                let old_tail_start = cached.anchor.len().saturating_sub(keep);
                                let mut combined =
                                    Vec::with_capacity((cached.anchor.len() - old_tail_start) + consumed);
                                combined.extend_from_slice(&cached.anchor[old_tail_start..]);
                                combined.extend_from_slice(&delta[..consumed]);
                                combined
                            };
                            cached.anchor = new_anchor;
                            cached.parsed_offset = new_parsed_offset;
                        }
                        cached.file_len = file_len;
                        cached.modified = modified;
                        cached.end_anchor = end_anchor;
                        cached.trailing_entry = trailing_entry;

                        let result = collect_recent_entries(
                            &cached.entries,
                            cached.trailing_entry.as_ref(),
                            limit,
                        );
                        store_recent_tail_cache(path, cached);
                        return Ok(result);
                    }
                }
            }
        }
    }

    // 分支 3：冷启动、截断/轮转、锚点失配或超出缓存条数时按尾部窗口（必要时整文件）重读。
    #[cfg(test)]
    TEST_RECENT_TAIL_FULL_SCANS.with(|count| count.set(count.get() + 1));
    let cap = limit.max(RECENT_TAIL_CACHE_LIMIT);
    let head_anchor = read_head_anchor(&mut file, file_len)?;
    let start = file_len.saturating_sub(RECENT_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    drop(file);
    drop(guard);

    let parse_slice = |buf: &[u8], base_offset: u64, skip_first_partial: bool, keep_cap: usize| {
        let mut chunks = buf.split_inclusive(|byte| *byte == b'\n');
        let mut parsed_offset = base_offset;
        if skip_first_partial
            && let Some(first) = chunks.next()
        {
            if first.ends_with(b"\n") {
                parsed_offset += first.len() as u64;
            } else {
                return (VecDeque::new(), None, parsed_offset, false);
            }
        }
        let mut entries = VecDeque::with_capacity(keep_cap.min(1024));
        let mut trailing_entry = None;
        let mut dropped = false;
        for chunk in chunks {
            if chunk.ends_with(b"\n") {
                parsed_offset += chunk.len() as u64;
                if let Ok(entry) = parse_log_entry(chunk.trim_ascii()) {
                    entries.push_back(entry);
                    if entries.len() > keep_cap {
                        entries.pop_front();
                        dropped = true;
                    }
                }
            } else if let Ok(entry) = parse_log_entry(chunk.trim_ascii()) {
                trailing_entry = Some(entry);
            }
        }
        (entries, trailing_entry, parsed_offset, dropped)
    };

    let (mut entries, mut trailing_entry, mut parsed_offset, mut dropped) =
        parse_slice(&bytes, start, start > 0, cap);
    let mut used_full_file = start == 0;
    let mut anchor_source = &bytes[..];
    let mut anchor_base = start;
    let mut full_bytes = Vec::new();

    if start > 0 && entries.len() + usize::from(trailing_entry.is_some()) < limit {
        let guard = lock_request_log()?;
        full_bytes = match std::fs::read(path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                invalidate_recent_tail_cache(path);
                return Ok(Vec::new());
            }
            Err(error) => return Err(error),
        };
        drop(guard);
        let parsed = parse_slice(&full_bytes, 0, false, cap);
        entries = parsed.0;
        trailing_entry = parsed.1;
        parsed_offset = parsed.2;
        dropped = parsed.3;
        used_full_file = true;
        anchor_source = &full_bytes[..];
        anchor_base = 0;
    }

    let result = collect_recent_entries(&entries, trailing_entry.as_ref(), limit);

    let full_fallback_matches_meta = start == 0 || !used_full_file || full_bytes.len() as u64 == file_len;
    if limit <= RECENT_TAIL_CACHE_LIMIT && full_fallback_matches_meta {
        let parsed_rel = (parsed_offset.saturating_sub(anchor_base)) as usize;
        let anchor_start = parsed_rel.saturating_sub(RECENT_TAIL_ANCHOR_BYTES);
        let anchor = anchor_source
            .get(anchor_start..parsed_rel)
            .unwrap_or_default()
            .to_vec();
        let end_start = anchor_source.len().saturating_sub(RECENT_TAIL_ANCHOR_BYTES);
        let end_anchor = anchor_source[end_start..].to_vec();
        let mut cached_entries = entries;
        while cached_entries.len() > RECENT_TAIL_CACHE_LIMIT {
            cached_entries.pop_front();
            dropped = true;
        }
        store_recent_tail_cache(
            path,
            RecentTailCacheEntry {
                identity,
                parsed_offset,
                file_len: anchor_base + anchor_source.len() as u64,
                modified,
                head_anchor: if anchor_base == 0 {
                    let len = anchor_source.len().min(RECENT_TAIL_ANCHOR_BYTES);
                    anchor_source[..len].to_vec()
                } else {
                    head_anchor
                },
                anchor,
                end_anchor,
                entries: cached_entries,
                trailing_entry,
                exhausted: used_full_file && !dropped,
            },
        );
    }
    Ok(result)
}

pub fn clear_request_logs() -> std::io::Result<()> {
    clear_log(&request_log_path(), true)
}

pub fn clear_request_logs_at(path: &Path) -> std::io::Result<()> {
    clear_log(path, false)
}

fn clear_log(path: &Path, clear_captures: bool) -> std::io::Result<()> {
    let _guard = lock_request_log()?;
    let _lock = lock_request_log_file(path)?;
    let mut positions = CapturePositions::load(path)?;
    if !positions.committed.is_empty() {
        positions.invalidate(path)?;
    }
    let remove = || match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
    if clear_captures {
        crate::gateway::capture::clear_after_log_removal(remove)?;
    } else {
        remove()?;
    }
    invalidate_recent_tail_cache(path);
    Ok(())
}

/// 强证据不使用旧解析器的 cached=0 回退，也不把 HTTP 200 当作完成。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FinalResponseUsage {
    pub usage: RequestUsage,
    pub response_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BufferedChatUsage {
    pub(crate) request: Option<RequestUsage>,
    pub(crate) terminal: Option<FinalResponseUsage>,
    pub(crate) model: String,
    pub(crate) context: Option<Value>,
}

pub(crate) fn final_response_usage(value: &Value) -> Option<FinalResponseUsage> {
    let response = value.get("response").unwrap_or(value);
    if response.get("status").and_then(Value::as_str) != Some("completed")
        || response.get("error").is_some_and(|error| !error.is_null())
        || response.get("incomplete_details").is_some_and(|details| !details.is_null())
        || response.get("usage").is_none()
    {
        return None;
    }
    let parsed = usage_from_response_json(value)?;
    let response_id = response
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_graphic()))
        .map(str::to_owned);
    (parsed.cached_tokens <= parsed.input_tokens
        && parsed.reasoning_tokens <= parsed.output_tokens
        && (parsed.cached_tokens_known || response_id.is_some()))
        .then_some(FinalResponseUsage { usage: parsed, response_id })
}

/// Chat 转换的输入不含缓存；先对齐实际送达用量，日志仍保留上游含缓存口径。
pub(crate) fn converted_final_response_usage(
    response: &Value,
    usage: Option<RequestUsage>,
) -> Option<FinalResponseUsage> {
    let usage = usage?;
    if response["status"] != "completed"
        || response.get("error").is_some_and(|value| !value.is_null())
        || response.get("incomplete_details").is_some_and(|value| !value.is_null())
    {
        return None;
    }
    let delivered = usage_from_response_json(response)?;
    if delivered.input_tokens.checked_add(usage.cached_tokens) != Some(usage.input_tokens)
        || delivered.cached_tokens != usage.cached_tokens
        || delivered.output_tokens != usage.output_tokens
        || delivered.reasoning_tokens != usage.reasoning_tokens
        || usage.reasoning_tokens > usage.output_tokens
    {
        return None;
    }
    let response_id = response["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_graphic()))?;
    Some(FinalResponseUsage {
        usage,
        response_id: Some(response_id.to_owned()),
    })
}

/// 服务等级以实际答复为准，部分上游把等级放在 usage 里。
pub(crate) fn response_service_tier(value: &Value) -> Option<&str> {
    [
        value.get("service_tier"),
        value.pointer("/usage/service_tier"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|tier| !tier.is_empty())
}

/// 从非流式 Responses JSON（或 `response.completed` 的 data）里提取 usage 与实际 service_tier（#3065）。
pub fn usage_from_response_json(value: &Value) -> Option<RequestUsage> {
    let response_obj = value.get("response");
    let usage = response_obj
        .and_then(|response| response.get("usage"))
        .or_else(|| value.get("usage"))?;
    let mut parsed = usage_from_responses_usage(usage)?;
    parsed.service_tier = response_obj
        .and_then(response_service_tier)
        .or_else(|| response_service_tier(value))
        .map(str::to_string);
    Some(parsed)
}

/// Anthropic 的缓存写入总量与分时明细是同一批 token。兼容原始和桥接后摊平的两种字段。
pub(crate) fn cache_creation_tokens(usage: &Value) -> Option<u64> {
    let total = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64);
    if total.is_some_and(|tokens| tokens > 0) {
        return total;
    }
    let short = usage
        .get("cache_creation_5m_input_tokens")
        .or_else(|| usage.pointer("/cache_creation/ephemeral_5m_input_tokens"))
        .and_then(Value::as_u64);
    let long = usage
        .get("cache_creation_1h_input_tokens")
        .or_else(|| usage.pointer("/cache_creation/ephemeral_1h_input_tokens"))
        .and_then(Value::as_u64);
    if short.is_none() && long.is_none() {
        return total;
    }
    Some(short.unwrap_or(0).saturating_add(long.unwrap_or(0)))
}

/// Responses / Anthropic 形状的 usage 对象（input_tokens / output_tokens）。
fn usage_from_responses_usage(usage: &Value) -> Option<RequestUsage> {
    let input_tokens = usage.get("input_tokens").and_then(Value::as_u64)?;
    let output_tokens = usage.get("output_tokens").and_then(Value::as_u64)?;
    // Anthropic 形状：`input_tokens` 只是不含缓存的普通输入，总输入要加
    // 缓存读取和缓存写入；Responses 形状：`input_tokens` 已含缓存命中，
    // 不能重复累加（#3380）。
    let cache_read = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64);
    let cache_creation = cache_creation_tokens(usage);
    let total_input_tokens = input_tokens
        .checked_add(cache_read.unwrap_or(0))?
        .checked_add(cache_creation.unwrap_or(0))?;
    let cached_tokens = cache_read.or_else(|| {
        usage
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
    });
    let reasoning_tokens = usage
        .pointer("/output_tokens_details/reasoning_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(RequestUsage {
        input_tokens: total_input_tokens,
        output_tokens,
        cached_tokens: cached_tokens.unwrap_or(0),
        cached_tokens_known: cached_tokens.is_some(),
        cache_write_tokens: cache_creation.unwrap_or(0),
        cache_write_tokens_known: cache_creation.is_some(),
        reasoning_tokens,
        service_tier: None,
    })
}

/// 从任意响应 JSON 里尽力提取 usage（含 chat completions 的 prompt/completion 字段与 service_tier）。
pub fn usage_from_body_bytes(body: &[u8]) -> Option<RequestUsage> {
    let value: Value = serde_json::from_slice(body).ok()?;
    usage_from_body_json(&value)
}

pub(crate) fn usage_from_body_json(value: &Value) -> Option<RequestUsage> {
    if let Some(usage) = usage_from_response_json(value) {
        return Some(usage);
    }
    let mut parsed = usage_from_usage_value(value.get("usage")?)?;
    parsed.service_tier = response_service_tier(value).map(str::to_string);
    Some(parsed)
}

/// 从单个 usage 对象里提取用量：Responses / Anthropic 的 input/output 字段与
/// chat completions 的 prompt/completion 字段都认。流式转换器收尾时用它记账（#2803）。
pub fn usage_from_usage_value(usage: &Value) -> Option<RequestUsage> {
    if usage.get("input_tokens").and_then(Value::as_u64).is_some()
        && usage.get("output_tokens").and_then(Value::as_u64).is_some()
    {
        return usage_from_responses_usage(usage);
    }
    let input_tokens = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64)?;
    let output_tokens = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_u64)?;
    let cached_tokens = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .or_else(|| usage.pointer("/input_tokens_details/cached_tokens").and_then(Value::as_u64));
    let reasoning_tokens = usage
        .pointer("/completion_tokens_details/reasoning_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(RequestUsage {
        input_tokens: input_including_cache(input_tokens, cached_tokens.unwrap_or(0)),
        output_tokens,
        cached_tokens: cached_tokens.unwrap_or(0),
        cached_tokens_known: cached_tokens.is_some(),
        cache_write_tokens: 0,
        cache_write_tokens_known: false,
        reasoning_tokens,
        service_tier: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn display_model_maps_stale_provider_prefix_to_current_name() {
        let mut row = entry("display-model");
        row.model = "old-provider/kimi-k2".to_string();
        row.relay_id = "old-provider".to_string();
        row.relay_name = "新供应商".to_string();
        assert_eq!(row.display_model(), "新供应商/kimi-k2");

        // 名称没变：展示名保持原样，不重复拼接。
        row.relay_name = "old-provider".to_string();
        assert_eq!(row.display_model(), "old-provider/kimi-k2");

        // 无供应商 / 无名称 / 前缀对不上：原样返回，绝不误改。
        row.relay_name = String::new();
        assert_eq!(row.display_model(), "old-provider/kimi-k2");
        row.relay_id = String::new();
        row.relay_name = "新供应商".to_string();
        assert_eq!(row.display_model(), "old-provider/kimi-k2");
        row.relay_id = "relay-a".to_string();
        assert_eq!(row.display_model(), "old-provider/kimi-k2");

        // 非供应商前缀的内部模型名不受影响。
        row.model = "cpx-memory/extract".to_string();
        assert_eq!(row.display_model(), "cpx-memory/extract");
    }

    #[test]
    fn request_purpose_requires_explicit_unambiguous_evidence() {
        use super::{request_purpose, RequestPurpose::*};
        for (body, expected) in [
            (json!({"model":"cpx-memory/extract"}), Some(MemoryExtract)),
            (json!({"model":"cpx-memory/consolidation"}), Some(MemoryConsolidation)),
            (json!({"client_metadata":{"thread_source":"thread_title"}}), Some(ThreadTitle)),
            (json!({"client_metadata":{"x-codex-turn-metadata":r#"{"turn_trigger":"memory_stage1"}"#}}), Some(MemoryExtract)),
            (json!({"client_metadata":{"x-codex-turn-metadata":{"task_type":"memory_stage2"}}}), Some(MemoryConsolidation)),
            (json!({"client_metadata":{"thread_source":"thread_title","task_type":"memory_stage1"}}), None),
            (json!({"model":"gpt-6-luna","input":"memory_stage1"}), None),
        ] {
            assert_eq!(request_purpose(&body), expected);
        }
        let mut row = entry("purpose");
        let legacy = serde_json::to_value(&row).unwrap();
        assert!(legacy.get("purpose").is_none());
        assert!(legacy.get("locallyRejected").is_none());
        let old = serde_json::from_value::<RequestLogEntry>(legacy).unwrap();
        assert!(old.purpose.is_none() && !old.locally_rejected);
        row.purpose = Some(MemoryExtract);
        assert_eq!(serde_json::to_value(row).unwrap()["purpose"], "memoryExtract");
    }

    #[test]
    fn only_rejected_request_keeps_local_evidence_through_refresh_and_finish() {
        let _guard = request_log_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("requests.jsonl");
        set_request_log_path_for_tests(Some(path.clone()));
        let first = entry("rejected-memory");
        let second = entry("other-request");
        start_request(&first);
        start_request(&second);
        super::mark_local_rejection(&first.id);
        update_running(&first);
        finish_request(&first);
        finish_request(&second);
        set_request_log_path_for_tests(None);
        let rows = super::read_request_logs_at(&path, 10).unwrap();
        assert!(rows.iter().any(|row| row.id == first.id && row.locally_rejected));
        assert!(rows.iter().any(|row| row.id == second.id && !row.locally_rejected));
    }

    #[test]
    fn context_summary_stays_with_the_exact_live_request() {
        let request = entry("context-summary-exact");
        let other = entry("context-summary-concurrent");
        start_request(&request);
        start_request(&other);
        update_running_context(&request.id, &serde_json::json!({"input": "never persist this text"}));
        update_running(&request);
        let mut live = live_requests().lock().unwrap();
        let saved = live.remove(&request.id).unwrap();
        let other = live.remove(&other.id).unwrap();
        assert!(saved.context_summary.is_some());
        assert!(other.context_summary.is_none());
        assert!(!serde_json::to_string(&saved.context_summary).unwrap().contains("never persist"));
    }

    fn entry(id: &str) -> RequestLogEntry {
        RequestLogEntry {
            route: None,
            purpose: None,
            locally_rejected: false,
            context_summary: None,
            id: id.to_string(),
            timestamp_ms: 0,
            started_at_ms: 0,
            duration_ms: 0,
            method: "POST".to_string(),
            path: "/v1/responses".to_string(),
            status_code: 200,
            success: true,
            stream: true,
            model: "gpt-6.1-sol".to_string(),
            thread_id: Some("thread-1".to_string()),
            upstream_model: "gpt-6.1-sol".to_string(),
            relay_id: "relay-a".to_string(),
            relay_name: "供应商 4".to_string(),
            account_identity: None,
            wire_api: "Responses".to_string(),
            attempts: 2,
            auto_retries: 1,
            retry_reasons: vec!["upstream_stream_failed:server_is_overloaded".to_string()],
            attempt_details: Vec::new(),
            state: None,
            first_token_ms: Some(120),
            upstream_started_at_ms: None,
            estimated_output_tokens: None,
            phase: None,
            error: None,
            stream_outcome: None,
            usage: Some(RequestUsage {
                input_tokens: 1000,
                output_tokens: 200,
                cached_tokens: 900,
                cached_tokens_known: true,
                cache_write_tokens: 0,
                cache_write_tokens_known: false,
                reasoning_tokens: 50,
                service_tier: None,
            }),
            cache_hit_ratio: None,
            final_response_evidence: None,
            final_response_id: None,
            agent: None,
            request_body_bytes: None,
            inline_image_count: None,
            inline_image_bytes: None,
            payload_shrunk: None,
        }
    }

    #[test]
    fn status_bar_only_projects_a_short_account_fingerprint() {
        let hash = "abcdef01".repeat(8);
        assert_eq!(status_account_tag(Some(&hash)), Some("abcdef"));
        assert_eq!(status_account_tag(Some("not-an-identity")), None);
        assert_eq!(status_account_tag(Some(&"x".repeat(64))), None);
        assert_eq!(status_account_tag(None), None);
    }

    #[test]
    fn status_bar_follows_the_actual_account_across_retries_with_the_same_relay() {
        let _guard = request_log_test_guard();
        let mut request = entry("status-actual-account");
        request.model = "stable/gpt-6".into();
        let trace = RequestTrace {
            relay_id: "stable".into(),
            relay_name: "ChatGPT · example01@example.test".into(),
            ..Default::default()
        };
        start_request(&request);
        for tag in ["123abc", "456def"] {
            let identity = format!("{tag}{}", "0".repeat(58));
            publish_gateway_attempt(&request.id, &trace, true, Some(&identity));
            let snapshot = proxy_status_snapshot();
            let row = snapshot["requests"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == request.id)
                .unwrap();
            assert_eq!(row["accountTag"], tag);
            assert_eq!(row["relayName"], "ChatGPT · ex****01@example.test");
            assert_eq!(row["model"], "ChatGPT · ex****01@example.test/gpt-6");
            assert!(!row.to_string().contains(&identity));
        }
        let original = live_requests().lock().unwrap().remove(&request.id).unwrap();
        assert_eq!(original.relay_name, trace.relay_name);
    }

    #[test]
    fn final_usage_keeps_only_the_identity_of_the_actual_gateway_attempt() {
        let mut running = entry("usage-account");
        running.account_identity = Some("account-b".into());
        let mut finished = entry("usage-account");
        finished.merge_running_attempts(&running);
        assert_eq!(finished.account_identity.as_deref(), Some("account-b"));
        let saved = serde_json::to_value(&finished).unwrap();
        assert_eq!(saved["accountIdentity"], "account-b");

        // 终态已明确来自另一家时不能套上旧账号。较新的实际重试则连同供应商一起接管归属。
        let mut other = entry("usage-account");
        other.relay_id = "relay-other".into();
        other.merge_running_attempts(&running);
        assert!(other.account_identity.is_none());
        running.attempts += 1;
        other.merge_running_attempts(&running);
        assert_eq!(other.relay_id, running.relay_id);
        assert_eq!(other.account_identity, running.account_identity);

        running.attempts += 1;
        running.account_identity = None;
        other.merge_running_attempts(&running);
        assert!(other.account_identity.is_none());
        let saved = serde_json::to_value(other).unwrap();
        assert!(saved.get("accountIdentity").is_none());
    }

    #[test]
    fn final_response_evidence_round_trip_and_legacy_absence() {
        let legacy = serde_json::to_value(entry("legacy")).unwrap();
        assert!(legacy.get("finalResponseEvidence").is_none());
        assert!(legacy.get("finalResponseId").is_none());
        let mut row: RequestLogEntry = serde_json::from_value(legacy).unwrap();
        assert!(row.final_response_evidence.is_none());
        assert!(row.final_response_id.is_none());
        for marker in [FINAL_RESPONSE_EVIDENCE_V1, FINAL_RESPONSE_SUPPLIER_EVIDENCE_V1] {
            row.final_response_evidence = Some(marker.to_string());
            row.final_response_id = Some("resp_delivered".to_string());
            let raw = serde_json::to_value(&row).unwrap();
            assert_eq!(raw["finalResponseEvidence"], marker);
            assert_eq!(raw["finalResponseId"], "resp_delivered");
            let parsed: RequestLogEntry = serde_json::from_value(raw).unwrap();
            assert_eq!(parsed.final_response_id.as_deref(), Some("resp_delivered"));
            assert_eq!(parsed.final_response_evidence.as_deref(), Some(marker));
        }
    }

    #[test]
    fn chat_usage_includes_separate_cache_reads_once() {
        for (prompt, cached, total) in [
            (117_609, 433_920, 551_529),
            (551_529, 433_920, 551_529),
            (90, 90, 90),
            (0, 90, 90),
            (90, 0, 90),
            (1, u64::MAX, u64::MAX),
        ] {
            let body = json!({"service_tier": "priority", "usage": {
                "prompt_tokens": prompt, "completion_tokens": 3155,
                "prompt_tokens_details": {"cached_tokens": cached},
                "completion_tokens_details": {"reasoning_tokens": 42}
            }});
            let usage = usage_from_body_bytes(body.to_string().as_bytes()).unwrap();
            assert_eq!(usage.input_tokens, total);
            assert_eq!(usage.cached_tokens, cached);
            assert_eq!(usage.output_tokens, 3155);
            assert_eq!(usage.reasoning_tokens, 42);
            assert_eq!(usage.service_tier.as_deref(), Some("priority"));
            assert_eq!(usage.cache_hit_ratio(), Some(cached as f64 / total as f64));
        }
    }

    #[test]
    fn legacy_request_log_readers_repair_cached_input_and_stale_ratios() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("request-log.jsonl");
        let mut row = entry("legacy");
        row.wire_api = "ChatCompletions".into();
        row.usage.as_mut().unwrap().input_tokens = 100;
        row.cache_hit_ratio = Some(9.0);
        let line = format!("{}\n", serde_json::to_string(&row).unwrap());
        std::fs::write(&path, &line).unwrap();
        for entries in [
            read_request_logs_at(&path, 1).unwrap(),
            read_recent_request_logs_at(&path, 1).unwrap(),
            read_request_log_page_at(&path, 1, &RequestLogFilter::default()).unwrap().entries,
        ] {
            assert_eq!(entries[0].usage.as_ref().unwrap().input_tokens, 1000);
            assert_eq!(entries[0].cache_hit_ratio, Some(0.9));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), line);
    }

    #[test]
    fn usage_from_responses_usage_anthropic_adds_cache_read_and_write() {
        // Anthropic 形状：input_tokens 不含缓存，总输入 = input + cache_read + cache_creation。
        let usage = usage_from_usage_value(&json!({
            "input_tokens": 2,
            "output_tokens": 109,
            "cache_read_input_tokens": 579209,
            "cache_creation_input_tokens": 1234
        }))
        .unwrap();
        assert_eq!(usage.input_tokens, 2 + 579209 + 1234);
        assert_eq!(usage.cached_tokens, 579209);
        assert!(usage.cached_tokens_known);
        assert_eq!(usage.cache_write_tokens, 1234);
        assert!(usage.cache_write_tokens_known);
        // 只有 cache_read 时也要加上。
        let usage = usage_from_usage_value(&json!({
            "input_tokens": 2,
            "output_tokens": 109,
            "cache_read_input_tokens": 579209
        }))
        .unwrap();
        assert_eq!(usage.input_tokens, 579211);
        assert_eq!(usage.cached_tokens, 579209);
        assert_eq!(usage.cache_write_tokens, 0);
        assert!(!usage.cache_write_tokens_known);
    }

    #[test]
    fn usage_from_responses_usage_responses_keeps_input_untouched() {
        // Responses 形状：input_tokens 已含缓存命中，不能重复累加。
        let usage = usage_from_usage_value(&json!({
            "input_tokens": 100,
            "output_tokens": 10,
            "input_tokens_details": {"cached_tokens": 88}
        }))
        .unwrap();
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.cached_tokens, 88);
        assert!(usage.cached_tokens_known);
    }

    #[test]
    fn final_response_usage_requires_explicit_complete_counts_and_success() {
        let complete = json!({"status":"completed","usage":{
            "input_tokens":12,"output_tokens":3,"input_tokens_details":{"cached_tokens":0}
        }});
        assert_eq!(
            final_response_usage(&complete).unwrap().usage.cached_tokens,
            0
        );
        let long = "response".repeat(96);
        for (id, expected) in [
            ("resp_ok", Some("resp_ok")),
            ("", None),
            ("two words", None),
            (long.as_str(), Some(long.as_str())),
        ] {
            let mut response = complete.clone();
            response["id"] = json!(id);
            assert_eq!(
                final_response_usage(&response)
                    .unwrap()
                    .response_id
                    .as_deref(),
                expected
            );
        }
        for pointer in [
            "/status",
            "/usage/input_tokens",
            "/usage/output_tokens",
            "/usage/input_tokens_details/cached_tokens",
        ] {
            let mut missing = complete.clone();
            *missing.pointer_mut(pointer).unwrap() = Value::Null;
            assert!(final_response_usage(&missing).is_none(), "{pointer}");
        }
        for status in ["in_progress", "incomplete", "failed"] {
            let mut failed = complete.clone();
            failed["status"] = json!(status);
            assert!(final_response_usage(&failed).is_none());
        }
        for (pointer, invalid) in [
            ("/usage/input_tokens_details/cached_tokens", json!(13)),
            ("/usage/input_tokens", json!(-1)),
            ("/usage/output_tokens", json!("3")),
        ] {
            let mut failed = complete.clone();
            *failed.pointer_mut(pointer).unwrap() = invalid;
            assert!(final_response_usage(&failed).is_none());
        }
        let mut failed = complete;
        failed["error"] = json!({"code":"server_error"});
        assert!(final_response_usage(&failed).is_none());
    }

    #[test]
    fn final_response_supplier_receipt_preserves_unknown_cache() {
        let mut response = json!({"id":"resp_supplier","status":"completed",
            "usage":{"input_tokens":12,"output_tokens":3}});
        let terminal = final_response_usage(&response).unwrap();
        assert_eq!(terminal.response_id.as_deref(), Some("resp_supplier"));
        assert!(!terminal.usage.cached_tokens_known);
        assert_eq!(terminal.usage.cache_hit_ratio(), None);
        for id in ["", "two words"] {
            response["id"] = json!(id);
            assert!(final_response_usage(&response).is_none());
        }
        response["id"] = json!("resp_supplier");
        for status in ["in_progress", "incomplete", "failed"] {
            response["status"] = json!(status);
            assert!(final_response_usage(&response).is_none());
        }
    }

    #[test]
    fn request_usage_distinguishes_missing_and_explicit_zero_cache() {
        for (usage, known) in [
            (json!({"input_tokens": 10, "output_tokens": 2}), false),
            (json!({"input_tokens": 10, "output_tokens": 2,
                "input_tokens_details": {"cached_tokens": 0}}), true),
            (json!({"prompt_tokens": 10, "completion_tokens": 2}), false),
            (json!({"prompt_tokens": 10, "completion_tokens": 2,
                "prompt_tokens_details": {"cached_tokens": 0}}), true),
        ] {
            let parsed = usage_from_usage_value(&usage).unwrap();
            assert_eq!(parsed.cached_tokens, 0);
            assert_eq!(parsed.cached_tokens_known, known);
            assert_eq!(serde_json::to_value(&parsed).unwrap()["cachedTokensKnown"], known);
            assert_eq!(parsed.cache_hit_ratio(), known.then_some(0.0));
        }
        let legacy: RequestUsage = serde_json::from_value(json!({
            "inputTokens": 10, "outputTokens": 2, "cachedTokens": 0
        }))
        .unwrap();
        assert!(!legacy.cached_tokens_known);
    }

    #[test]
    fn upstream_model_binding_uses_mutated_body_and_is_not_deserialized() {
        let mut trace = RequestTrace::default();
        let mut body = json!({"model":"before-middleware"});
        body["model"] = json!("after-middleware");
        trace.bind_upstream_model(&body);
        assert_eq!(trace.upstream_model, "after-middleware");
        assert!(trace.upstream_model_bound);
        let mut raw = serde_json::to_value(&trace).unwrap();
        assert!(raw.get("upstreamModelBound").is_none());
        raw["upstreamModelBound"] = json!(true);
        let restored: RequestTrace = serde_json::from_value(raw).unwrap();
        assert!(!restored.upstream_model_bound);
        trace.bind_upstream_model(&json!({}));
        assert!(!trace.upstream_model_bound);
        assert!(trace.upstream_model.is_empty());
    }

    #[test]
    fn appending_records_physical_time_without_reordering_completion_times() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("request-log.jsonl");
        let before = crate::launcher::current_time_ms();
        for completed in [200, 100] {
            let mut row = entry(&completed.to_string());
            row.timestamp_ms = completed;
            append_request_log_at(&path, &row).unwrap();
        }
        let after = crate::launcher::current_time_ms();
        let rows: Vec<Value> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[0]["timestampMs"], 200);
        assert_eq!(rows[1]["timestampMs"], 100);
        let first = rows[0]["appendedAtMs"].as_u64().unwrap();
        let last = rows[1]["appendedAtMs"].as_u64().unwrap();
        assert!(before <= first && first <= last && last <= after);
    }

    #[test]
    fn page_keeps_latest_starts_but_cursor_tracks_last_append() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(REQUEST_LOG_FILE);
        for index in 0..300 {
            let mut fast = entry(&format!("fast-{index}"));
            fast.started_at_ms = 100 + index;
            fast.finish(fast.started_at_ms + 1);
            append_request_log_at(&path, &fast).unwrap();
        }
        let filter = RequestLogFilter::default();
        let before = read_request_log_page_at(&path, 300, &filter).unwrap();
        let mut slow = entry("slow");
        slow.started_at_ms = 30;
        slow.finish(500);
        append_request_log_at(&path, &slow).unwrap();
        let delta = read_request_logs_after_at(&path, &filter, &before.cursor.unwrap()).unwrap().unwrap();
        assert_eq!(delta.oldest_ms, Some(30));
        for limit in [2, 300] {
            let page = read_request_log_page_at(&path, limit, &filter).unwrap();
            assert!(page.more);
            assert_eq!(page.oldest_ms, Some(30));
            assert_eq!(page.cursor.as_ref().unwrap().id, "slow");
            assert_eq!(page.entries.len(), limit);
            assert_eq!(page.entries[0].id, "fast-299");
            assert_eq!(page.entries.last().unwrap().id, format!("fast-{}", 300 - limit));
        }
    }

    #[test]
    fn usage_and_logs_share_the_completion_day_across_midnight() {
        use crate::gateway::usage::{UsageStore, local_day, record_entry_in};
        let temp = tempfile::tempdir().unwrap();
        let store = UsageStore::at(temp.path().join("usage.json"));
        let mut low = 1_790_000_000_000;
        let previous_day = local_day(low);
        let mut midnight = low + 90_000_000;
        while low + 1 < midnight {
            let middle = (low + midnight) / 2;
            if local_day(middle) == previous_day {
                low = middle;
            } else {
                midnight = middle;
            }
        }
        let today = RequestLogFilter { since_ms: Some(midnight), ..Default::default() };
        let yesterday = RequestLogFilter { until_ms: Some(midnight), ..Default::default() };
        let mut row = entry("overnight");
        row.started_at_ms = low;
        row.timestamp_ms = midnight;
        row.state = Some("running".into());
        assert!(yesterday.matches(&row) && !today.matches(&row));
        row.finish(midnight);
        let path = temp.path().join(REQUEST_LOG_FILE);
        append_request_log_at(&path, &row).unwrap();
        record_entry_in(&store, &row).unwrap();
        let summary = store.summary(&local_day(midnight), Some(1), &Default::default()).unwrap();
        assert_eq!(summary.totals.calls, 1);
        let current = read_request_log_page_at(&path, 1, &today).unwrap();
        assert_eq!(current.entries[0].id, row.id);
        assert!(read_request_log_page_at(&path, 1, &yesterday).unwrap().entries.is_empty());
        for missing in ["startedAtMs", "timestampMs"] {
            let mut legacy = serde_json::to_value(&row).unwrap();
            legacy.as_object_mut().unwrap().remove(missing);
            let legacy: RequestLogEntry = serde_json::from_value(legacy).unwrap();
            assert_eq!(today.matches(&legacy), missing == "startedAtMs");
            assert_eq!(yesterday.matches(&legacy), missing == "timestampMs");
        }
    }

    #[test]
    fn page_filters_by_time_agent_provider_and_model() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("request-log.jsonl");
        let mut rows = Vec::new();
        for (index, (agent, relay, model)) in [
            (None, "relay-a", "gpt-6.1-sol"),
            (Some("claude"), "relay-a", "kimi-k2"),
            (Some("claude"), "relay-b", "Kimi-K2"),
            (Some("grok"), "relay-b", "glm-4.6"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut row = entry(&format!("e{index}"));
            row.started_at_ms = 1_000 * (index as u64 + 1);
            row.agent = agent.map(str::to_string);
            row.relay_id = relay.to_string();
            row.upstream_model = model.to_string();
            rows.push(row);
        }
        for row in &rows {
            append_request_log_at(&path, row).unwrap();
        }
        let ids = |page: &RequestLogPage| page.entries.iter().map(|entry| entry.id.clone()).collect::<Vec<_>>();

        let all = read_request_log_page_at(&path, 10, &RequestLogFilter::default()).unwrap();
        assert_eq!(ids(&all), vec!["e3", "e2", "e1", "e0"]);
        assert!(!all.more);
        assert_eq!(all.oldest_ms, Some(1_000));

        let codex = RequestLogFilter { agent: Some("codex".to_string()), ..Default::default() };
        assert_eq!(ids(&read_request_log_page_at(&path, 10, &codex).unwrap()), vec!["e0"], "没写 Agent 的算 Codex");

        let kimi = RequestLogFilter { model: Some("kimi-k2".to_string()), ..Default::default() };
        assert_eq!(ids(&read_request_log_page_at(&path, 10, &kimi).unwrap()), vec!["e2", "e1"], "模型名忽略大小写");

        let unknown = RequestLogFilter { model: Some(String::new()), ..Default::default() };
        let mut image = entry("image");
        image.upstream_model.clear();
        assert!(!unknown.matches(&image));
        image.model = "  ".into();
        assert!(unknown.matches(&image));

        let relay = RequestLogFilter { relay_id: Some("relay-b".to_string()), since_ms: Some(3_500), ..Default::default() };
        assert_eq!(ids(&read_request_log_page_at(&path, 10, &relay).unwrap()), vec!["e3"]);

        let bounded = RequestLogFilter {
            since_ms: Some(2_000),
            until_ms: Some(4_000),
            ..Default::default()
        };
        let page = read_request_log_page_at(&path, 2, &bounded).unwrap();
        assert_eq!(ids(&page), vec!["e2", "e1"]);
        assert!(!page.more);

        let limited = read_request_log_page_at(&path, 2, &RequestLogFilter::default()).unwrap();
        assert_eq!(ids(&limited), vec!["e3", "e2"]);
        assert!(limited.more, "符合条件的不止这些");
        assert_eq!(limited.oldest_ms, Some(1_000), "最早一条按整个文件算");

        append_request_log_at(&path, &image).unwrap();
        assert_eq!(ids(&read_request_log_page_at(&path, 10, &unknown).unwrap()), vec!["image"]);
    }

    #[test]
    fn delta_reads_only_lines_after_cursor_and_resets_when_log_changes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("request-log.jsonl");
        let ids = |entries: &[RequestLogEntry]| entries.iter().map(|entry| entry.id.clone()).collect::<Vec<_>>();
        let row = |id: &str, started: u64, relay: &str| {
            let mut row = entry(id);
            row.started_at_ms = started;
            row.relay_id = relay.to_string();
            row
        };
        append_request_log_at(&path, &row("e0", 1_000, "relay-a")).unwrap();
        append_request_log_at(&path, &row("e1", 2_000, "relay-b")).unwrap();
        let page = read_request_log_page_at(&path, 10, &RequestLogFilter::default()).unwrap();
        let cursor = page.cursor.clone().expect("非空日志要给游标");
        assert_eq!(cursor.id, "e1", "游标指向文件里最后一条");

        // 没有新记录：空结果、游标不变。
        let idle = read_request_logs_after_at(&path, &RequestLogFilter::default(), &cursor).unwrap().unwrap();
        assert!(idle.entries.is_empty());
        assert_eq!(idle.cursor, cursor);

        // 新写入的按条件筛；长请求开始得早、写得晚，也照样读到；游标跟到最后一行（不论是否符合条件）。
        append_request_log_at(&path, &row("e2", 3_000, "relay-a")).unwrap();
        append_request_log_at(&path, &row("e3", 500, "relay-a")).unwrap();
        append_request_log_at(&path, &row("e4", 4_000, "relay-b")).unwrap();
        let relay_a = RequestLogFilter { relay_id: Some("relay-a".to_string()), ..Default::default() };
        let delta = read_request_logs_after_at(&path, &relay_a, &cursor).unwrap().unwrap();
        assert_eq!(ids(&delta.entries), vec!["e3", "e2"], "新写入的倒序返回，供应商条件照常生效");
        assert_eq!(delta.cursor.id, "e4");
        let full = read_request_log_page_at(&path, 10, &RequestLogFilter::default()).unwrap();
        assert_eq!(full.cursor.as_ref(), Some(&delta.cursor), "增量游标和整页读的一致");

        // 日志被清空或改写过：游标对不上，要求整页重读。
        clear_request_logs_at(&path).unwrap();
        assert!(read_request_logs_after_at(&path, &RequestLogFilter::default(), &delta.cursor).unwrap().is_none());
        for index in 0..6 {
            append_request_log_at(&path, &row(&format!("n{index}"), 10_000 + index, "relay-a")).unwrap();
        }
        assert!(
            read_request_logs_after_at(&path, &RequestLogFilter::default(), &delta.cursor).unwrap().is_none(),
            "同一偏移上换成了别的记录"
        );
    }

    #[test]
    fn page_unknown_provider_filter_only_keeps_requests_without_relay() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("request-log.jsonl");
        for (index, relay) in ["relay-a", "", "relay-b", "  ", ""].into_iter().enumerate() {
            let mut row = entry(&format!("e{index}"));
            row.started_at_ms = 1_000 * (index as u64 + 1);
            row.relay_id = relay.to_string();
            row.relay_name = if relay.is_empty() { String::new() } else { format!("name-{relay}") };
            append_request_log_at(&path, &row).unwrap();
        }
        let ids = |filter: &RequestLogFilter| {
            read_request_log_page_at(&path, 10, filter)
                .unwrap()
                .entries
                .into_iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>()
        };

        let unknown = RequestLogFilter { relay_unknown: true, ..Default::default() };
        assert_eq!(ids(&unknown), vec!["e4", "e3", "e1"], "「未知」只留没有供应商的请求");
        let ranged = RequestLogFilter { relay_unknown: true, since_ms: Some(3_500), ..Default::default() };
        assert_eq!(ids(&ranged), vec!["e4", "e3"], "时间段照常生效");
        assert_eq!(ids(&RequestLogFilter::default()).len(), 5, "不筛供应商仍是全部");
        let named = RequestLogFilter { relay_id: Some("relay-b".to_string()), ..Default::default() };
        assert_eq!(ids(&named), vec!["e2"], "普通供应商 id 筛选不变");
    }

    #[test]
    fn attempt_details_round_trip_and_legacy_entries_default_empty() {
        let mut retried = entry("retried");
        retried.attempt_details.push(RequestAttemptDetail {
            attempt: 1,
            code: Some("server_is_overloaded".to_string()),
            message: Some("Our servers are currently overloaded.".to_string()),
            delay_ms: Some(250),
        });
        let raw = serde_json::to_value(&retried).unwrap();
        assert_eq!(raw["attemptDetails"][0]["attempt"], json!(1));
        assert_eq!(
            raw["attemptDetails"][0]["code"],
            json!("server_is_overloaded")
        );
        assert_eq!(raw["attemptDetails"][0]["delayMs"], json!(250));
        retried.upstream_started_at_ms = Some(1_700_000_000_123);
        retried.started_at_ms = 1_700_000_000_123 - 9_000;
        let raw = serde_json::to_value(&retried).unwrap();
        assert_eq!(raw["upstreamStartedAtMs"], json!(1_700_000_000_123u64));
        let parsed: RequestLogEntry = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(parsed.upstream_started_at_ms, retried.upstream_started_at_ms);
        let parsed: RequestLogEntry = serde_json::from_value(raw).unwrap();
        assert_eq!(parsed.attempt_details, retried.attempt_details);

        // 旧日志没有 attemptDetails：读入后为空，且空明细不写盘。
        let mut legacy = serde_json::to_value(entry("legacy")).unwrap();
        legacy.as_object_mut().unwrap().remove("attemptDetails");
        let parsed: RequestLogEntry = serde_json::from_value(legacy).unwrap();
        assert!(parsed.attempt_details.is_empty());
        let empty = serde_json::to_value(entry("empty")).unwrap();
        assert!(empty.get("attemptDetails").is_none());
    }

    #[test]
    fn appends_reads_and_clears_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        let mut first = entry("first");
        first.finish(120);
        assert_eq!(first.duration_ms, 120);
        assert_eq!(first.cache_hit_ratio, Some(0.9));
        append_request_log_at(&path, &first).unwrap();
        append_request_log_at(&path, &entry("second")).unwrap();

        let logs = read_request_logs_at(&path, 10).unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].id, "second", "按时间倒序");
        assert_eq!(logs[1].id, "first");
        assert_eq!(logs[1].duration_ms, 120);
        assert_eq!(read_request_logs_at(&path, 1).unwrap().len(), 1);

        clear_request_logs_at(&path).unwrap();
        assert!(read_request_logs_at(&path, 10).unwrap().is_empty());
        assert!(clear_request_logs_at(&path).is_ok());
    }

    #[test]
    fn live_requests_are_visible_until_finished() {
        let _guard = request_log_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(REQUEST_LOG_FILE);
        set_request_log_path_for_tests(Some(path.clone()));

        let mut running = entry("live-1");
        running.state = Some("running".to_string());
        running.success = false;
        start_request(&running);
        update_running_output_estimate("live-1", 42);
        update_running_retry("live-1", 2, 1, vec!["upstream_buffered_overload".to_string()]);
        let visible = read_request_logs(10).unwrap();
        assert!(visible.iter().any(|item| item.id == "live-1" && item.state.as_deref() == Some("running")));
        assert!(visible.iter().any(|item| item.estimated_output_tokens == Some(42)));
        assert!(visible.iter().any(|item| item.attempts == 2 && item.auto_retries == 1));

        let mut finished = running.clone();
        finished.success = true;
        finished.finish(200);
        finish_request(&finished);
        assert!(running_requests().is_empty());
        let entries = read_request_logs(10).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].state.as_deref(), Some("success"));

        set_request_log_path_for_tests(None);
    }

    #[test]
    fn many_active_requests_keep_actual_supplier_and_first_token() {
        let _guard = request_log_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(REQUEST_LOG_FILE);
        set_request_log_path_for_tests(Some(path.clone()));
        for index in 0..96 {
            start_request(&entry(&format!("active-{index:03}")));
        }
        let trace = RequestTrace {
            relay_id: "actual-relay".into(),
            relay_name: "Actual relay".into(),
            upstream_model: "actual-model".into(),
            wire_api: "responses".into(),
            ..Default::default()
        };
        update_running_route("active-000", &trace, true);
        assert_eq!(running_requests().len(), 96);
        let mut finished = entry("active-000");
        finished.relay_id.clear();
        finished.first_token_ms = None;
        finish_request(&finished);
        let saved = read_request_logs_at(&path, 1).unwrap().pop().unwrap();
        assert_eq!(saved.relay_id, "actual-relay");
        assert_eq!(saved.upstream_model, "actual-model");
        assert_eq!(saved.first_token_ms, Some(120));
        let mut final_route = entry("active-001");
        final_route.relay_id = "final-relay".into();
        finish_request(&final_route);
        assert_eq!(
            read_request_logs_at(&path, 1).unwrap()[0].relay_id,
            "final-relay"
        );
        for index in 2..96 {
            finish_request(&entry(&format!("active-{index:03}")));
        }
        assert!(running_requests().is_empty());
        set_request_log_path_for_tests(None);
    }

    #[test]
    fn live_route_and_snapshot_updates_preserve_stream_progress() {
        let _guard = request_log_test_guard();
        let mut running = entry("live-route-progress");
        running.first_token_ms = None;
        running.phase = Some("requesting".to_string());
        start_request(&running);
        let mut trace = RequestTrace {
            relay_id: "selected-relay".to_string(),
            relay_name: "Selected relay".to_string(),
            upstream_model: "real-model".to_string(),
            wire_api: "responses".to_string(),
            ..Default::default()
        };
        update_running_route(&running.id, &trace, true);
        let selected = running_requests().into_iter().find(|row| row.id == running.id).unwrap();
        assert_eq!(selected.relay_id, trace.relay_id);
        assert_eq!(selected.relay_name, trace.relay_name);
        assert_eq!(selected.upstream_model, trace.upstream_model);
        assert_eq!(selected.wire_api, trace.wire_api);
        assert!(selected.stream);
        assert!(selected.first_token_ms.is_none());
        assert_eq!(selected.phase.as_deref(), Some("requesting"));

        update_running_first_token(&running.id);
        update_running_output_estimate(&running.id, 42);
        update_running_retry(&running.id, 2, 1, vec!["overload".to_string()]);
        trace.relay_id = "fallback-relay".to_string();
        update_running_route(&running.id, &trace, true);
        let generating = running_requests().into_iter().find(|row| row.id == running.id).unwrap();
        assert_eq!(generating.relay_id, "fallback-relay");
        assert_eq!(generating.phase.as_deref(), Some("generating"));
        assert_eq!(generating.estimated_output_tokens, Some(42));
        assert_eq!(generating.attempts, 2);
        assert_eq!(generating.auto_retries, 1);
        assert_eq!(generating.retry_reasons, vec!["overload"]);

        // record_upstream 的本地快照仍没有预读期间的生成进度。
        running.relay_id = trace.relay_id;
        update_running(&running);
        let updated = running_requests().into_iter().find(|row| row.id == running.id).unwrap();
        assert_eq!(updated.first_token_ms, generating.first_token_ms);
        assert!(updated.first_token_ms.is_some());
        assert_eq!(updated.phase.as_deref(), Some("generating"));
        assert_eq!(updated.estimated_output_tokens, Some(42));
        live_requests().lock().unwrap().remove(&running.id);
        update_running_route(&running.id, &RequestTrace::default(), false);
        assert!(!running_requests().iter().any(|row| row.id == running.id));
    }

    #[test]
    fn interrupted_utf8_row_does_not_hide_or_consume_completed_requests() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("requests.jsonl");
        append_request_log_at(&path, &entry("before")).unwrap();
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"relayName\":\"\xe6\xb5").unwrap();
        drop(file);

        let first = read_request_log_page_at(&path, 10, &Default::default()).unwrap();
        assert_eq!(first.entries.len(), 1);
        let cursor = first.cursor.unwrap();
        assert_eq!(cursor.id, "before");
        append_request_log_at(&path, &entry("after")).unwrap();
        for rows in [
            read_request_logs_at(&path, 10).unwrap(),
            read_recent_request_logs_at(&path, 10).unwrap(),
            read_request_log_page_at(&path, 10, &Default::default()).unwrap().entries,
        ] {
            assert_eq!(
                rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
                ["after", "before"]
            );
        }
        let delta = read_request_logs_after_at(&path, &Default::default(), &cursor).unwrap().unwrap();
        assert_eq!(delta.entries.len(), 1);
        assert_eq!(delta.entries[0].id, "after");
    }

    #[test]
    fn recent_logs_read_only_the_tail_and_match_full_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        assert!(read_recent_request_logs_at(&path, 5).unwrap().is_empty());

        // 每条约 8KB，60 条超过末尾窗口（256KB），走「从中间开始读」的分支。
        let padding = "x".repeat(8 * 1024);
        for index in 0..60 {
            let mut item = entry(&format!("tail-{index}"));
            item.relay_name = format!("{padding}-{index}");
            append_request_log_at(&path, &item).unwrap();
        }
        let recent = read_recent_request_logs_at(&path, 5).unwrap();
        let ids: Vec<&str> = recent.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["tail-59", "tail-58", "tail-57", "tail-56", "tail-55"]);

        // 末尾窗口凑不够时退回整文件读取，结果和完整读取一致。
        let many = read_recent_request_logs_at(&path, 50).unwrap();
        let full = read_request_logs_at(&path, 50).unwrap();
        assert_eq!(
            many.iter().map(|item| &item.id).collect::<Vec<_>>(),
            full.iter().map(|item| &item.id).collect::<Vec<_>>()
        );
        assert_eq!(many.len(), 50);
    }

    #[test]
    fn recent_logs_incremental_tail_reuses_cache_and_handles_append_truncate_and_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        for index in 0..5 {
            append_request_log_at(&path, &entry(&format!("init-{index}"))).unwrap();
        }

        TEST_RECENT_TAIL_FULL_SCANS.with(|count| count.set(0));
        let first = read_recent_request_logs_at(&path, 3).unwrap();
        assert_eq!(
            first.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
            ["init-4", "init-3", "init-2"]
        );
        assert_eq!(TEST_RECENT_TAIL_FULL_SCANS.with(|c| c.get()), 1);

        // 同一路径反复轮询不应挤掉自身的缓存。
        for _ in 0..RECENT_TAIL_CACHE_PATHS * 2 {
            assert_eq!(read_recent_request_logs_at(&path, 3).unwrap().len(), 3);
        }
        assert_eq!(TEST_RECENT_TAIL_FULL_SCANS.with(|c| c.get()), 1);

        // 文件无变化时再次读取，不应重新触发全尾部扫描。
        let second = read_recent_request_logs_at(&path, 3).unwrap();
        assert_eq!(
            second.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
            ["init-4", "init-3", "init-2"]
        );
        assert_eq!(
            TEST_RECENT_TAIL_FULL_SCANS.with(|c| c.get()),
            1,
            "文件未变化时应复用增量 tail 缓存，避免重扫"
        );

        // 追加新行后只做增量读取，不触发全尾部扫描。
        append_request_log_at(&path, &entry("appended-5")).unwrap();
        append_request_log_at(&path, &entry("appended-6")).unwrap();
        let third = read_recent_request_logs_at(&path, 4).unwrap();
        assert_eq!(
            third.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
            ["appended-6", "appended-5", "init-4", "init-3"]
        );
        assert_eq!(
            TEST_RECENT_TAIL_FULL_SCANS.with(|c| c.get()),
            1,
            "仅追加新行时应按偏移增量读取，避免全尾部重扫"
        );

        // 截断或轮转替换后必须自动失效并读取到新内容。
        clear_request_logs_at(&path).unwrap();
        assert!(read_recent_request_logs_at(&path, 5).unwrap().is_empty());
        append_request_log_at(&path, &entry("rotated-0")).unwrap();
        let rotated = read_recent_request_logs_at(&path, 5).unwrap();
        assert_eq!(
            rotated.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
            ["rotated-0"]
        );

        // 原地覆写同长度/更短内容也能正确感知。
        let mut short_item = entry("short-a");
        short_item.model = "m1".to_string();
        let raw = format!("{}\n", serde_json::to_string(&short_item).unwrap());
        std::fs::write(&path, &raw).unwrap();
        let overwritten = read_recent_request_logs_at(&path, 5).unwrap();
        assert_eq!(
            overwritten.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
            ["short-a"]
        );
        let mut same_len = entry("short-b");
        same_len.model = "m2".to_string();
        let raw2 = format!("{}\n", serde_json::to_string(&same_len).unwrap());
        assert_eq!(raw.len(), raw2.len());
        std::fs::write(&path, &raw2).unwrap();
        let overwritten2 = read_recent_request_logs_at(&path, 5).unwrap();
        assert_eq!(
            overwritten2.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
            ["short-b"]
        );
    }

    #[test]
    fn recent_logs_include_running_requests() {
        let _guard = request_log_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(REQUEST_LOG_FILE);
        set_request_log_path_for_tests(Some(path.clone()));

        let mut done = entry("flow-done");
        done.started_at_ms = 100;
        append_request_log_at(&path, &done).unwrap();
        let mut running = entry("flow-live");
        running.started_at_ms = 200;
        running.state = Some("running".to_string());
        start_request(&running);

        let recent = read_recent_request_logs(10).unwrap();
        assert_eq!(recent[0].id, "flow-live");
        assert_eq!(recent[1].id, "flow-done");

        finish_request(&running);
        set_request_log_path_for_tests(None);
    }

    #[test]
    fn oversized_log_keeps_only_recent_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        let padding = "x".repeat(64 * 1024);
        for index in 0..40 {
            let mut item = entry(&format!("entry-{index}"));
            item.relay_name = format!("{padding}-{index}");
            append_request_log_at(&path, &item).unwrap();
        }
        assert!(std::fs::metadata(&path).unwrap().len() <= MAX_LOG_BYTES);
        let logs = read_request_logs_at(&path, 1000).unwrap();
        assert!(!logs.is_empty());
        assert_eq!(logs[0].id, "entry-39");
        assert!(logs.len() < 40, "裁剪后不应保留全部记录: {}", logs.len());
    }

    #[cfg(unix)]
    #[test]
    fn inherited_descriptor_does_not_extend_capture() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        let capture = RequestLogCapture::new(path.clone()).unwrap();
        let inherited = capture._lease.try_clone().unwrap();
        let first = capture.id;
        let other = RequestLogCapture::new(path.clone()).unwrap();
        assert_ne!(other.id, first);
        drop(capture);
        // 仍活着的另一采集器不能被误回收，退出的槽位应可立即重新占用。
        let next = RequestLogCapture::new(path.clone()).unwrap();
        assert_eq!(next.id, first);
        drop(inherited);
        let probe = open_log_lock(&path, &format!("capture-{first}")).unwrap();
        assert!(fs2::FileExt::try_lock_exclusive(&probe).is_err());
        drop((next, other));
    }

    #[test]
    fn shared_log_honors_foreign_capture_and_serializes_append_with_replace() {
        const TEST: &str = "request_log::tests::shared_log_honors_foreign_capture_and_serializes_append_with_replace";
        if let Some(path) = std::env::var_os("CPP_LOG_ROTATION_CHILD").map(PathBuf::from) {
            let capture = RequestLogCapture::new(path.clone()).unwrap();
            std::fs::write(&path, b"old\n".repeat(600_000)).unwrap();
            std::fs::write(path.with_added_extension("ready"), []).unwrap();
            wait_for(&path.with_added_extension("appended"));
            let contents = std::fs::read(&path).unwrap();
            assert!(contents.len() as u64 > MAX_LOG_BYTES);
            capture.commit(&capture_snapshot(&path, &contents).unwrap()).unwrap();
            return;
        }
        if let Some(path) = std::env::var_os("CPP_LOG_APPEND_CHILD").map(PathBuf::from) {
            wait_for(&path.with_added_extension("ready"));
            append_request_log_at(&path, &entry("before")).unwrap();
            let contents = std::fs::read(&path).unwrap();
            assert!(contents.len() as u64 > MAX_LOG_BYTES);
            let capture = RequestLogCapture::new(path.clone()).unwrap();
            capture.commit(&capture_snapshot(&path, &contents).unwrap()).unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().len(), contents.len() as u64);
            std::fs::write(path.with_added_extension("appended"), []).unwrap();
            wait_for(&path.with_added_extension("copied"));
            let probe = open_log_lock(&path, "lock").unwrap();
            let error = fs2::FileExt::try_lock_exclusive(&probe).unwrap_err();
            assert_eq!(error.raw_os_error(), fs2::lock_contended_error().raw_os_error());
            std::fs::write(path.with_added_extension("contended"), []).unwrap();
            append_request_log_at(&path, &entry("after")).unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        let spawn = |role: &str| std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"]).env(role, &path).spawn().unwrap();
        let mut rotate = spawn("CPP_LOG_ROTATION_CHILD");
        let mut append = spawn("CPP_LOG_APPEND_CHILD");
        let results = [rotate.wait().unwrap(), append.wait().unwrap()];
        assert!(results.iter().all(|status| status.success()));
        assert!(std::fs::metadata(&path).unwrap().len() < MAX_LOG_BYTES);
        let entries = read_request_logs_at(&path, 10).unwrap();
        assert_eq!(entries.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["after", "before"]);
        // 子进程退出后，即使槽位记录还在，也不再阻止普通轮转。
        std::fs::write(&path, b"old\n".repeat(600_000)).unwrap();
        append_request_log_at(&path, &entry("ordinary")).unwrap();
        assert!(std::fs::metadata(path).unwrap().len() <= KEEP_LOG_BYTES);
    }

    pub(super) fn wait_for(path: &Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !path.exists() {
            assert!(std::time::Instant::now() < deadline, "timeout: {path:?}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn captured_rotation_keeps_every_concurrent_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        let retention = RequestLogCapture::new(path.clone()).unwrap();
        let other_capture = RequestLogCapture::new(path.clone()).unwrap();
        let padding = "p".repeat(64 * 1024);
        let ids: Vec<_> = (0..40).map(|index| format!("before-{index}")).collect();
        for id in &ids {
            let mut item = entry(id);
            item.relay_name = padding.clone();
            append_request_log_at(&path, &item).unwrap();
        }
        let contents = std::fs::read(&path).unwrap();
        assert!(contents.len() as u64 > MAX_LOG_BYTES);
        let snapshot = capture_snapshot(&path, &contents).unwrap();
        for index in 0..40 {
            let mut item = entry(&format!("after-{index}"));
            item.relay_name = padding.clone();
            append_request_log_at(&path, &item).unwrap();
        }
        assert_eq!(read_request_logs_at(&path, 100).unwrap().len(), 80);
        assert!(!retention.commit(&snapshot).unwrap(), "等待另一采集器时不忙轮询");
        assert_eq!(read_request_logs_at(&path, 100).unwrap().len(), 80);
        assert!(other_capture.commit(&snapshot).unwrap());
        let retained = read_request_logs_at(&path, 100).unwrap();
        assert_eq!(retained.len(), 40);
        assert_eq!(
            retained.iter().filter(|row| row.id.starts_with("after-")).count(),
            40
        );
        let contents = std::fs::read(&path).unwrap();
        let snapshot = capture_snapshot(&path, &contents).unwrap();
        assert!(!retention.commit(&snapshot).unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), contents.len() as u64);
        assert!(!other_capture.commit(&snapshot).unwrap());
        assert!(std::fs::metadata(&path).unwrap().len() <= KEEP_LOG_BYTES);
        drop(other_capture);
        drop(retention);
        for index in 0..32 {
            let mut item = entry(&format!("ordinary-{index}"));
            item.relay_name = padding.clone();
            append_request_log_at(&path, &item).unwrap();
        }
        assert!(std::fs::metadata(&path).unwrap().len() <= MAX_LOG_BYTES);
        assert_eq!(read_request_logs_at(&path, 1).unwrap()[0].id, "ordinary-31");
        let _reopened = RequestLogCapture::new(path.clone()).unwrap();
        for index in 0..40 {
            let mut item = entry(&format!("reopened-{index}"));
            item.relay_name = padding.clone();
            append_request_log_at(&path, &item).unwrap();
        }
        assert!(std::fs::metadata(&path).unwrap().len() > MAX_LOG_BYTES);
        assert_eq!(
            read_request_logs_at(&path, 100).unwrap().iter()
                .filter(|row| row.id.starts_with("reopened-")).count(),
            40
        );
    }

    fn capture_snapshot(path: &Path, contents: &[u8]) -> Option<RequestLogSnapshot> {
        let _guard = lock_request_log().unwrap();
        let lock = lock_request_log_file(path).unwrap();
        RequestLogSnapshot::new(path, &lock, &std::fs::File::open(path).unwrap(), contents).unwrap()
    }

    #[test]
    fn replacement_log_requires_each_collector_to_commit_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        let first = RequestLogCapture::new(path.clone()).unwrap();
        let second = RequestLogCapture::new(path.clone()).unwrap();
        let old = b"old\n".repeat(800_000);
        let new = b"new\n".repeat(800_000);
        std::fs::write(&path, &old).unwrap();
        first.commit(&capture_snapshot(&path, &old).unwrap()).unwrap();
        crate::settings::atomic_write(&path, &new).unwrap();
        let snapshot = capture_snapshot(&path, &new).unwrap();
        second.commit(&snapshot).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), new.len() as u64);
        first.commit(&snapshot).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() <= KEEP_LOG_BYTES);
    }

    #[test]
    fn captured_rotation_refuses_rewritten_or_cleared_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        let retention = RequestLogCapture::new(path.clone()).unwrap();
        let padding = "p".repeat(64 * 1024);
        let ids: Vec<_> = (0..40).map(|index| format!("entry-{index}")).collect();
        for id in &ids {
            let mut item = entry(id);
            item.relay_name = padding.clone();
            append_request_log_at(&path, &item).unwrap();
        }
        let contents = std::fs::read(&path).unwrap();
        let snapshot = capture_snapshot(&path, &contents).unwrap();
        let mut rewritten = contents;
        let start = snapshot.len as usize - snapshot.anchor.len();
        let position = start + snapshot.anchor.iter().position(|byte| *byte == b'p').unwrap();
        rewritten[position] = b'q';
        std::fs::write(&path, &rewritten).unwrap();
        assert!(retention.commit(&snapshot).unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), rewritten.len() as u64);
        clear_request_logs_at(&path).unwrap();
        rewritten[position] = b'p';
        std::fs::write(&path, &rewritten).unwrap();
        assert!(retention.commit(&snapshot).unwrap());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), rewritten.len() as u64);
        assert!(capture_snapshot(&path, b"{").is_none());
    }

    #[test]
    fn prolonged_capture_failure_bounds_log_and_marks_missing_prefix() {
        use std::io::{Seek, SeekFrom, Write};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        let _retention = RequestLogCapture::new(path.clone()).unwrap();
        let mut file = std::fs::File::create(&path).unwrap();
        file.seek(SeekFrom::Start(MAX_CAPTURE_LOG_BYTES - 1)).unwrap();
        file.write_all(b"\n").unwrap();
        drop(file);
        append_request_log_at(&path, &entry("still-recorded")).unwrap();
        let contents = std::fs::read(&path).unwrap();
        let header = contents.split(|byte| *byte == b'\n').next().unwrap();
        let gap: Value = serde_json::from_slice(header).unwrap();
        assert!(gap["captureGapBeforeMs"].as_u64().unwrap() > 0);
        assert!(contents.len() < KEEP_LOG_BYTES as usize);
        assert_eq!(read_request_logs_at(&path, 1).unwrap()[0].id, "still-recorded");
    }

    #[test]
    fn concurrent_appends_survive_log_trimming() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        let filler = format!("{}\n", serde_json::to_string(&entry("filler")).unwrap());
        let count = (MAX_LOG_BYTES as usize - 16 * 1024) / filler.len();
        std::fs::write(&path, filler.repeat(count)).unwrap();

        let workers = 12;
        let per_worker = 96;
        let start = std::sync::Arc::new(std::sync::Barrier::new(workers));
        let threads: Vec<_> = (0..workers)
            .map(|worker| {
                let path = path.clone();
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    for number in 0..per_worker {
                        append_request_log_at(&path, &entry(&format!("marker-{worker}-{number}")))
                            .unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }

        let contents = std::fs::read_to_string(&path).unwrap();
        let mut markers = std::collections::HashSet::new();
        for line in contents.lines() {
            let entry: RequestLogEntry = serde_json::from_str(line).unwrap();
            if entry.id.starts_with("marker-") {
                assert!(markers.insert(entry.id));
            }
        }
        assert_eq!(markers.len(), workers * per_worker);
    }

    #[test]
    fn readers_wait_for_in_process_trimming() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        std::fs::write(&path, "").unwrap();
        let guard = lock_request_log().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let read_path = path.clone();
        let thread = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx.send(read_request_logs_at(&read_path, 1)).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(matches!(
            result_rx.recv_timeout(std::time::Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&entry("retained")).unwrap()),
        )
        .unwrap();
        drop(guard);
        let rows = result_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(rows[0].id, "retained");
        thread.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn trimming_preserves_custom_windows_acl() {
        check_windows_log_acl("/inheritance:r");
    }

    #[cfg(windows)]
    #[test]
    fn trimming_preserves_inheritable_windows_acl() {
        check_windows_log_acl("/inheritance:e");
    }

    #[cfg(windows)]
    fn check_windows_log_acl(inheritance: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        let filler = format!("{}\n", serde_json::to_string(&entry("filler")).unwrap());
        std::fs::write(
            &path,
            filler.repeat(MAX_LOG_BYTES as usize / filler.len() + 1),
        )
        .unwrap();
        let configured = std::process::Command::new("icacls")
            .arg(&path)
            .args([inheritance, "/grant:r", "*S-1-5-11:(F)"])
            .output()
            .unwrap();
        assert!(configured.status.success(), "failed to configure test ACL");
        let before = std::process::Command::new("icacls")
            .arg(&path)
            .output()
            .unwrap();
        assert!(before.status.success());

        append_request_log_at(&path, &entry("trigger")).unwrap();

        assert!(std::fs::metadata(&path).unwrap().len() <= MAX_LOG_BYTES);
        let after = std::process::Command::new("icacls")
            .arg(&path)
            .output()
            .unwrap();
        assert!(after.status.success());
        assert!(
            after.stdout == before.stdout,
            "trimming changed the custom ACL"
        );
    }

    #[cfg(unix)]
    #[test]
    fn trimming_preserves_existing_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        let filler = format!("{}\n", serde_json::to_string(&entry("filler")).unwrap());
        std::fs::write(
            &path,
            filler.repeat(MAX_LOG_BYTES as usize / filler.len() + 1),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        crate::settings::atomic_write_stream(&path, |file| {
            use std::io::Write;
            assert_eq!(file.metadata()?.permissions().mode() & 0o077, 0);
            file.write_all(&std::fs::read(&path)?)
        }, true).unwrap();

        append_request_log_at(&path, &entry("trigger")).unwrap();

        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn concurrent_appends_and_clears_leave_complete_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        let workers = 8;
        let start = std::sync::Arc::new(std::sync::Barrier::new(workers + 1));
        let clear_finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let threads: Vec<_> = (0..workers)
            .map(|worker| {
                let path = path.clone();
                let start = start.clone();
                let clear_finished = clear_finished.clone();
                std::thread::spawn(move || {
                    start.wait();
                    for number in 0..96 {
                        append_request_log_at(&path, &entry(&format!("marker-{worker}-{number}")))
                            .unwrap();
                    }
                    while !clear_finished.load(Ordering::Acquire) {
                        std::thread::yield_now();
                    }
                    append_request_log_at(&path, &entry(&format!("after-clear-{worker}"))).unwrap();
                })
            })
            .collect();
        start.wait();
        for _ in 0..64 {
            clear_request_logs_at(&path).unwrap();
            std::thread::yield_now();
        }
        clear_finished.store(true, Ordering::Release);
        for thread in threads {
            thread.join().unwrap();
        }

        let contents = std::fs::read_to_string(&path).unwrap();
        let entries: Vec<RequestLogEntry> = contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        for worker in 0..workers {
            assert!(
                entries
                    .iter()
                    .any(|entry| entry.id == format!("after-clear-{worker}"))
            );
        }
    }

    #[test]
    fn append_failure_is_reported_without_stopping_usage() {
        const CHILD_DIR: &str = "CODEX_PLUS_REQUEST_LOG_FAILURE_TEST_DIR";
        const POISON_LOCK: &str = "CODEX_PLUS_REQUEST_LOG_POISON_LOCK";
        if let Some(root) = std::env::var_os(CHILD_DIR) {
            let root = PathBuf::from(root);
            let request_path = root.join("request-log-directory");
            let diagnostic_path = root.join("diagnostic.jsonl");
            if std::env::var_os(POISON_LOCK).is_some() {
                let poisoned = std::thread::spawn(|| {
                    let _guard = lock_request_log().unwrap();
                    panic!("poison test lock");
                });
                assert!(poisoned.join().is_err());
            } else {
                std::fs::create_dir(&request_path).unwrap();
            }
            set_request_log_path_for_tests(Some(request_path));
            crate::diagnostic_log::set_diagnostic_log_path_for_tests(Some(diagnostic_path.clone()));

            finish_request(&entry("failed-append"));

            let diagnostics = std::fs::read_to_string(diagnostic_path).unwrap();
            assert!(diagnostics.contains("\"event\":\"request_log.write_or_trim_failed\""));
            let usage_path = root.join("state").join("gateway-usage.json");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let usage = loop {
                if let Ok(contents) = std::fs::read(&usage_path) {
                    break serde_json::from_slice::<Value>(&contents).unwrap();
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "usage was not recorded"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            let rows = usage["days"]
                .as_object()
                .unwrap()
                .values()
                .flat_map(|day| day.as_array().unwrap().iter());
            assert!(rows.into_iter().any(|row| {
                row["providerId"] == "relay-a" && row["calls"] == 1 && row["inputTokens"] == 1000
            }));
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        for mode in ["unwritable", "poisoned"] {
            let root = dir.path().join(mode);
            std::fs::create_dir(&root).unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "request_log::tests::append_failure_is_reported_without_stopping_usage",
                    "--nocapture",
                ])
                .env(CHILD_DIR, &root)
                .env("CODEX_PLUS_STATE_DIR", root.join("state"))
                .env("CODEX_HOME", &root)
                .env("APPDATA", &root)
                .env("LOCALAPPDATA", &root)
                .env("TEMP", &root)
                .env("TMP", &root)
                .env_remove("CODEX_SQLITE_HOME")
                .env_remove(POISON_LOCK);
            if mode == "poisoned" {
                command.env(POISON_LOCK, "1");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{mode}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn usage_is_extracted_from_completed_response() {
        let completed = json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 111,
                    "output_tokens": 22,
                    "input_tokens_details": {"cached_tokens": 100},
                    "output_tokens_details": {"reasoning_tokens": 7}
                }
            }
        });
        let usage = usage_from_response_json(&completed).unwrap();
        assert_eq!(usage.input_tokens, 111);
        assert_eq!(usage.output_tokens, 22);
        assert_eq!(usage.cached_tokens, 100);
        assert_eq!(usage.reasoning_tokens, 7);
        assert_eq!(usage.cache_hit_ratio(), Some(100.0 / 111.0));

        let chat = br#"{"usage":{"prompt_tokens":10,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":4}}}"#;
        let usage = usage_from_body_bytes(chat).unwrap();
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.cached_tokens, 4);
        assert!(usage_from_body_bytes(b"not-json").is_none());
    }

    #[tokio::test]
    async fn cancel_live_request_wakes_wait_cancelled_and_cleans_up_on_finish() {
        let _guard = request_log_test_guard();
        let entry = RequestLogEntry {
            id: "live-cancel-test-1".to_string(),
            timestamp_ms: 1,
            started_at_ms: 1,
            duration_ms: 0,
            method: "POST".to_string(),
            path: "/v1/responses".to_string(),
            status_code: 0,
            success: false,
            stream: true,
            model: "gpt-5".to_string(),
            thread_id: None,
            upstream_model: "gpt-5".to_string(),
            relay_id: "r1".to_string(),
            relay_name: "Relay".to_string(),
            account_identity: None,
            wire_api: "Responses".to_string(),
            attempts: 1,
            auto_retries: 0,
            retry_reasons: Vec::new(),
            attempt_details: Vec::new(),
            first_token_ms: None,
            upstream_started_at_ms: None,
            usage: None,
            estimated_output_tokens: None,
            error: None,
            phase: Some("waiting".to_string()),
            state: Some("running".to_string()),
            agent: None,
            request_body_bytes: None,
            inline_image_count: None,
            inline_image_bytes: None,
            payload_shrunk: None,
            route: None,
            purpose: None,
            locally_rejected: false,
            context_summary: None,
            final_response_evidence: None,
            final_response_id: None,
            cache_hit_ratio: None,
            stream_outcome: None,
        };
        start_request(&entry);
        let waiter = tokio::spawn(async move {
            wait_cancelled(Some("live-cancel-test-1")).await;
        });
        assert!(cancel_live_request("live-cancel-test-1"));
        tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
            .await
            .expect("wait_cancelled should wake promptly")
            .unwrap();
        assert!(!cancel_live_request("missing-id"));
        finish_request(&entry);
        assert!(!cancel_live_request("live-cancel-test-1"));
    }

    #[test]
    fn corrupt_captures_file_recovers_for_trim_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REQUEST_LOG_FILE);
        let captures_path = path.with_added_extension("captures");
        std::fs::write(&captures_path, b"{corrupt-json").unwrap();

        let loaded = CapturePositions::load(&path).unwrap();
        assert_eq!(loaded.generation, 1);
        assert!(loaded.committed.is_empty());

        // 损坏的 .captures 不应阻塞超限日志裁剪。
        std::fs::write(&captures_path, b"not valid json").unwrap();
        let filler = format!("{}\n", serde_json::to_string(&entry("filler")).unwrap());
        std::fs::write(
            &path,
            filler.repeat(MAX_LOG_BYTES as usize / filler.len() + 1),
        )
        .unwrap();
        append_request_log_at(&path, &entry("after-corrupt")).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() <= MAX_LOG_BYTES);

        // 损坏的 .captures 也不应阻塞清空日志。
        std::fs::write(&captures_path, b"\x00\xff{").unwrap();
        clear_request_logs_at(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn usage_from_responses_usage_handles_addition_overflow_safely() {
        let overflow_read = json!({
            "input_tokens": u64::MAX,
            "output_tokens": 10,
            "cache_read_input_tokens": 1
        });
        assert!(usage_from_responses_usage(&overflow_read).is_none());
        assert!(usage_from_usage_value(&overflow_read).is_none());

        let overflow_creation = json!({
            "input_tokens": u64::MAX,
            "output_tokens": 10,
            "cache_creation_input_tokens": 1
        });
        assert!(usage_from_responses_usage(&overflow_creation).is_none());
        assert!(usage_from_response_json(&json!({ "usage": overflow_creation })).is_none());
        assert!(
            usage_from_body_bytes(
                serde_json::to_vec(&json!({ "usage": overflow_read }))
                    .unwrap()
                    .as_slice()
            )
            .is_none()
        );

        let normal = json!({
            "input_tokens": 100,
            "output_tokens": 20,
            "cache_read_input_tokens": 30,
            "cache_creation_input_tokens": 10
        });
        let parsed = usage_from_responses_usage(&normal).unwrap();
        assert_eq!(parsed.input_tokens, 140);
        assert_eq!(parsed.output_tokens, 20);
        assert_eq!(parsed.cached_tokens, 30);
        assert!(parsed.cached_tokens_known);
    }
}
