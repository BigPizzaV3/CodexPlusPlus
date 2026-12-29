//! 模型数字指纹探测（兼容 `Ikaleio/dubias` / `lmfpd` 离线参考库与算法）。
//!
//! 采样请求完全走网关真实出站路径（[`accounts::prepare_relay`]、[`opencode::prepare`]、
//! [`pipeline::attempt_once`]），与共享供应商「测试」一致：
//! - 凭据、账号 token 交换、供应商代理与协议转换（Responses / Chat / Anthropic / Gemini）全部复用；
//! - 不占限速名额、不记冷却 / 熔断 / 测速、不改会话固定、不写请求日志与用量统计；
//! - 仅在用户显式点击时触发；参考库按需缓存到应用状态目录，打分 100% 在本地离线完成，
//!   绝不把 API Key 或模型回复发往第三方服务。

mod engine;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::gateway::accounts;
use crate::gateway::key_pool::{self, KeyLimits, KeyRef};
use crate::gateway::opencode;
use crate::gateway::pipeline::{self, GatewayRequest};
use crate::gateway::probe::{
    self, ReportedModel, elapsed_ms, failure_category, observe_model, observe_payload, pick_model,
    protocol_label, read_reply_with_limit, select_key, stream_error_category, transport_category,
    truncate, wire_label,
};
use crate::gateway::route::GatewayCandidate;
use crate::gateway::store::GatewaySettings;
use crate::protocol_proxy::ProxySessionHeaders;
use crate::settings::{BackendSettings, RelayProfile};

/// 上游 `Ikaleio/dubias` 公开参考库源（优先官方站点，失败回退国内可达 CDN 镜像）。
pub const DEFAULT_DATA_SOURCES: &[&str] = &[
    "https://lm.ikale.io/data/",
    "https://cdn.jsdmirror.com/npm/lmfpd-data@latest/",
];

const DATA_SCHEMA: &str = "lmfpd-data-v1";
const DETECTOR_SCHEMA: &str = "shared-detector-v2";
const BUNDLE_FILE: &str = "bundle.json";
const BANK_FILE: &str = "unified_bank.json";
const DETECTOR_FILE: &str = "shared_detector.bin";
const META_FILE: &str = "meta.json";
const CACHE_DIR_NAME: &str = "fingerprint-cache";

const BUNDLE_TIMEOUT: Duration = Duration::from_secs(15);
const PART_TIMEOUT: Duration = Duration::from_secs(120);
/// 参考库单次刷新允许下载的累计字节数。
const FINGERPRINT_MAX_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;
/// 参考库单个响应允许声明的最大 `Content-Length`。
const FINGERPRINT_MAX_CONTENT_LENGTH_BYTES: u64 = 64 * 1024 * 1024;
/// shared detector 的 zstd 压缩输入上限。
const FINGERPRINT_MAX_COMPRESSED_BYTES: usize = 32 * 1024 * 1024;
/// shared detector 的 zstd 解压输出上限。
const FINGERPRINT_MAX_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
/// 换 token / OpenCode 协议准备上限。
const PREPARE_TIMEOUT: Duration = Duration::from_secs(30);
/// 单轮采样上限：需输出约 300 个整数，给推理模型留出思考时间。
pub const FINGERPRINT_ROUND_TIMEOUT: Duration = Duration::from_secs(90);
/// 整次指纹探测总预算（最多 3 轮）。
pub const FINGERPRINT_TOTAL_TIMEOUT: Duration = Duration::from_secs(240);
/// 轮间短暂停顿，降低瞬时 RPM 触发上游限流的概率。
const ROUND_GAP: Duration = Duration::from_millis(150);
/// 每轮输出上限：约 300 个整数（~800-1200 tokens），留足推理空间但封顶防失控。
const FINGERPRINT_MAX_OUTPUT_TOKENS: u64 = 4096;
/// 回复读取字符上限：保留完整整数列表用于离线特征提取。
const FINGERPRINT_REPLY_LIMIT: usize = 32 * 1024;
const ERROR_LIMIT: usize = 600;
const TOP_CANDIDATES: usize = 5;

/// 进程内缓存已解码的 `lmfpd::Detector`，避免每次探测重复反序列化约 13 MB 参考库。
#[derive(Clone)]
struct CachedDetector {
    dir: PathBuf,
    signature: String,
    detector: Arc<engine::Detector>,
}

static DETECTOR_CACHE: OnceLock<Mutex<Option<CachedDetector>>> = OnceLock::new();

fn detector_cache() -> &'static Mutex<Option<CachedDetector>> {
    DETECTOR_CACHE.get_or_init(|| Mutex::new(None))
}

/// 参考库本地缓存状态（不暴露敏感路径或凭据）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FingerprintBankStatus {
    pub ready: bool,
    pub built_at: String,
    pub model_count: usize,
    pub detector_sha256: String,
    pub updated_at_ms: Option<u64>,
    pub source: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BankMeta {
    built_at: String,
    model_count: usize,
    detector_sha256: String,
    updated_at_ms: u64,
    source: String,
}

#[derive(Debug, Clone, Deserialize)]
struct BankHeader {
    #[serde(default)]
    built_at: String,
    #[serde(default)]
    models: Vec<Value>,
}

/// 指纹探测参数。
#[derive(Debug, Clone, Default)]
pub struct FingerprintOptions<'a> {
    pub key_id: Option<&'a str>,
    pub account_id: Option<&'a str>,
    /// 采样轮数：1（快速省 token）到 3（完整，带校准置信度）；默认 3。
    pub rounds: Option<usize>,
    /// 可选思考档位（留空不发送）。
    pub reasoning_effort: Option<&'a str>,
    /// 缓存缺失时是否自动下载公开参考库。
    pub auto_download: bool,
}

/// Top-K 候选模型。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FingerprintCandidate {
    pub model: String,
    pub display_name: String,
    pub family: String,
    pub family_name: String,
    pub score: f64,
    pub probability: Option<f64>,
}

/// 单轮采样明细。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FingerprintRoundResult {
    pub index: usize,
    pub expected_count: u64,
    pub parsed_numbers: usize,
    pub minimum_numbers: u64,
    pub accepted: bool,
    pub out_of_range_count: usize,
    pub http_status: Option<u16>,
    pub first_token_ms: Option<u64>,
    pub total_ms: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub completed: bool,
    pub error: String,
}

/// 模型数字指纹测试报告。Key 原文不在其中，只有脱敏标识、名称与末 4 位。
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FingerprintReport {
    pub ok: bool,
    /// `scored` / `partial` / `unscorable` / `not_model` / `failed`。
    pub decision: String,
    /// 失败分类（同 `ProbeResult::category`），成功时为空。
    pub category: String,
    pub model: String,
    pub wire_api: String,
    pub prediction: String,
    pub prediction_name: String,
    pub family_prediction: String,
    pub family_prediction_name: String,
    pub ranking_score: Option<f64>,
    pub probability: Option<f64>,
    /// `reference_calibrated` / `unavailable`。
    pub probability_status: String,
    pub evidence_insufficient: bool,
    pub evidence_label: String,
    pub evidence_reason: String,
    pub sequence_model_like: Option<bool>,
    pub candidates: Vec<FingerprintCandidate>,
    pub reported_models: Vec<ReportedModel>,
    pub rounds: Vec<FingerprintRoundResult>,
    pub used_outputs: usize,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_ms: u64,
    pub bank_built_at: String,
    pub bank_model_count: usize,
    /// 熔断原因（401/403、连不上、限流等）；空串表示所有轮次已执行完。
    pub stopped: String,
    pub error: String,
    pub key_id: String,
    pub key_name: String,
    pub key_tail: String,
}

/// 默认参考库缓存目录：`<应用状态目录>/fingerprint-cache`（自动遵守 `user_dirs` 与测试沙箱）。
pub fn default_cache_dir() -> PathBuf {
    crate::paths::default_app_state_dir().join(CACHE_DIR_NAME)
}

/// 读取默认目录的参考库缓存状态。
pub fn bank_status() -> FingerprintBankStatus {
    bank_status_at(&default_cache_dir())
}

/// 读取指定目录的参考库缓存状态。
pub fn bank_status_at(dir: &Path) -> FingerprintBankStatus {
    let bank_path = dir.join(BANK_FILE);
    let detector_path = dir.join(DETECTOR_FILE);
    if !bank_path.is_file() || !detector_path.is_file() {
        return FingerprintBankStatus::default();
    }
    if let Ok(raw) = fs::read(dir.join(META_FILE))
        && let Ok(meta) = serde_json::from_slice::<BankMeta>(&raw)
        && !meta.built_at.is_empty()
        && meta.model_count > 0
    {
        return FingerprintBankStatus {
            ready: true,
            built_at: meta.built_at,
            model_count: meta.model_count,
            detector_sha256: meta.detector_sha256,
            updated_at_ms: Some(meta.updated_at_ms),
            source: meta.source,
        };
    }
    let Ok(bank_bytes) = fs::read(&bank_path) else {
        return FingerprintBankStatus::default();
    };
    let Ok(header) = serde_json::from_slice::<BankHeader>(&bank_bytes) else {
        return FingerprintBankStatus::default();
    };
    if header.built_at.is_empty() || header.models.is_empty() {
        return FingerprintBankStatus::default();
    }
    let updated_at_ms = fs::metadata(&detector_path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64);
    FingerprintBankStatus {
        ready: true,
        built_at: header.built_at,
        model_count: header.models.len(),
        detector_sha256: String::new(),
        updated_at_ms,
        source: String::new(),
    }
}

/// 从上游源下载或更新参考库到默认目录。
pub async fn refresh_bank() -> anyhow::Result<FingerprintBankStatus> {
    refresh_bank_at(&default_cache_dir(), DEFAULT_DATA_SOURCES).await
}

/// 从指定源列表按顺序尝试下载参考库并原子写入 `dir`（便于测试指向本地 mock 服务）。
pub async fn refresh_bank_at(
    dir: &Path,
    sources: &[&str],
) -> anyhow::Result<FingerprintBankStatus> {
    if sources.is_empty() {
        bail!("未配置参考库下载地址");
    }
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .user_agent("CodexPlusPlus-Fingerprint/1.0")
        .build()
        .context("创建参考库下载客户端失败")?;

    let mut failures = Vec::new();
    for source in sources {
        let base = if source.ends_with('/') {
            (*source).to_string()
        } else {
            format!("{source}/")
        };
        match download_from_source(&client, &base, dir).await {
            Ok(status) => return Ok(status),
            Err(error) => failures.push(format!("{base}: {error:#}")),
        }
    }
    bail!("下载指纹参考库失败：{}", failures.join("；"))
}

async fn download_from_source(
    client: &reqwest::Client,
    base: &str,
    dir: &Path,
) -> anyhow::Result<FingerprintBankStatus> {
    let mut downloaded_bytes = 0usize;
    let bundle_bytes = fetch_bytes(
        client,
        &format!("{base}{BUNDLE_FILE}"),
        BUNDLE_TIMEOUT,
        FINGERPRINT_MAX_DOWNLOAD_BYTES,
    )
        .await
        .context("拉取 bundle.json 失败")?;
    downloaded_bytes = downloaded_bytes
        .checked_add(bundle_bytes.len())
        .context("参考库下载大小溢出")?;
    let bundle: Value =
        serde_json::from_slice(&bundle_bytes).context("解析 bundle.json 失败")?;

    let schema = bundle.get("schema").and_then(Value::as_str).unwrap_or("");
    let detector_schema = bundle
        .get("detector_schema")
        .and_then(Value::as_str)
        .unwrap_or("");
    if schema != DATA_SCHEMA || detector_schema != DETECTOR_SCHEMA {
        bail!(
            "参考库格式不兼容（收到 {schema}/{detector_schema}，需要 {DATA_SCHEMA}/{DETECTOR_SCHEMA}）"
        );
    }

    let built_at = bundle
        .get("built_at")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let model_count = bundle
        .get("models")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let detector_entry = bundle
        .pointer(&format!("/files/{DETECTOR_FILE}"))
        .context("bundle.json 缺少 shared_detector.bin 定义")?;
    let expected_sha256 = detector_entry
        .get("sha256")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let parts = detector_entry
        .get("parts")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .context("bundle.json 缺少分片列表")?;

    // 本地已有相同 SHA-256 且文件完整时，只刷新时间戳与元信息，不重复下载。
    let current = bank_status_at(dir);
    if current.ready
        && !expected_sha256.is_empty()
        && current.detector_sha256.eq_ignore_ascii_case(&expected_sha256)
    {
        let meta = BankMeta {
            built_at: if built_at.is_empty() {
                current.built_at
            } else {
                built_at
            },
            model_count: if model_count > 0 {
                model_count
            } else {
                current.model_count
            },
            detector_sha256: expected_sha256,
            updated_at_ms: now_ms(),
            source: base.to_string(),
        };
        write_atomic(&dir.join(META_FILE), &serde_json::to_vec_pretty(&meta)?)?;
        return Ok(bank_status_at(dir));
    }

    let mut compressed = Vec::new();
    for part in parts {
        let name = part
            .as_str()
            .filter(|name| !name.is_empty() && !name.contains("..") && !name.contains('/'))
            .context("bundle.json 中包含非法分片名")?;
        let remaining_download_bytes = FINGERPRINT_MAX_DOWNLOAD_BYTES
            .checked_sub(downloaded_bytes)
            .context("参考库下载超过大小限制")?;
        let remaining_compressed_bytes = FINGERPRINT_MAX_COMPRESSED_BYTES
            .checked_sub(compressed.len())
            .context("参考库压缩输入超过大小限制")?;
        let fetch_limit = remaining_download_bytes.min(remaining_compressed_bytes);
        if fetch_limit == 0 {
            bail!("参考库下载内容超过大小限制");
        }
        let chunk = fetch_bytes(
            client,
            &format!("{base}chunks/{name}"),
            PART_TIMEOUT,
            fetch_limit,
        )
            .await
            .with_context(|| format!("下载分片 {name} 失败"))?;
        downloaded_bytes = downloaded_bytes
            .checked_add(chunk.len())
            .context("参考库下载大小溢出")?;
        if compressed.len().saturating_add(chunk.len()) > FINGERPRINT_MAX_COMPRESSED_BYTES {
            bail!("参考库 zstd 压缩输入超过大小限制");
        }
        compressed.extend_from_slice(&chunk);
    }

    let detector_bytes =
        decode_zstd_limited(&compressed).context("解压 shared_detector.bin 失败")?;
    let actual_sha256 = sha256_hex(&detector_bytes);
    if !expected_sha256.is_empty() && actual_sha256 != expected_sha256 {
        bail!("参考库校验失败（SHA-256 不匹配）");
    }

    // 先在同级临时目录用 lmfpd 离线校验可解码，确认无误后再原子落盘。
    fs::create_dir_all(dir).with_context(|| format!("创建缓存目录失败：{}", dir.display()))?;
    let staging = dir.join(format!(".staging-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&staging).context("创建参考库校验目录失败")?;
    let verify_result = (|| -> anyhow::Result<engine::Detector> {
        fs::write(staging.join(BANK_FILE), &bundle_bytes)?;
        fs::write(staging.join(DETECTOR_FILE), &detector_bytes)?;
        load_detector_from_local_dir(&staging)
    })();
    let detector = match verify_result {
        Ok(detector) => {
            let _ = fs::remove_dir_all(&staging);
            detector
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(error).context("参考库文件校验未通过");
        }
    };

    let meta = BankMeta {
        built_at,
        model_count,
        detector_sha256: actual_sha256.clone(),
        updated_at_ms: now_ms(),
        source: base.to_string(),
    };
    write_atomic(&dir.join(BANK_FILE), &bundle_bytes)?;
    write_atomic(&dir.join(DETECTOR_FILE), &detector_bytes)?;
    write_atomic(&dir.join(META_FILE), &serde_json::to_vec_pretty(&meta)?)?;

    // 同步更新进程内缓存。
    let signature = cache_signature(dir);
    if let Ok(mut guard) = detector_cache().lock() {
        *guard = Some(CachedDetector {
            dir: dir.to_path_buf(),
            signature,
            detector: Arc::new(detector),
        });
    }

    Ok(bank_status_at(dir))
}

async fn fetch_bytes(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    let response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .with_context(|| format!("请求 {url} 失败"))?;
    let status = response.status();
    if !status.is_success() {
        bail!("HTTP {}", status.as_u16());
    }
    let content_length_limit = max_bytes.min(FINGERPRINT_MAX_CONTENT_LENGTH_BYTES as usize);
    if response
        .content_length()
        .is_some_and(|size| size > content_length_limit as u64)
    {
        bail!("参考库响应 Content-Length 超过大小限制");
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("读取响应体失败")?;
        if bytes.len().saturating_add(chunk.len()) > content_length_limit {
            bail!("参考库下载内容超过大小限制");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn decode_zstd_limited(compressed: &[u8]) -> anyhow::Result<Vec<u8>> {
    decode_zstd_with_limits(
        compressed,
        FINGERPRINT_MAX_COMPRESSED_BYTES,
        FINGERPRINT_MAX_DECOMPRESSED_BYTES,
    )
}

fn decode_zstd_with_limits(
    compressed: &[u8],
    max_compressed_bytes: usize,
    max_decompressed_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    if compressed.len() > max_compressed_bytes {
        bail!("参考库 zstd 压缩输入超过大小限制");
    }
    let decoder = zstd::stream::read::Decoder::new(compressed)
        .context("创建 zstd 解压器失败")?;
    let mut output = Vec::new();
    decoder
        .take((max_decompressed_bytes as u64).saturating_add(1))
        .read_to_end(&mut output)
        .context("读取 zstd 解压输出失败")?;
    if output.len() > max_decompressed_bytes {
        bail!("参考库 zstd 解压输出超过大小限制");
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zstd_limits_reject_oversized_input_and_output() {
        let compressed = zstd::stream::encode_all(std::io::Cursor::new(vec![7_u8; 64]), 1)
            .unwrap();
        assert!(decode_zstd_with_limits(&compressed, usize::MAX, 32).is_err());

        assert!(decode_zstd_with_limits(&[0_u8; 33], 32, 1024).is_err());
    }
}

fn write_atomic(target: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = target.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    fs::write(&tmp, bytes)?;
    if let Err(error) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(error.into());
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn cache_signature(dir: &Path) -> String {
    let detector_path = dir.join(DETECTOR_FILE);
    let bank_path = dir.join(BANK_FILE);
    let file_sig = |path: &Path| {
        fs::metadata(path)
            .ok()
            .map(|meta| {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                format!("{}:{mtime}", meta.len())
            })
            .unwrap_or_default()
    };
    format!("{}|{}", file_sig(&bank_path), file_sig(&detector_path))
}

/// 仅从本地目录加载内置离线检测器（绝不发起任何网络请求）。
fn load_detector_from_local_dir(dir: &Path) -> anyhow::Result<engine::Detector> {
    engine::Detector::load_dir(dir).map_err(|error| anyhow::anyhow!("加载指纹参考库失败：{error}"))
}

fn get_or_load_detector(dir: &Path) -> anyhow::Result<Arc<engine::Detector>> {
    let signature = cache_signature(dir);
    if let Ok(guard) = detector_cache().lock()
        && let Some(cached) = guard.as_ref()
        && cached.dir == dir
        && cached.signature == signature
    {
        return Ok(Arc::clone(&cached.detector));
    }
    let detector = Arc::new(load_detector_from_local_dir(dir)?);
    if let Ok(mut guard) = detector_cache().lock() {
        *guard = Some(CachedDetector {
            dir: dir.to_path_buf(),
            signature,
            detector: Arc::clone(&detector),
        });
    }
    Ok(detector)
}

/// 对共享供应商的指定模型运行模型数字指纹测试（使用默认参考库缓存与默认上游源）。
pub async fn fingerprint_provider(
    settings: &BackendSettings,
    gateway: &GatewaySettings,
    relay_id: &str,
    model: &str,
    options: FingerprintOptions<'_>,
) -> anyhow::Result<FingerprintReport> {
    fingerprint_provider_with_cache(
        settings,
        gateway,
        relay_id,
        model,
        options,
        &default_cache_dir(),
        DEFAULT_DATA_SOURCES,
    )
    .await
}

/// 同 [`fingerprint_provider`]，允许显式传入缓存目录与参考库下载源（供离线集成测试使用）。
pub async fn fingerprint_provider_with_cache(
    settings: &BackendSettings,
    gateway: &GatewaySettings,
    relay_id: &str,
    model: &str,
    options: FingerprintOptions<'_>,
    cache_dir: &Path,
    data_sources: &[&str],
) -> anyhow::Result<FingerprintReport> {
    let provider = gateway
        .provider(relay_id)
        .with_context(|| format!("供应商不存在：{relay_id}"))?;
    let mut relay = provider.relay.clone();
    let model = pick_model(&relay, model)?;
    let rounds_count = options.rounds.unwrap_or(3).clamp(1, 3);
    let reasoning_effort = options
        .reasoning_effort
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    let used_key = if let Some(id) = options.account_id {
        if options.key_id.is_some()
            || !crate::official_login::member_uses_official_login_transport(&relay)
        {
            bail!("仅 ChatGPT 订阅支持指定账号测试");
        }
        relay = key_pool::expand_keys(&relay)
            .into_iter()
            .find(|candidate| candidate.key.key_id == id)
            .context("测试账号已变更，请刷新供应商列表")?
            .relay;
        String::new()
    } else {
        select_key(&mut relay, options.key_id)?
    };

    let mut report = FingerprintReport {
        model: model.clone(),
        wire_api: protocol_label(&relay).to_string(),
        decision: "failed".to_string(),
        probability_status: "unavailable".to_string(),
        ..FingerprintReport::default()
    };
    if !used_key.is_empty() {
        report.key_id = used_key.clone();
        if let Some((name, tail)) = crate::relay_config::relay_test_key_identity(&relay) {
            report.key_name = name.unwrap_or_default();
            report.key_tail = tail;
        }
    }

    let started_all = Instant::now();

    // 1. 订阅额度门禁：与 probe_with_options 保持一致，不消耗被策略禁止的订阅。
    if let Err(error) = super::quota::dispatch_decision(gateway, &relay) {
        report.category = "subscription_policy".to_string();
        report.error = truncate(&error.to_string(), ERROR_LIMIT).0;
        report.total_ms = elapsed_ms(started_all);
        return Ok(report);
    }

    // 2. 确保本地参考库就绪（离线加载或显式自动下载）。
    let mut status = bank_status_at(cache_dir);
    if !status.ready {
        if options.auto_download {
            status = refresh_bank_at(cache_dir, data_sources).await?;
        } else {
            bail!("尚未下载指纹参考库，请先点击下载参考库后再运行测试。");
        }
    }
    report.bank_built_at = status.built_at.clone();
    report.bank_model_count = status.model_count;
    let detector = get_or_load_detector(cache_dir)?;

    // 3. 生成随机整数挑战（本地 CSPRNG）。
    let challenges = engine::generate_challenges(rounds_count)
        .map_err(|error| anyhow::anyhow!("生成指纹挑战失败：{error}"))?;

    // 4. 准备凭据与协议（复用网关账号换 token 与 OpenCode 模型路由）。
    let mut prepared = match tokio::time::timeout(
        PREPARE_TIMEOUT,
        accounts::prepare_relay(&relay),
    )
    .await
    {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => {
            report.category = "auth".to_string();
            report.error = truncate(&crate::protocol_proxy::error_chain(&error), ERROR_LIMIT).0;
            report.total_ms = elapsed_ms(started_all);
            return Ok(report);
        }
        Err(_) => {
            report.category = "timeout".to_string();
            report.error = format!("准备认证超过 {} 秒，已放弃", PREPARE_TIMEOUT.as_secs());
            report.total_ms = elapsed_ms(started_all);
            return Ok(report);
        }
    };
    if let Err(reason) = opencode::prepare(&mut prepared, &model, None) {
        report.category = "not_found".to_string();
        report.error = truncate(&reason, ERROR_LIMIT).0;
        report.total_ms = elapsed_ms(started_all);
        return Ok(report);
    }
    prepared.protocol = prepared.protocol_for_model(&model);
    report.wire_api = protocol_label(&prepared).to_string();

    let candidate = GatewayCandidate {
        key: KeyRef {
            relay_id: prepared.id.clone(),
            key_id: if relay.account_id.is_empty() {
                used_key
            } else {
                relay.account_id.clone()
            },
            purpose: Default::default(),
            fingerprint: 0,
        },
        relay: prepared,
        upstream_model: model.clone(),
        window: None,
        max_output_tokens: None,
        limits: KeyLimits::default(),
    };

    // 5. 串行采样（遇不可恢复错误立即熔断，避免白烧 token）。
    let mut outputs: Vec<engine::Output> = Vec::with_capacity(challenges.len());
    for (index, challenge) in challenges.iter().enumerate() {
        if elapsed_ms(started_all) >= FINGERPRINT_TOTAL_TIMEOUT.as_millis() as u64 {
            report.stopped = format!(
                "整轮超过 {} 秒，已中止剩余轮次",
                FINGERPRINT_TOTAL_TIMEOUT.as_secs()
            );
            break;
        }
        if index > 0 {
            tokio::time::sleep(ROUND_GAP).await;
        }
        let round_started = Instant::now();
        let attempt = match tokio::time::timeout(
            FINGERPRINT_ROUND_TIMEOUT,
            run_single_round(
                settings,
                &relay,
                &candidate,
                &model,
                &challenge.prompt,
                reasoning_effort.as_deref(),
                round_started,
            ),
        )
        .await
        {
            Ok(attempt) => attempt,
            Err(_) => RoundAttempt {
                category: Some("timeout"),
                error: format!(
                    "{} 秒内没有完成，已放弃本轮",
                    FINGERPRINT_ROUND_TIMEOUT.as_secs()
                ),
                breaker: true,
                ..RoundAttempt::default()
            },
        };

        if let Some(wire_api) = attempt.wire_api {
            report.wire_api = wire_api.to_string();
        }
        for reported in attempt.reported_models {
            observe_model(&mut report.reported_models, reported.source, &reported.model);
        }
        if let Some(tokens) = attempt.input_tokens {
            report.total_input_tokens = report.total_input_tokens.saturating_add(tokens);
        }
        if let Some(tokens) = attempt.output_tokens {
            report.total_output_tokens = report.total_output_tokens.saturating_add(tokens);
        }

        let minimum = minimum_numbers(challenge.expected_count);
        let parsed = if attempt.error.is_empty() {
            engine::parse_numbers(&attempt.reply).len()
        } else {
            0
        };
        let accepted = attempt.error.is_empty() && (parsed as u64) >= minimum;

        report.rounds.push(FingerprintRoundResult {
            index: index + 1,
            expected_count: challenge.expected_count,
            parsed_numbers: parsed,
            minimum_numbers: minimum,
            accepted,
            out_of_range_count: 0,
            http_status: attempt.http_status,
            first_token_ms: attempt.first_token_ms,
            total_ms: elapsed_ms(round_started),
            input_tokens: attempt.input_tokens,
            output_tokens: attempt.output_tokens,
            completed: attempt.completed,
            error: attempt.error.clone(),
        });

        if attempt.error.is_empty() {
            outputs.push(engine::Output {
                text: attempt.reply,
                expected_count: challenge.expected_count,
            });
        } else {
            if report.category.is_empty()
                && let Some(cat) = attempt.category
            {
                report.category = cat.to_string();
            }
            if report.error.is_empty() {
                report.error = attempt.error.clone();
            }
            if attempt.breaker {
                report.stopped = attempt.error;
                break;
            }
        }
    }

    // 6. 本地离线打分（绝不发送回复给任何外部服务）。
    if !outputs.is_empty() {
        let analysis = detector
            .analyze(&outputs, false)
            .map_err(|error| anyhow::anyhow!("指纹离线打分失败：{error}"))?;
        apply_analysis(&mut report, &analysis);
    }

    report.total_ms = elapsed_ms(started_all);
    Ok(report)
}

#[derive(Default)]
struct RoundAttempt {
    http_status: Option<u16>,
    wire_api: Option<&'static str>,
    reported_models: Vec<ReportedModel>,
    first_token_ms: Option<u64>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    completed: bool,
    reply: String,
    category: Option<&'static str>,
    error: String,
    breaker: bool,
}

async fn run_single_round(
    settings: &BackendSettings,
    original_relay: &RelayProfile,
    candidate: &GatewayCandidate,
    model: &str,
    prompt: &str,
    reasoning_effort: Option<&str>,
    started: Instant,
) -> RoundAttempt {
    let request = GatewayRequest {
        responses_body: fingerprint_body(model, prompt, reasoning_effort),
        anthropic: None,
        user_agent: None,
        session_headers: ProxySessionHeaders::default(),
        live_request_id: None,
        // 不做请求避震重试：如实观察上游返回。
        auto_retry: false,
        is_stream: true,
        upstream_path: "/responses",
        client: None,
        queue_timeout: Duration::ZERO,
    };

    let (mut response, class) = match pipeline::attempt_once(settings, candidate, &request).await {
        Ok(pair) => pair,
        Err(error) => {
            let category = transport_category(&error);
            return RoundAttempt {
                category: Some(category),
                error: truncate(&crate::protocol_proxy::error_chain(&error), ERROR_LIMIT).0,
                breaker: matches!(
                    category,
                    "auth" | "connect" | "timeout" | "subscription_policy"
                ),
                ..RoundAttempt::default()
            };
        }
    };

    let mut reported_models = Vec::new();
    if let Some(inner) = response.response.as_ref() {
        for name in ["openai-model", "x-openai-model"] {
            if let Some(value) = inner.headers().get(name).and_then(|v| v.to_str().ok()) {
                observe_model(&mut reported_models, name, value);
            }
        }
    }
    let http_status = response.status_code;
    let wire_api = wire_label(response.wire_api);
    if super::copilot_auto::is_alias(model)
        && accounts::relay_account_kind(original_relay).as_deref() == Some("copilot")
        && let Some(trace) = response.request_trace.as_ref()
        && trace.upstream_model_bound
        && !trace.upstream_model.is_empty()
    {
        observe_model(&mut reported_models, "Copilot Auto", &trace.upstream_model);
    }

    if class.is_some() || !response.is_success() {
        let body = response.read_body().await.unwrap_or_default();
        if let Ok(value) = serde_json::from_slice::<Value>(&body) {
            observe_payload(&mut reported_models, &value);
        }
        let category = failure_category(http_status, class.as_ref(), &body);
        let text = String::from_utf8_lossy(&body);
        let error = if text.trim().is_empty() {
            format!("上游返回 HTTP {http_status}，没有错误内容")
        } else {
            truncate(text.trim(), ERROR_LIMIT).0
        };
        let breaker = matches!(
            category,
            "auth" | "not_found" | "quota" | "rate_limited" | "subscription_policy"
        ) || matches!(http_status, 401 | 403 | 404);
        return RoundAttempt {
            http_status: Some(http_status),
            wire_api: Some(wire_api),
            reported_models,
            category: Some(category),
            error,
            breaker,
            ..RoundAttempt::default()
        };
    }

    let read = read_reply_with_limit(&mut response, started, FINGERPRINT_REPLY_LIMIT).await;
    reported_models.extend(read.reported_models);
    if let Some(error) = read.error {
        let category = stream_error_category(&error);
        return RoundAttempt {
            http_status: Some(http_status),
            wire_api: Some(wire_api),
            reported_models,
            first_token_ms: read.first_token_ms,
            input_tokens: read.input_tokens,
            output_tokens: read.output_tokens,
            category: Some(category),
            error: truncate(&error, ERROR_LIMIT).0,
            breaker: matches!(category, "not_found" | "quota" | "rate_limited"),
            ..RoundAttempt::default()
        };
    }

    RoundAttempt {
        http_status: Some(http_status),
        wire_api: Some(wire_api),
        reported_models,
        first_token_ms: read.first_token_ms,
        input_tokens: read.input_tokens,
        output_tokens: read.output_tokens,
        completed: read.completed,
        reply: read.reply,
        ..RoundAttempt::default()
    }
}

fn fingerprint_body(model: &str, prompt: &str, reasoning_effort: Option<&str>) -> Value {
    let mut body = json!({
        "model": model,
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": prompt }]
        }],
        "max_output_tokens": FINGERPRINT_MAX_OUTPUT_TOKENS,
        "stream": true
    });
    if let Some(effort) = reasoning_effort {
        body["reasoning"] = json!({ "effort": effort });
    }
    body
}

fn minimum_numbers(expected: u64) -> u64 {
    80.max((expected as f64 * 0.55).ceil() as u64)
}

fn apply_analysis(report: &mut FingerprintReport, analysis: &engine::Analysis) {
    report.decision = match analysis.decision {
        engine::Decision::Scored => "scored",
        engine::Decision::Partial => "partial",
        engine::Decision::Unscorable => "unscorable",
        engine::Decision::NotModel => "not_model",
    }
    .to_string();
    report.ok = matches!(
        analysis.decision,
        engine::Decision::Scored | engine::Decision::Partial | engine::Decision::NotModel
    );
    if report.ok {
        report.category.clear();
        report.error.clear();
    }
    report.prediction = analysis.prediction.clone();
    report.prediction_name = analysis.prediction_name.clone();
    report.family_prediction = analysis.family_prediction.clone();
    report.family_prediction_name = analysis.family_prediction_name.clone();
    report.ranking_score = analysis.ranking_score;
    report.probability = analysis.probability;
    report.probability_status = match analysis.probability_status {
        engine::ProbabilityStatus::ReferenceCalibrated => "reference_calibrated",
        engine::ProbabilityStatus::Unavailable => "unavailable",
    }
    .to_string();
    report.evidence_insufficient = analysis.evidence.insufficient;
    report.evidence_label = analysis.evidence.label.clone();
    report.evidence_reason = analysis.evidence.reason.clone();
    report.sequence_model_like = analysis.sequence.as_ref().map(|seq| seq.model_like);
    report.used_outputs = analysis.used_outputs;
    report.candidates = analysis
        .results
        .iter()
        .take(TOP_CANDIDATES)
        .map(|item| FingerprintCandidate {
            model: item.model.clone(),
            display_name: item.display_name.clone(),
            family: item.family.clone(),
            family_name: item.family_name.clone(),
            score: item.score,
            probability: item.probability,
        })
        .collect();

    // 将诊断结果回填到对应成功采样的轮次里（便于前端显示每轮解析与超范围计数）。
    let mut diag_iter = analysis.diagnostics.iter();
    for round in &mut report.rounds {
        if round.error.is_empty()
            && let Some(diag) = diag_iter.next()
        {
            round.parsed_numbers = diag.parsed_numbers;
            round.minimum_numbers = diag.minimum_numbers;
            round.accepted = diag.accepted;
            round.out_of_range_count = diag.raw_out_of_range_count;
        }
    }
}

/// 暴露给同 crate / 单元测试的诊断辅助（确认 probe 模块可见）。
#[allow(dead_code)]
fn _probe_link_check(_: &probe::ProbeResult) {}
