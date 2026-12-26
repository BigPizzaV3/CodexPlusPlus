//! 输入框听写的独立 OpenAI 兼容适配器。音频和密钥不写入诊断日志。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde_json::{Value, json};

use crate::settings::{BackendSettings, DictationProvider, DictationSettings};

/// 总开关只控制运行时能力，不修改用户保存的语音开关或独立密钥。
pub(crate) fn effective_settings(settings: &BackendSettings) -> DictationSettings {
    let mut effective = settings.dictation.clone();
    // 兼容早期版本把本地 SenseVoice 保存成 API provider + local:// URL 的配置。
    // 这类配置不能再走 HTTP(S) endpoint 校验，否则点击语音输入时会被误报为
    // “语音服务需要 HTTP(S) 地址”。
    if is_local_sensevoice(&effective) {
        effective.provider = DictationProvider::SenseVoice;
    }
    effective.enabled &= settings.enhancements_enabled;
    effective
}

fn is_local_sensevoice(settings: &DictationSettings) -> bool {
    settings.provider == DictationProvider::SenseVoice
        || settings
            .base_url
            .trim()
            .trim_end_matches('/')
            .eq_ignore_ascii_case("local://sensevoice")
}

pub const MAX_AUDIO_BODY_BYTES: usize = 25 * 1024 * 1024;
const PCM_WAV_HEADER_BYTES: usize = 44;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
pub const TOKEN_HEADER: &str = "X-Codex-Plus-Dictation-Token";
static HELPER_TOKEN: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());
static LOCAL_RECOGNIZER_SLOTS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(1)));
static LOCAL_DOWNLOAD_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static LOCAL_DOWNLOAD_STATE: LazyLock<Mutex<Value>> =
    LazyLock::new(|| Mutex::new(json!({ "phase": "idle" })));

const SENSEVOICE_MODEL_URL: &str = "https://huggingface.co/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/2365baeacb507f821a0c8120fcee3d484dba7a07/model.int8.onnx";
const SENSEVOICE_MODEL_BYTES: u64 = 239_233_841;
const SENSEVOICE_MODEL_SHA256: &str =
    "c71f0ce00bec95b07744e116345e33d8cbbe08cef896382cf907bf4b51a2cd51";
const SENSEVOICE_TOKENS_URL: &str = "https://huggingface.co/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/2365baeacb507f821a0c8120fcee3d484dba7a07/tokens.txt";
const SENSEVOICE_TOKENS_BYTES: u64 = 315_894;
const SENSEVOICE_TOKENS_SHA256: &str =
    "f449eb28dc567533d7fa59be34e2abca8784f771850c78a47fb731a31429a1dc";

fn local_model_dir() -> PathBuf {
    crate::codex_home::default_codex_home_dir()
        .join("speech-to-text")
        .join("sensevoice-onnx")
}

fn local_model_ready() -> bool {
    let root = local_model_dir();
    SENSEVOICE_ASSETS.iter().all(|asset| {
        std::fs::metadata(root.join(asset.name))
            .is_ok_and(|meta| meta.is_file() && meta.len() == asset.bytes)
    })
}

pub(crate) fn ensure_local_sensevoice_available(
    settings: &DictationSettings,
) -> Result<(), DictationError> {
    if !settings.enabled {
        return Err(DictationError::new(403, "语音输入未启用"));
    }
    if !is_local_sensevoice(settings) {
        return Err(DictationError::new(403, "此语音连接仅支持本地 SenseVoice"));
    }
    if !local_model_ready() {
        return Err(DictationError::new(503, "本地 SenseVoice 模型未就绪"));
    }
    Ok(())
}

/// 只通过特权 bridge 发给当前应用；公开 HTTP 状态接口不能返回这个 capability。
pub(crate) fn helper_token() -> &'static str {
    &HELPER_TOKEN
}

pub(crate) fn valid_helper_token(token: Option<&str>) -> bool {
    token.is_some_and(|token| token == helper_token())
}

/// 录音与转写须使用同一份有效配置。仅向特权桥返回进程内可比的版本，
/// 不暴露地址、凭据或能在进程外复算的凭据摘要。
pub(crate) fn service_revision(settings: &DictationSettings) -> String {
    static SALT: LazyLock<uuid::Uuid> = LazyLock::new(uuid::Uuid::new_v4);
    let mut digest = Sha256::new();
    digest.update(SALT.as_bytes());
    digest.update(serde_json::to_vec(settings).expect("serializable dictation settings"));
    format!("{:x}", digest.finalize())
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct DictationError {
    pub status: u16,
    pub message: String,
}

impl DictationError {
    fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

fn endpoint(settings: &DictationSettings) -> Result<reqwest::Url, DictationError> {
    let url = reqwest::Url::parse(settings.base_url.trim())
        .map_err(|_| DictationError::new(400, "语音服务地址无效"))?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(DictationError::new(
            400,
            "语音服务需要 HTTP(S) 地址，不能在 URL 中放凭据或查询参数",
        ));
    }
    reqwest::Url::parse(&crate::protocol_proxy::audio_transcriptions_url(
        url.as_str(),
    ))
    .map_err(|_| DictationError::new(400, "语音服务地址无效"))
}

fn api_key(settings: &DictationSettings) -> Result<String, DictationError> {
    if !settings.api_key.trim().is_empty() {
        return Ok(settings.api_key.trim().to_string());
    }
    let name = settings.api_key_env.trim();
    if name.is_empty() {
        return Ok(String::new());
    }
    if !name.bytes().enumerate().all(|(index, byte)| {
        byte == b'_' || byte.is_ascii_alphabetic() || (index > 0 && byte.is_ascii_digit())
    }) {
        return Err(DictationError::new(400, "语音 API Key 环境变量名称无效"));
    }
    // 不读取 OPENAI_API_KEY 等隐式默认值，也不回退到编码供应商密钥。
    std::env::var(name)
        .map(|key| key.trim().to_string())
        .map_err(|_| DictationError::new(400, "语音 API Key 环境变量未设置"))
}

fn configuration(settings: &DictationSettings) -> Result<(reqwest::Url, String), DictationError> {
    let url = endpoint(settings)?;
    if settings.model.trim().is_empty()
        || settings.model.len() > 256
        || settings.model.chars().any(char::is_control)
    {
        return Err(DictationError::new(400, "请配置有效的语音转写模型"));
    }
    let key = api_key(settings)?;
    let local = matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
    );
    if key.is_empty() && !local {
        return Err(DictationError::new(400, "请配置独立的语音 API Key"));
    }
    if !key.is_empty() && HeaderValue::from_str(&format!("Bearer {key}")).is_err() {
        return Err(DictationError::new(400, "语音 API Key 格式无效"));
    }
    Ok((url, key))
}

pub fn public_status(settings: &DictationSettings) -> Value {
    if is_local_sensevoice(settings) {
        let ready = local_model_ready();
        return json!({
            "enabled": settings.enabled,
            "configured": ready,
            "provider": "sensevoice",
            "modelReady": ready,
            "modelBytes": SENSEVOICE_MODEL_BYTES,
            "modelSizeBytes": SENSEVOICE_MODEL_BYTES + SENSEVOICE_TOKENS_BYTES,
            "message": if ready { "本地 SenseVoice 模型已准备" } else { "请先在 Codex增强 → 语音输入配置页手动下载 SenseVoice 模型" },
        });
    }
    let provider = endpoint(settings)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_default();
    let result = configuration(settings);
    let error = result.as_ref().err().map(|error| error.message.as_str());
    json!({ "enabled": settings.enabled, "configured": result.is_ok(), "provider": provider, "error": error, "message": error })
}

struct Recording<'a> {
    audio: &'a [u8],
    filename: String,
    mime_type: String,
    language: String,
}

fn parameter(header: &str, key: &str) -> Option<String> {
    header.split(';').skip(1).find_map(|part| {
        let (name, value) = part.trim().split_once('=')?;
        (name.trim().eq_ignore_ascii_case(key)).then(|| value.trim().trim_matches('"').to_string())
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|value| value == needle)
}

fn find_part_boundary(haystack: &[u8], delimiter: &[u8]) -> Option<usize> {
    haystack
        .windows(delimiter.len())
        .enumerate()
        .find_map(|(index, value)| {
            if value != delimiter {
                return None;
            }
            let suffix = &haystack[index + delimiter.len()..];
            // 音频内可能出现 boundary 前缀；只有完整的分隔行才结束当前 part。
            (suffix.starts_with(b"\r\n") || suffix == b"--" || suffix.starts_with(b"--\r\n"))
                .then_some(index)
        })
}

fn recording<'a>(body: &'a [u8], content_type: &str) -> Result<Recording<'a>, DictationError> {
    if body.len() > MAX_AUDIO_BODY_BYTES {
        return Err(DictationError::new(413, "语音上传超过 25 MiB 限制"));
    }
    let malformed = || DictationError::new(400, "语音上传需要包含 file 的有效 multipart/form-data");
    if !content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
    {
        return Err(malformed());
    }
    let boundary = parameter(content_type, "boundary")
        .filter(|boundary| {
            !boundary.is_empty()
                && boundary.len() <= 70
                && boundary.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric()
                        || matches!(byte, b'-' | b'_' | b'.' | b'=' | b'+' | b'/')
                })
        })
        .ok_or_else(malformed)?;
    let delimiter = format!("--{boundary}");
    let mut remaining = body
        .strip_prefix(delimiter.as_bytes())
        .ok_or_else(malformed)?;
    let next_part = format!("\r\n{delimiter}").into_bytes();
    let mut audio = None;
    let mut filename = "dictation.webm".to_string();
    let mut mime_type = "audio/webm".to_string();
    let mut language = String::new();
    let mut parts = 0;
    loop {
        if let Some(tail) = remaining.strip_prefix(b"--") {
            if !tail.trim_ascii().is_empty() {
                return Err(malformed());
            }
            break;
        }
        parts += 1;
        if parts > 16 {
            return Err(malformed());
        }
        remaining = remaining.strip_prefix(b"\r\n").ok_or_else(malformed)?;
        let headers_end = find_bytes(remaining, b"\r\n\r\n")
            .filter(|length| *length <= 8192)
            .ok_or_else(malformed)?;
        let headers = std::str::from_utf8(&remaining[..headers_end]).map_err(|_| malformed())?;
        let data = &remaining[headers_end + 4..];
        let end = find_part_boundary(data, &next_part).ok_or_else(malformed)?;
        let value = &data[..end];
        let disposition = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-disposition")
                    .then_some(value.trim())
            })
            .ok_or_else(malformed)?;
        match parameter(disposition, "name").as_deref() {
            Some("file") => {
                if audio.is_some() || value.is_empty() {
                    return Err(malformed());
                }
                audio = Some(value);
                if let Some(name) = parameter(disposition, "filename") {
                    let name: String = name
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
                        .take(128)
                        .collect();
                    if !name.is_empty() {
                        filename = name;
                    }
                }
                if let Some(mime) = headers.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-type")
                        .then_some(value.trim())
                }) {
                    if mime.len() > 128 || !mime.is_ascii() || mime.chars().any(char::is_control) {
                        return Err(malformed());
                    }
                    mime_type = mime.to_string();
                }
            }
            Some("language") => {
                if value.len() > 32 {
                    return Err(malformed());
                }
                language = std::str::from_utf8(value)
                    .map_err(|_| malformed())?
                    .trim()
                    .to_string();
            }
            _ => {}
        }
        remaining = &data[end + next_part.len()..];
    }
    Ok(Recording {
        audio: audio.ok_or_else(malformed)?,
        filename,
        mime_type,
        language,
    })
}

fn add_field(body: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
        .as_bytes(),
    );
}

#[derive(Clone, Copy)]
struct LocalAsset {
    name: &'static str,
    url: &'static str,
    bytes: u64,
    sha256: &'static str,
}

const SENSEVOICE_ASSETS: [LocalAsset; 2] = [
    LocalAsset {
        name: "model.int8.onnx",
        url: SENSEVOICE_MODEL_URL,
        bytes: SENSEVOICE_MODEL_BYTES,
        sha256: SENSEVOICE_MODEL_SHA256,
    },
    LocalAsset {
        name: "tokens.txt",
        url: SENSEVOICE_TOKENS_URL,
        bytes: SENSEVOICE_TOKENS_BYTES,
        sha256: SENSEVOICE_TOKENS_SHA256,
    },
];

fn local_asset_verified(path: &std::path::Path, asset: &LocalAsset) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != asset.bytes {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        match std::io::Read::read(&mut file, &mut buffer) {
            Ok(0) => break,
            Ok(length) => digest.update(&buffer[..length]),
            Err(_) => return false,
        }
    }
    format!("{:x}", digest.finalize()) == asset.sha256
}

/// 配置页只读取缓存与任务状态，不触发下载。
pub fn local_model_status() -> Value {
    let mut state = LOCAL_DOWNLOAD_STATE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    state["modelReady"] = json!(local_model_ready());
    state["totalBytes"] = json!(SENSEVOICE_MODEL_BYTES + SENSEVOICE_TOKENS_BYTES);
    state
}

fn publish_local_download(state: Value) {
    *LOCAL_DOWNLOAD_STATE
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = state;
}

/// 仅管理器的手动下载按钮调用；转写入口绝不调用此函数。
pub async fn prepare_local_model() -> Result<Value, DictationError> {
    let _guard = LOCAL_DOWNLOAD_LOCK
        .try_lock()
        .map_err(|_| DictationError::new(409, "本地语音模型正在下载，请等待"))?;
    publish_local_download(json!({ "phase": "downloading", "completedBytes": 0 }));
    let result = async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3_600))
            .user_agent("CodexPlusPlus SenseVoice/1.0")
            .build()
            .map_err(|_| DictationError::new(502, "无法创建本地语音模型连接"))?;
        let mut completed = 0;
        for asset in &SENSEVOICE_ASSETS {
            download_local_asset(&client, asset, completed, &local_model_dir()).await?;
            completed += asset.bytes;
        }
        Ok::<(), DictationError>(())
    }
    .await;
    match result {
        Ok(()) => {
            publish_local_download(
                json!({ "phase": "ready", "completedBytes": SENSEVOICE_MODEL_BYTES + SENSEVOICE_TOKENS_BYTES }),
            );
            Ok(local_model_status())
        }
        Err(error) => {
            publish_local_download(json!({ "phase": "failed", "message": error.message }));
            Err(error)
        }
    }
}

/// 检查本地缓存的固定大小与 SHA-256；缺失或损坏时只报错，不创建目录、不联网。
fn verified_local_assets(root: &std::path::Path) -> Result<Vec<PathBuf>, DictationError> {
    SENSEVOICE_ASSETS
        .iter()
        .map(|asset| {
            let path = root.join(asset.name);
            if local_asset_verified(&path, asset) {
                Ok(path)
            } else {
                Err(DictationError::new(
                    400,
                    "SenseVoice 模型缺失或校验失败，请在语音输入配置页手动下载",
                ))
            }
        })
        .collect()
}

async fn download_local_asset(
    client: &reqwest::Client,
    asset: &LocalAsset,
    completed: u64,
    root: &std::path::Path,
) -> Result<PathBuf, DictationError> {
    publish_local_download(
        json!({ "phase": "downloading", "resource": asset.name, "completedBytes": completed }),
    );
    tokio::fs::create_dir_all(root)
        .await
        .map_err(|_| DictationError::new(500, "无法创建本地语音模型目录"))?;
    let destination = root.join(asset.name);
    let verified = tokio::task::spawn_blocking({
        let destination = destination.clone();
        let asset = *asset;
        move || local_asset_verified(&destination, &asset)
    })
    .await
    .unwrap_or(false);
    if verified {
        return Ok(destination);
    }
    let partial = root.join(format!("{}.{}.part", asset.name, uuid::Uuid::new_v4()));
    let mirror_url = asset
        .url
        .replacen("https://huggingface.co", "https://hf-mirror.com", 1);
    let mut last_error = None;
    for url in [asset.url.to_string(), mirror_url] {
        let response = match client.get(&url).send().await {
            Ok(response)
                if response.status().is_success()
                    && response
                        .content_length()
                        .is_none_or(|length| length == asset.bytes) =>
            {
                response
            }
            Ok(response) => {
                last_error = Some(format!("HTTP {}", response.status().as_u16()));
                continue;
            }
            Err(_) => {
                last_error = Some("无法连接模型下载源".to_string());
                continue;
            }
        };
        let mut file = match tokio::fs::File::create(&partial).await {
            Ok(file) => file,
            Err(_) => return Err(DictationError::new(500, "无法写入本地语音模型缓存")),
        };
        let mut digest = Sha256::new();
        let mut bytes = 0u64;
        let mut stream = response.bytes_stream();
        let mut failed = None;
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(_) => {
                    failed = Some("模型下载中断，请重试".to_string());
                    break;
                }
            };
            bytes = bytes.saturating_add(chunk.len() as u64);
            if bytes > asset.bytes {
                failed = Some("模型文件大小超过预期".to_string());
                break;
            }
            if tokio::io::AsyncWriteExt::write_all(&mut file, &chunk)
                .await
                .is_err()
            {
                failed = Some("写入模型文件失败".to_string());
                break;
            }
            digest.update(&chunk);
            publish_local_download(
                json!({ "phase": "downloading", "resource": asset.name, "completedBytes": completed + bytes }),
            );
        }
        if failed.is_none()
            && (bytes != asset.bytes || format!("{:x}", digest.finalize()) != asset.sha256)
        {
            failed = Some("模型文件完整性校验失败".to_string());
        }
        // tokio 的 write_all 只把数据交给后台线程，不 flush 就 drop/rename，文件可能还没写完：
        // 发布出去的是半截模型，随后的校验在 Windows 上会失败（CI 偶发红过）。
        if failed.is_none() && tokio::io::AsyncWriteExt::flush(&mut file).await.is_err() {
            failed = Some("写入模型文件失败".to_string());
        }
        drop(file);
        if failed.is_none() {
            if tokio::fs::rename(&partial, &destination).await.is_ok() {
                return Ok(destination);
            }
            failed = Some("无法发布模型缓存文件".to_string());
        }
        let _ = tokio::fs::remove_file(&partial).await;
        last_error = failed;
    }
    Err(DictationError::new(
        502,
        format!(
            "本地 SenseVoice 模型下载失败{}",
            last_error.map(|e| format!("：{e}")).unwrap_or_default()
        ),
    ))
}

fn validate_local_wav(audio: &[u8]) -> Result<(), DictationError> {
    if audio.len() < 44 || &audio[..4] != b"RIFF" || &audio[8..12] != b"WAVE" {
        return Err(DictationError::new(400, "本地 SenseVoice 需要 WAV 音频"));
    }
    if u16::from_le_bytes([audio[20], audio[21]]) != 1
        || u16::from_le_bytes([audio[22], audio[23]]) != 1
        || u32::from_le_bytes([audio[24], audio[25], audio[26], audio[27]]) != 16_000
        || u16::from_le_bytes([audio[34], audio[35]]) != 16
    {
        return Err(DictationError::new(
            400,
            "本地 SenseVoice 需要 16 kHz 单声道 PCM WAV",
        ));
    }
    Ok(())
}

/// 进程级缓存的本地 SenseVoice recognizer。
///
/// 之前每次转写都重新 `OfflineRecognizer::create`，实测 1 秒音频也要 9~18 秒，而且耗时
/// 几乎与音频长度无关——瓶颈是 239 MB 模型的加载与特征提取器初始化，不是解码。模型和
/// 语言不变时复用同一个 recognizer，单次转写只剩解码与传输；代价是常驻一份模型内存。
struct CachedLocalRecognizer {
    model: PathBuf,
    tokens: PathBuf,
    language: String,
    /// 两个资产文件各自的 (大小, 修改时间)；任一变化都要重建 recognizer。
    signature: ((u64, u64), (u64, u64)),
    recognizer: sherpa_onnx::OfflineRecognizer,
}

/// 本地识别的专用线程。
///
/// sherpa 的 `OfflineRecognizer` 由 crate 手动标了 `Send`/`Sync`，但它内部是 C++ 句柄
/// 加自建线程池。实测在高频复用下出现过 helper 进程静默退出的情况（无崩溃报告），
/// 而单线程复用时各类场景都稳定。所以把加载与解码都固定在同一个线程里：既不跨线程
/// 碰 FFI 句柄，也天然把并发请求排成一条队，串行语义不再依赖 tokio 阻塞池的调度。
enum LocalRecognizerRequest {
    Transcribe {
        samples: Vec<f32>,
        language: String,
        reply: std::sync::mpsc::Sender<Result<String, DictationError>>,
    },
}

static LOCAL_RECOGNIZER_TX: LazyLock<Option<std::sync::mpsc::Sender<LocalRecognizerRequest>>> =
    LazyLock::new(|| {
        let (sender, receiver) = std::sync::mpsc::channel::<LocalRecognizerRequest>();
        std::thread::Builder::new()
            .name("codex-plus-dictation".to_string())
            .spawn(move || local_recognizer_loop(receiver))
            .map(|_| sender)
            .ok()
    });

fn local_recognizer_loop(receiver: std::sync::mpsc::Receiver<LocalRecognizerRequest>) {
    let mut cached: Option<CachedLocalRecognizer> = None;
    while let Ok(LocalRecognizerRequest::Transcribe {
        samples,
        language,
        reply,
    }) = receiver.recv()
    {
        let result = recognize_local(&mut cached, &samples, &language);
        // 调用方已经走远时忽略发送失败：这条线程只负责把结果交回去。
        let _ = reply.send(result);
    }
}

/// SenseVoice 只吃 16 kHz 单声道，这个值同时是 `validate_local_wav` 校验过的采样率。
const LOCAL_SAMPLE_RATE: i32 = 16_000;

/// 轻量文件指纹：加载过的模型只要大小与修改时间没变就直接复用。
fn local_asset_signature(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let modified = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some((meta.len(), modified))
}

/// 16 kHz 单声道 PCM 转 f32 样本；调用前 `validate_local_wav` 已确认头部格式。
fn local_wav_samples(audio: &[u8]) -> Vec<f32> {
    audio[44..]
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32_768.0)
        .collect()
}

fn spawn_local_recognizer_waiter<T: Send + 'static>(
    answer: std::sync::mpsc::Receiver<T>,
    guards: Vec<Arc<OwnedSemaphorePermit>>,
) -> tokio::task::JoinHandle<Result<T, std::sync::mpsc::RecvError>> {
    tokio::task::spawn_blocking(move || {
        let result = answer.recv();
        drop(guards);
        result
    })
}

/// 在识别线程里跑一次本地识别；模型没变时复用缓存，既不重新加载也不重算 SHA256。
fn recognize_local(
    cached: &mut Option<CachedLocalRecognizer>,
    samples: &[f32],
    language: &str,
) -> Result<String, DictationError> {
    let root = local_model_dir();
    let model = root.join(SENSEVOICE_ASSETS[0].name);
    let tokens = root.join(SENSEVOICE_ASSETS[1].name);
    let signature = local_asset_signature(&model).zip(local_asset_signature(&tokens));
    let reusable = match (&*cached, signature) {
        (Some(entry), Some(signature)) => {
            entry.model == model
                && entry.tokens == tokens
                && entry.language == language
                && entry.signature == signature
        }
        _ => false,
    };
    if !reusable {
        // 只有真要加载时才做全量校验：239 MB 的 SHA256 不该出现在每次转写的路径上。
        verified_local_assets(&root)?;
        let mut config = sherpa_onnx::OfflineRecognizerConfig::default();
        config.model_config.sense_voice = sherpa_onnx::OfflineSenseVoiceModelConfig {
            model: Some(model.to_string_lossy().into_owned()),
            language: Some(language.to_string()),
            use_itn: true,
        };
        config.model_config.tokens = Some(tokens.to_string_lossy().into_owned());
        config.model_config.provider = Some("cpu".to_string());
        config.model_config.num_threads = 2;
        let recognizer = sherpa_onnx::OfflineRecognizer::create(&config)
            .ok_or_else(|| DictationError::new(502, "SenseVoice 模型加载失败"))?;
        *cached = Some(CachedLocalRecognizer {
            model,
            tokens,
            language: language.to_string(),
            signature: signature.unwrap_or_default(),
            recognizer,
        });
    }
    let entry = cached
        .as_ref()
        .ok_or_else(|| DictationError::new(500, "本地语音模型未就绪"))?;
    let stream = entry.recognizer.create_stream();
    // 直接送样本，不再为每次转写落一个临时 WAV 再读回来。
    stream.accept_waveform(LOCAL_SAMPLE_RATE, samples);
    entry.recognizer.decode(&stream);
    Ok(stream
        .get_result()
        .map(|result| result.text)
        .unwrap_or_default()
        .trim()
        .to_string())
}

/// 本地解码后允许的最大单声道源样本数（约 30 分钟 @ 48 kHz），防止恶意压缩音频撑爆内存。
const MAX_LOCAL_DECODED_SAMPLES: usize = 30 * 60 * 48_000;

/// 将本地 SenseVoice 支持的音频（16kHz PCM WAV 快路径，或 WebM/Opus、OGG/Opus、WAV、MP4/AAC、MP3、FLAC）
/// 统一解码并重采样为 16 kHz 单声道 `f32` 波形。
fn decode_local_audio_to_16k_mono(
    audio: &[u8],
    filename: &str,
    mime_type: &str,
) -> Result<Vec<f32>, DictationError> {
    if audio.is_empty() {
        return Err(DictationError::new(
            400,
            "本地 SenseVoice 无法解码空音频（支持 WAV / WebM / OGG / MP3 / M4A / FLAC）",
        ));
    }
    if validate_local_wav(audio).is_ok() {
        let samples = local_wav_samples(audio);
        if samples.is_empty() {
            return Err(DictationError::new(
                400,
                "本地 SenseVoice 需要非空 WAV 音频",
            ));
        }
        return Ok(samples);
    }

    use std::io::Cursor;
    use symphonia::core::codecs::audio::AudioDecoderOptions;
    use symphonia::core::codecs::registry::CodecRegistry;
    use symphonia::core::common::Tier;
    use symphonia::core::errors::Error as SymphoniaError;
    use symphonia::core::formats::probe::Hint;
    use symphonia::core::formats::{FormatOptions, TrackType};
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;

    let decode_err = || {
        DictationError::new(
            400,
            "本地 SenseVoice 无法解码该音频（支持 WAV / WebM / OGG / MP3 / M4A / FLAC）",
        )
    };

    let mut codecs = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut codecs);
    codecs.register_audio_decoder_at_tier::<symphonia_opus::OpusDecoder>(Tier::Fallback);

    let mut hint = Hint::new();
    if let Some(ext) = filename.rsplit('.').next().filter(|ext| !ext.is_empty() && *ext != filename)
    {
        hint.with_extension(&ext.to_ascii_lowercase());
    }
    let base_mime = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !base_mime.is_empty() {
        hint.mime_type(&base_mime);
    }

    let mss = MediaSourceStream::new(Box::new(Cursor::new(audio.to_vec())), Default::default());
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|_| decode_err())?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(decode_err)?;
    let track_id = track.id;
    let codec_params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or_else(decode_err)?
        .clone();
    let mut src_rate = codec_params.sample_rate.unwrap_or(0);
    let mut decoder = codecs
        .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())
        .map_err(|_| decode_err())?;

    let mut mono = Vec::new();
    let mut interleaved = Vec::new();
    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymphoniaError::IoError(err))
                if err.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(_) => {
                if !mono.is_empty() {
                    break;
                }
                return Err(decode_err());
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => {
                if !mono.is_empty() {
                    break;
                }
                return Err(decode_err());
            }
        };
        let frames = decoded.frames();
        if frames == 0 {
            continue;
        }
        let spec = decoded.spec();
        if src_rate == 0 {
            src_rate = spec.rate();
        }
        let channels = spec.channels().count().max(1);
        let needed = decoded.samples_interleaved();
        if interleaved.len() < needed {
            interleaved.resize(needed, 0.0f32);
        }
        decoded.copy_to_slice_interleaved(&mut interleaved[..needed]);
        if mono.len().saturating_add(frames) > MAX_LOCAL_DECODED_SAMPLES {
            return Err(DictationError::new(413, "语音时长超过 30 分钟限制"));
        }
        if channels == 1 {
            mono.extend_from_slice(&interleaved[..frames]);
        } else {
            let inv = 1.0 / channels as f32;
            for frame in interleaved[..frames * channels].chunks_exact(channels) {
                let sum: f32 = frame.iter().copied().sum();
                mono.push(sum * inv);
            }
        }
    }

    if mono.is_empty() || src_rate == 0 {
        return Err(decode_err());
    }
    Ok(resample_to_16khz(&mono, src_rate))
}

/// Hann 窗 sinc 抗混叠重采样到 16 kHz（给 SenseVoice 使用）。
fn resample_to_16khz(samples: &[f32], src_rate: u32) -> Vec<f32> {
    const TARGET_RATE: u32 = LOCAL_SAMPLE_RATE as u32;
    if samples.is_empty() || src_rate == 0 || src_rate == TARGET_RATE {
        return samples.to_vec();
    }
    let ratio = src_rate as f64 / TARGET_RATE as f64;
    let out_len = ((samples.len() as f64) / ratio).round().max(1.0) as usize;
    let cutoff = (TARGET_RATE as f64 / src_rate as f64).min(1.0);
    // 半窗半径：下采样时按比例拉宽以抑制混叠。
    let half_taps = ((8.0 / cutoff).ceil() as isize).clamp(8, 32);
    let mut output = Vec::with_capacity(out_len);
    let n = samples.len() as isize;
    for i in 0..out_len {
        let center = i as f64 * ratio;
        let center_idx = center.floor() as isize;
        let start = (center_idx - half_taps + 1).max(0);
        let end = (center_idx + half_taps).min(n - 1);
        let mut acc = 0.0f64;
        let mut weight_sum = 0.0f64;
        for idx in start..=end {
            let dist = idx as f64 - center;
            let x = dist * cutoff;
            let sinc = if x.abs() < 1e-9 {
                1.0
            } else {
                let px = std::f64::consts::PI * x;
                px.sin() / px
            };
            let window = 0.5
                * (1.0
                    + (std::f64::consts::PI * dist / half_taps as f64)
                        .clamp(-std::f64::consts::PI, std::f64::consts::PI)
                        .cos());
            let w = sinc * window;
            acc += samples[idx as usize] as f64 * w;
            weight_sum += w;
        }
        output.push(if weight_sum.abs() > 1e-12 {
            (acc / weight_sum) as f32
        } else {
            0.0
        });
    }
    output
}

fn normalize_sensevoice_language(
    configured: &str,
    from_request: &str,
) -> Result<String, DictationError> {
    let configured = configured.trim();
    if !configured.is_empty() {
        return match configured {
            value @ ("auto" | "zh" | "en" | "yue" | "ja" | "ko") => Ok(value.to_string()),
            _ => Err(DictationError::new(400, "SenseVoice 不支持该语音语言")),
        };
    }
    // 请求侧（例如 Codex 原生听写）可能带 `zh-CN` / `en-US` 等区域标签，归并到 SenseVoice 支持的语言码。
    let req = from_request.trim().to_ascii_lowercase();
    let primary = req.split(['-', '_']).next().unwrap_or_default();
    let mapped = match primary {
        "zh" => "zh",
        "en" => "en",
        "yue" => "yue",
        "ja" => "ja",
        "ko" => "ko",
        _ => "auto",
    };
    Ok(mapped.to_string())
}

async fn transcribe_local_recording(
    settings: &DictationSettings,
    recording: Recording<'_>,
) -> Result<Value, DictationError> {
    transcribe_local_recording_with_guard(settings, recording, None).await
}

async fn transcribe_local_recording_with_guard(
    settings: &DictationSettings,
    recording: Recording<'_>,
    stream_guard: Option<Arc<OwnedSemaphorePermit>>,
) -> Result<Value, DictationError> {
    let language = normalize_sensevoice_language(&settings.language, &recording.language)?;
    let samples = if validate_local_wav(recording.audio).is_ok() {
        local_wav_samples(recording.audio)
    } else {
        let audio = recording.audio.to_vec();
        let filename = recording.filename.clone();
        let mime_type = recording.mime_type.clone();
        tokio::task::spawn_blocking(move || {
            decode_local_audio_to_16k_mono(&audio, &filename, &mime_type)
        })
        .await
        .map_err(|_| DictationError::new(500, "本地语音解码任务失败"))??
    };
    let recognizer_guard = LOCAL_RECOGNIZER_SLOTS
        .clone()
        .try_acquire_owned()
        .map_err(|_| DictationError::new(429, "本地语音识别正在处理中，请稍后重试"))?;
    let sender = LOCAL_RECOGNIZER_TX
        .as_ref()
        .ok_or_else(|| DictationError::new(500, "本地语音推理线程不可用"))?;
    let (reply, answer) = std::sync::mpsc::channel();
    sender
        .send(LocalRecognizerRequest::Transcribe {
            samples,
            language,
            reply,
        })
        .map_err(|_| DictationError::new(500, "本地语音推理线程已停止"))?;
    // 分段解码共享会话许可；断开 socket 也必须等不可取消的推理真正完成才释放容量。
    let mut guards = vec![Arc::new(recognizer_guard)];
    if let Some(stream_guard) = stream_guard {
        guards.push(stream_guard);
    }
    let text = spawn_local_recognizer_waiter(answer, guards)
        .await
        .map_err(|_| DictationError::new(500, "本地 SenseVoice 推理失败"))?
        .map_err(|_| DictationError::new(500, "本地语音推理线程已停止"))??;
    Ok(json!({ "text": text }))
}

pub(crate) fn pcm16_mono_16khz_wav(pcm: &[u8]) -> Vec<u8> {
    let mut wav = Vec::with_capacity(PCM_WAV_HEADER_BYTES + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36u32 + pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&16_000u32.to_le_bytes());
    wav.extend_from_slice(&32_000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

fn validate_local_pcm16(pcm: &[u8]) -> Result<(), DictationError> {
    if pcm.is_empty() || pcm.len() % 2 != 0 {
        return Err(DictationError::new(400, "PCM 音频为空或长度无效"));
    }
    if pcm.len() > MAX_AUDIO_BODY_BYTES - PCM_WAV_HEADER_BYTES {
        return Err(DictationError::new(413, "PCM 音频超过 25 MiB 限制"));
    }
    Ok(())
}

/// 专供本地语音 WebSocket 使用；非 SenseVoice 配置会在进入转写器前被拒绝，
/// 不会沿用通用 `transcribe` 的 API provider 路径。
#[cfg(test)]
pub(crate) async fn transcribe_local_pcm16(
    settings: &DictationSettings,
    pcm: &[u8],
    language: Option<&str>,
) -> Result<String, DictationError> {
    transcribe_local_pcm16_with_guard(settings, pcm, language, None).await
}

pub(crate) async fn transcribe_local_pcm16_with_guard(
    settings: &DictationSettings,
    pcm: &[u8],
    language: Option<&str>,
    stream_guard: Option<Arc<OwnedSemaphorePermit>>,
) -> Result<String, DictationError> {
    ensure_local_sensevoice_available(settings)?;
    validate_local_pcm16(pcm)?;

    let mut local_settings = settings.clone();
    if let Some(language) = language {
        if !matches!(language, "auto" | "zh" | "en" | "yue" | "ja" | "ko") {
            return Err(DictationError::new(400, "SenseVoice 不支持该语音语言"));
        }
        local_settings.language = language.to_string();
    }
    let wav = pcm16_mono_16khz_wav(pcm);
    let result = transcribe_local_recording_with_guard(
        &local_settings,
        Recording {
            audio: &wav,
            filename: "dictation.wav".to_string(),
            mime_type: "audio/wav".to_string(),
            language: String::new(),
        },
        stream_guard,
    )
    .await?;
    Ok(result["text"].as_str().unwrap_or_default().to_string())
}

pub async fn transcribe(
    settings: &DictationSettings,
    body: &[u8],
    content_type: &str,
) -> Result<Value, DictationError> {
    if !settings.enabled {
        return Err(DictationError::new(403, "语音输入未启用"));
    }
    if is_local_sensevoice(settings) {
        let recording = recording(body, content_type)?;
        return transcribe_local_recording(settings, recording).await;
    }
    let (endpoint, key) = configuration(settings)?;
    let recording = recording(body, content_type)?;
    transcribe_recording(settings, recording, endpoint, key).await
}

async fn transcribe_recording(
    settings: &DictationSettings,
    recording: Recording<'_>,
    endpoint: reqwest::Url,
    key: String,
) -> Result<Value, DictationError> {
    if is_local_sensevoice(settings) {
        return transcribe_local_recording(settings, recording).await;
    }
    let language = if settings.language.trim().is_empty() {
        recording.language.as_str()
    } else {
        settings.language.trim()
    };
    if language.len() > 32 || language.chars().any(char::is_control) {
        return Err(DictationError::new(400, "语音语言参数无效"));
    }
    let boundary = format!("codex-plus-dictation-{}", uuid::Uuid::new_v4());
    let mut multipart = Vec::with_capacity(recording.audio.len() + 1024);
    add_field(&mut multipart, &boundary, "model", settings.model.trim());
    add_field(&mut multipart, &boundary, "response_format", "json");
    if !language.is_empty() {
        add_field(&mut multipart, &boundary, "language", language);
    }
    let upload_mime = recording
        .mime_type
        .split(';')
        .next()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("audio/webm");
    multipart.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n", recording.filename, upload_mime).as_bytes());
    multipart.extend_from_slice(recording.audio);
    multipart.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(settings.timeout_seconds.clamp(1, 600)))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| DictationError::new(502, "无法创建语音服务连接"))?;
    let mut request = client
        .post(endpoint)
        .header(
            CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(multipart);
    if !key.is_empty() {
        request = request.header(AUTHORIZATION, format!("Bearer {key}"));
    }
    let mut response = request.send().await.map_err(|error| {
        DictationError::new(
            if error.is_timeout() { 504 } else { 502 },
            if error.is_timeout() {
                "语音转写超时，请重试或调整超时设置"
            } else {
                "无法连接语音转写服务"
            },
        )
    })?;
    if !response.status().is_success() {
        // 不回显上游响应体，避免服务商反射请求密钥、音频或 URL。
        return Err(DictationError::new(
            502,
            format!("语音转写服务返回 HTTP {}", response.status().as_u16()),
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        if error.is_timeout() {
            DictationError::new(504, "语音转写超时，请重试或调整超时设置")
        } else {
            DictationError::new(502, "语音转写响应读取失败")
        }
    })? {
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(DictationError::new(502, "语音转写响应过大"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let result: Value = serde_json::from_slice(&bytes)
        .map_err(|_| DictationError::new(502, "语音转写服务返回了无效 JSON"))?;
    let text = result
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| DictationError::new(502, "语音转写结果缺少 text"))?;
    Ok(json!({ "text": text }))
}

// 原生 renderer 的 connect-src 不允许 localhost；音频只经已有特权 bridge 传输。
// 注册表仅保存 UUID 和取消信号，不保存音频、token 或供应商凭据。
pub const MAX_AUDIO_BASE64_BYTES: usize = ((MAX_AUDIO_BODY_BYTES + 2) / 3) * 4;
const MAX_BRIDGE_REQUESTS: usize = 4;
const MAX_FINISHED_REQUESTS: usize = 128;
const FINISHED_REQUEST_TTL: Duration = Duration::from_secs(120);

struct FinishedRequest {
    expires_at: Instant,
    cancelled: bool,
}

#[derive(Default)]
struct BridgeRequests {
    active: HashMap<uuid::Uuid, watch::Sender<bool>>,
    finished: HashMap<uuid::Uuid, FinishedRequest>,
}

impl BridgeRequests {
    fn prune(&mut self, now: Instant) {
        self.finished.retain(|_, request| request.expires_at > now);
    }

    fn remember(&mut self, id: uuid::Uuid, cancelled: bool, now: Instant) {
        self.prune(now);
        if !self.finished.contains_key(&id) && self.finished.len() >= MAX_FINISHED_REQUESTS {
            if let Some(oldest) = self
                .finished
                .iter()
                .min_by_key(|(_, request)| request.expires_at)
                .map(|(id, _)| *id)
            {
                self.finished.remove(&oldest);
            }
        }
        self.finished.insert(
            id,
            FinishedRequest {
                expires_at: now + FINISHED_REQUEST_TTL,
                cancelled,
            },
        );
    }

    fn register(&mut self, id: uuid::Uuid) -> Result<watch::Receiver<bool>, DictationError> {
        self.prune(Instant::now());
        if let Some(request) = self.finished.get(&id) {
            return Err(if request.cancelled {
                cancelled_error()
            } else {
                DictationError::new(409, "语音请求已结束，请重新发起")
            });
        }
        if self.active.contains_key(&id) {
            return Err(DictationError::new(409, "语音请求正在处理，请勿重复提交"));
        }
        if self.active.len() >= MAX_BRIDGE_REQUESTS {
            return Err(DictationError::new(
                429,
                "正在处理的语音请求过多，请稍后重试",
            ));
        }
        let (sender, receiver) = watch::channel(false);
        self.active.insert(id, sender);
        Ok(receiver)
    }

    fn cancel(&mut self, id: uuid::Uuid) -> bool {
        self.prune(Instant::now());
        if let Some(sender) = self.active.get(&id) {
            sender.send_replace(true);
            return true;
        }
        if let Some(request) = self.finished.get(&id) {
            return request.cancelled;
        }
        // 取消可能先于转写注册到达。短期 tombstone 拒绝晚到请求，数量和时间都有界。
        self.remember(id, true, Instant::now());
        true
    }

    fn finish(&mut self, id: uuid::Uuid) -> bool {
        let cancelled = self.active.remove(&id).is_some_and(|sender| {
            let cancelled = *sender.borrow();
            cancelled
        });
        self.remember(id, cancelled, Instant::now());
        cancelled
    }
}

static BRIDGE_REQUESTS: LazyLock<Mutex<BridgeRequests>> =
    LazyLock::new(|| Mutex::new(BridgeRequests::default()));

struct BridgeRequestGuard {
    id: uuid::Uuid,
    cancel: watch::Receiver<bool>,
    finished: bool,
}

impl BridgeRequestGuard {
    fn register(id: uuid::Uuid) -> Result<Self, DictationError> {
        let cancel = BRIDGE_REQUESTS
            .lock()
            .map_err(|_| DictationError::new(503, "语音请求状态不可用，请重试"))?
            .register(id)?;
        Ok(Self {
            id,
            cancel,
            finished: false,
        })
    }

    fn finish(mut self, result: Result<Value, DictationError>) -> Result<Value, DictationError> {
        // 在同一把锁下决定完成/取消，取消先取得锁时不能交付晚到成功结果。
        let cancelled = BRIDGE_REQUESTS
            .lock()
            .map_err(|_| DictationError::new(503, "语音请求状态不可用，请重试"))?
            .finish(self.id);
        self.finished = true;
        if cancelled {
            Err(cancelled_error())
        } else {
            result
        }
    }
}

impl Drop for BridgeRequestGuard {
    fn drop(&mut self) {
        if !self.finished {
            if let Ok(mut requests) = BRIDGE_REQUESTS.lock() {
                requests.finish(self.id);
            }
        }
    }
}

fn cancelled_error() -> DictationError {
    DictationError::new(499, "语音转写已取消")
}

fn bridge_request_id(payload: &Value) -> Result<uuid::Uuid, DictationError> {
    if !valid_helper_token(payload.get("helperToken").and_then(Value::as_str)) {
        return Err(DictationError::new(
            403,
            "语音请求未授权，请从 Codex++ 重新发起",
        ));
    }
    let value = payload
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|value| value.len() == 36)
        .ok_or_else(|| DictationError::new(400, "语音请求 ID 无效"))?;
    uuid::Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(|| DictationError::new(400, "语音请求 ID 无效"))
}

fn bridge_audio(payload: &Value) -> Result<(Vec<u8>, String, String, String), DictationError> {
    let encoded = payload
        .get("audioBase64")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| DictationError::new(400, "语音上传缺少音频"))?;
    if encoded.len() > MAX_AUDIO_BASE64_BYTES {
        return Err(DictationError::new(413, "语音上传超过 25 MiB 限制"));
    }
    let mime = match payload.get("mimeType") {
        None => "audio/webm",
        Some(value) => value
            .as_str()
            .ok_or_else(|| DictationError::new(400, "语音音频格式无效"))?,
    };
    if mime.len() > 128 || !mime.is_ascii() || mime.chars().any(char::is_control) {
        return Err(DictationError::new(400, "语音音频格式无效"));
    }
    let mime = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let (mime, extension) = match mime.as_str() {
        "audio/webm" => ("audio/webm", "webm"),
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => ("audio/mp4", "m4a"),
        "audio/wav" | "audio/x-wav" => ("audio/wav", "wav"),
        "audio/mpeg" | "audio/mp3" => ("audio/mpeg", "mp3"),
        "audio/ogg" => ("audio/ogg", "ogg"),
        "audio/flac" => ("audio/flac", "flac"),
        _ => return Err(DictationError::new(400, "语音音频格式无效")),
    };
    if let Some(filename) = payload.get("filename") {
        let valid = filename.as_str().is_some_and(|filename| {
            !filename.is_empty()
                && filename.len() <= 128
                && filename
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        });
        if !valid {
            return Err(DictationError::new(400, "语音文件名无效"));
        }
    }
    let language = match payload.get("language") {
        None => "",
        Some(value) => value
            .as_str()
            .ok_or_else(|| DictationError::new(400, "语音语言参数无效"))?,
    }
    .trim();
    if language.len() > 32 || language.chars().any(char::is_control) {
        return Err(DictationError::new(400, "语音语言参数无效"));
    }
    let audio = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| DictationError::new(400, "语音音频编码无效"))?;
    if audio.is_empty() {
        return Err(DictationError::new(400, "语音上传缺少音频"));
    }
    if audio.len() > MAX_AUDIO_BODY_BYTES {
        return Err(DictationError::new(413, "语音上传超过 25 MiB 限制"));
    }
    // 文件名由规范化后的 MIME 生成，不把不可信元数据拼接进上游 multipart 头。
    Ok((
        audio,
        format!("dictation.{extension}"),
        mime.to_string(),
        language.to_string(),
    ))
}

pub async fn transcribe_bridge(
    settings: &DictationSettings,
    payload: &Value,
) -> Result<Value, DictationError> {
    let id = bridge_request_id(payload)?;
    let mut request = BridgeRequestGuard::register(id)?;
    let transcription = async {
        if !settings.enabled {
            return Err(DictationError::new(403, "语音输入未启用"));
        }
        if payload.get("serviceRevision").and_then(Value::as_str)
            != Some(service_revision(settings).as_str())
        {
            return Err(DictationError::new(409, "语音服务配置已变更，请确认后重录"));
        }
        let (audio, filename, mime_type, language) = bridge_audio(payload)?;
        let recording = Recording {
            audio: &audio,
            filename,
            mime_type,
            language,
        };
        if is_local_sensevoice(settings) {
            return transcribe_local_recording(settings, recording).await;
        }
        let (endpoint, key) = configuration(settings)?;
        transcribe_recording(settings, recording, endpoint, key).await
    };
    let result = tokio::select! {
        biased;
        _ = async {
            loop {
                if *request.cancel.borrow() { break; }
                if request.cancel.changed().await.is_err() { break; }
            }
        } => Err(cancelled_error()),
        result = transcription => result,
    };
    request.finish(result)
}

pub fn cancel_bridge(payload: &Value) -> Result<Value, DictationError> {
    let id = bridge_request_id(payload)?;
    let cancelled = BRIDGE_REQUESTS
        .lock()
        .map_err(|_| DictationError::new(503, "语音请求状态不可用，请重试"))?
        .cancel(id);
    Ok(json!({ "status": "ok", "cancelled": cancelled }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// 16 kHz 单声道 16 位 WAV 头，测试里只需头部合法 + 若干样本。
    fn test_wav(samples: &[i16]) -> Vec<u8> {
        let mut wav = vec![0u8; 44];
        wav[..4].copy_from_slice(b"RIFF");
        wav[4..8].copy_from_slice(&(36 + samples.len() as u32 * 2).to_le_bytes());
        wav[8..12].copy_from_slice(b"WAVE");
        wav[12..16].copy_from_slice(b"fmt ");
        wav[16..20].copy_from_slice(&16u32.to_le_bytes());
        wav[20..22].copy_from_slice(&1u16.to_le_bytes());
        wav[22..24].copy_from_slice(&1u16.to_le_bytes());
        wav[24..28].copy_from_slice(&16_000u32.to_le_bytes());
        wav[28..32].copy_from_slice(&32_000u32.to_le_bytes());
        wav[32..34].copy_from_slice(&2u16.to_le_bytes());
        wav[34..36].copy_from_slice(&16u16.to_le_bytes());
        wav[36..40].copy_from_slice(b"data");
        wav[40..44].copy_from_slice(&(samples.len() as u32 * 2).to_le_bytes());
        for sample in samples {
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        wav
    }

    #[test]
    fn local_wav_samples_convert_pcm_without_a_temporary_file() {
        let wav = test_wav(&[0, 16_384, -32_768, 32_767]);
        assert!(validate_local_wav(&wav).is_ok());
        let samples = local_wav_samples(&wav);
        assert_eq!(samples.len(), 4);
        assert_eq!(samples[0], 0.0);
        assert!((samples[1] - 0.5).abs() < 1e-6);
        assert_eq!(samples[2], -1.0);
        assert!(samples[3] > 0.999 && samples[3] <= 1.0);
    }

    #[test]
    fn local_stream_pcm_is_wrapped_as_sensevoice_wav() {
        let pcm = [0, 0, 0, 64];
        assert!(validate_local_pcm16(&pcm).is_ok());
        let wav = pcm16_mono_16khz_wav(&pcm);
        assert_eq!(wav.len(), PCM_WAV_HEADER_BYTES + pcm.len());
        assert_eq!(&wav[24..28], &16_000u32.to_le_bytes());
        assert!(validate_local_wav(&wav).is_ok());
        assert_eq!(local_wav_samples(&wav), vec![0.0, 0.5]);
    }

    #[tokio::test]
    async fn aborted_local_waiter_keeps_stream_and_recognizer_slots_until_decode_finishes() {
        let stream_slots = Arc::new(Semaphore::new(1));
        let recognizer_slots = Arc::new(Semaphore::new(1));
        let stream_guard = Arc::new(stream_slots.clone().try_acquire_owned().unwrap());
        let recognizer_guard = Arc::new(recognizer_slots.clone().try_acquire_owned().unwrap());
        let (reply, answer) = std::sync::mpsc::channel::<()>();
        let waiter =
            spawn_local_recognizer_waiter(answer, vec![stream_guard.clone(), recognizer_guard]);
        drop(waiter);
        drop(stream_guard);

        assert!(stream_slots.clone().try_acquire_owned().is_err());
        assert!(recognizer_slots.clone().try_acquire_owned().is_err());
        reply.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if let (Ok(stream), Ok(recognizer)) = (
                    stream_slots.clone().try_acquire_owned(),
                    recognizer_slots.clone().try_acquire_owned(),
                ) {
                    drop((stream, recognizer));
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn segmented_local_waiters_keep_the_session_slot_between_decodes() {
        let slots = Arc::new(Semaphore::new(1));
        let session = Arc::new(slots.clone().try_acquire_owned().unwrap());
        for _ in 0..2 {
            let (reply, answer) = std::sync::mpsc::channel();
            let waiter = spawn_local_recognizer_waiter(answer, vec![session.clone()]);
            reply.send(()).unwrap();
            waiter.await.unwrap().unwrap();
            assert!(slots.clone().try_acquire_owned().is_err());
        }
        drop(session);
        assert!(slots.try_acquire_owned().is_ok());
    }

    #[tokio::test]
    async fn local_stream_never_falls_back_to_api_provider() {
        let settings = DictationSettings {
            enabled: true,
            base_url: "https://example.invalid/v1".to_string(),
            api_key: "not-a-real-key".to_string(),
            ..Default::default()
        };
        let error = transcribe_local_pcm16(&settings, &[0, 0], None)
            .await
            .unwrap_err();
        assert_eq!(error.status, 403);
        assert!(error.message.contains("本地 SenseVoice"));
    }

    #[tokio::test]
    async fn local_stream_rejects_misaligned_pcm_before_recognition() {
        assert_eq!(validate_local_pcm16(&[]).unwrap_err().status, 400);
        assert_eq!(validate_local_pcm16(&[0]).unwrap_err().status, 400);
        let oversized = vec![0; MAX_AUDIO_BODY_BYTES - PCM_WAV_HEADER_BYTES + 2];
        assert_eq!(validate_local_pcm16(&oversized).unwrap_err().status, 413);
    }

    #[test]
    fn local_asset_signature_changes_when_the_model_changes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("model.int8.onnx");
        assert_eq!(
            local_asset_signature(&path),
            None,
            "文件不存在时不能给出指纹"
        );
        std::fs::write(&path, b"first").unwrap();
        let first = local_asset_signature(&path).unwrap();
        assert_eq!(first.0, 5);
        std::fs::write(&path, b"second-longer").unwrap();
        assert_ne!(
            first,
            local_asset_signature(&path).unwrap(),
            "模型被换掉后必须让缓存失效，否则会一直用旧模型识别"
        );
    }

    #[test]
    fn dictation_missing_or_corrupt_local_assets_require_manual_download() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("missing");
        let error = verified_local_assets(&root).unwrap_err();
        assert!(error.message.contains("手动下载"));
        assert!(!root.exists(), "检查与转写不应创建模型目录");
        std::fs::create_dir(&root).unwrap();
        let path = root.join("model.int8.onnx");
        std::fs::write(&path, b"corrupt").unwrap();
        assert!(verified_local_assets(&root).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"corrupt");
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn dictation_manual_download_verifies_asset_and_reuses_cache() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/model"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"abc".to_vec()))
            .expect(1)
            .mount(&server)
            .await;
        let asset = LocalAsset {
            name: "model.onnx",
            url: Box::leak(format!("{}/model", server.uri()).into_boxed_str()),
            bytes: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        let temp = tempfile::tempdir().unwrap();
        let client = reqwest::Client::new();
        let downloaded = download_local_asset(&client, &asset, 0, temp.path())
            .await
            .unwrap();
        assert!(local_asset_verified(&downloaded, &asset));
        assert_eq!(
            download_local_asset(&client, &asset, 0, temp.path())
                .await
                .unwrap(),
            downloaded
        );
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn dictation_manual_download_rejects_corruption_before_publishing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/model"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"bad".to_vec()))
            .mount(&server)
            .await;
        let asset = LocalAsset {
            name: "model.onnx",
            url: Box::leak(format!("{}/model", server.uri()).into_boxed_str()),
            bytes: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        let temp = tempfile::tempdir().unwrap();
        let error = download_local_asset(&reqwest::Client::new(), &asset, 0, temp.path())
            .await
            .unwrap_err();
        assert!(error.message.contains("完整性校验失败"));
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn dictation_local_bridge_bypasses_api_configuration_without_downloading() {
        let settings = DictationSettings {
            enabled: true,
            provider: DictationProvider::SenseVoice,
            base_url: "local://sensevoice".to_string(),
            ..Default::default()
        };
        let error = transcribe_bridge(
            &settings,
            &bridge_payload(&settings, b"invalid-wave", "audio/wav"),
        )
        .await
        .unwrap_err();
        assert_eq!(error.status, 400);
        assert!(error.message.contains("WAV"));

        // 旧版本可能只保存了 local:// 标记，provider 仍为 API；它也必须绕过
        // HTTP(S) endpoint 校验并进入本地音频解析路径。
        let legacy = DictationSettings {
            enabled: true,
            provider: DictationProvider::Api,
            base_url: "local://sensevoice".to_string(),
            ..Default::default()
        };
        let error = transcribe_bridge(
            &legacy,
            &bridge_payload(&legacy, b"invalid-wave", "audio/wav"),
        )
        .await
        .unwrap_err();
        assert_eq!(error.status, 400);
        assert!(error.message.contains("WAV"));
    }

    fn upload(audio: &[u8], language: &str) -> (Vec<u8>, String) {
        let boundary = "codex-dictation-test";
        let mut body = Vec::new();
        if !language.is_empty() {
            add_field(&mut body, boundary, "language", language);
        }
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"test.wav\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes());
        body.extend_from_slice(audio);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        (body, format!("multipart/form-data; boundary={boundary}"))
    }

    fn configured(server: &MockServer) -> DictationSettings {
        DictationSettings {
            enabled: true,
            base_url: format!("{}/v1", server.uri()),
            api_key: "fake-asr-key".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn dictation_defaults_are_opt_in_and_partial_settings_preserve_key() {
        let settings: crate::settings::BackendSettings = serde_json::from_value(json!({})).unwrap();
        assert!(!settings.dictation.enabled);
        assert_eq!(settings.dictation.model, "whisper-large-v3-turbo");
        assert_eq!(settings.dictation.timeout_seconds, 120);
        let temp = tempfile::tempdir().unwrap();
        let store = crate::settings::SettingsStore::new(temp.path().join("settings.json"));
        store
            .update(json!({ "dictation": { "apiKey": "fake-asr-key", "enabled": true } }))
            .unwrap();
        store
            .update(json!({ "dictation": { "model": "whisper-large-v3", "timeoutSeconds": 700 } }))
            .unwrap();
        let saved = store.load().unwrap();
        assert!(saved.dictation.enabled);
        assert_eq!(saved.dictation.api_key, "fake-asr-key");
        assert_eq!(saved.dictation.model, "whisper-large-v3");
        assert_eq!(saved.dictation.timeout_seconds, 600);
        store
            .update(json!({ "dictation": { "apiKey": "" } }))
            .unwrap();
        assert!(store.load().unwrap().dictation.api_key.is_empty());
    }

    #[test]
    fn dictation_status_and_configuration_never_expose_secrets() {
        let mut settings = DictationSettings {
            api_key: "fake-asr-key".to_string(),
            ..Default::default()
        };
        let status = public_status(&settings);
        assert_eq!(status["configured"], true);
        assert!(!status.to_string().contains("fake-asr-key"));
        assert!(status.get("helperToken").is_none());
        settings.base_url = "https://fake-user:fake-password@api.example/v1".to_string();
        assert!(
            !public_status(&settings)
                .to_string()
                .contains("fake-password")
        );
        settings.base_url = DictationSettings::default().base_url;
        settings.api_key.clear();
        assert_eq!(public_status(&settings)["configured"], false);
        settings.api_key_env = format!(
            "CODEX_PLUS_DICTATION_MISSING_{}",
            uuid::Uuid::new_v4().simple()
        );
        assert!(configuration(&settings).is_err());
        settings.api_key = "fake-direct-key".to_string();
        assert_eq!(configuration(&settings).unwrap().1, "fake-direct-key");
        assert!(!valid_helper_token(None));
        assert!(!valid_helper_token(Some("untrusted")));
        assert!(valid_helper_token(Some(helper_token())));
    }

    #[test]
    fn sensevoice_status_is_local_and_does_not_require_api_key() {
        let settings = DictationSettings {
            enabled: true,
            provider: DictationProvider::SenseVoice,
            api_key: "must-not-be-used".to_string(),
            ..Default::default()
        };
        let status = public_status(&settings);
        assert_eq!(status["provider"], "sensevoice");
        assert_eq!(status["configured"], status["modelReady"]);
        assert!(!status.to_string().contains("must-not-be-used"));
    }

    #[test]
    fn legacy_sensevoice_url_is_treated_as_local_provider() {
        let settings = DictationSettings {
            enabled: true,
            base_url: "LOCAL://SENSEVOICE/".to_string(),
            ..Default::default()
        };
        let status = public_status(&settings);
        assert_eq!(status["provider"], "sensevoice");
        assert!(status.get("error").is_none());
    }

    #[test]
    fn legacy_sensevoice_marker_status_is_local() {
        let settings = DictationSettings {
            enabled: true,
            provider: DictationProvider::Api,
            base_url: "local://sensevoice".to_string(),
            ..Default::default()
        };
        let status = public_status(&settings);
        assert_eq!(status["provider"], "sensevoice");
        assert_eq!(status["configured"], status["modelReady"]);
    }

    #[test]
    fn dictation_upload_rejects_missing_duplicate_files_and_size_overflow() {
        assert!(recording(b"{}", "application/json").is_err());
        let (mut body, content_type) = upload(b"binary", "");
        body.truncate(body.len() - b"--codex-dictation-test--\r\n".len());
        body.extend_from_slice(&upload(b"second", "").0);
        assert!(recording(&body, &content_type).is_err());
        let oversized = vec![0; MAX_AUDIO_BODY_BYTES + 1];
        assert_eq!(
            recording(&oversized, &content_type).err().unwrap().status,
            413
        );
    }

    #[test]
    fn dictation_upload_preserves_incomplete_boundary_prefixes() {
        let audio = b"\x00\x80\xff\r\n--codex-dictation-testX\r\nbinary\r\n--codex-dictation-test--X\r\ntail";
        let (body, content_type) = upload(audio, "zh");
        let parsed = recording(&body, &content_type).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(parsed.audio, audio);
        assert_eq!(parsed.language, "zh");
    }

    #[tokio::test]
    async fn dictation_transcribe_forwards_binary_and_independent_asr_fields() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("Authorization", "Bearer fake-asr-key"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "text": "你好 world", "private": "omit" })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let audio = b"\x00\x80\xffA\r\n--codex-dictation-testX\r\nmore";
        let (body, content_type) = upload(audio, "zh");
        let result = transcribe(&configured(&server), &body, &content_type)
            .await
            .unwrap();
        assert_eq!(result, json!({ "text": "你好 world" }));
        let requests = server.received_requests().await.unwrap();
        let request = &requests[0];
        assert!(find_bytes(&request.body, audio).is_some());
        let text = String::from_utf8_lossy(&request.body);
        assert!(text.contains("name=\"model\"\r\n\r\nwhisper-large-v3-turbo"));
        assert!(text.contains("name=\"response_format\"\r\n\r\njson"));
        assert!(text.contains("name=\"language\"\r\n\r\nzh"));
    }

    #[tokio::test]
    async fn dictation_disabled_rejects_without_upstream_and_local_can_omit_key() {
        let server = MockServer::start().await;
        let mut settings = configured(&server);
        settings.enabled = false;
        let (body, content_type) = upload(b"audio", "");
        assert_eq!(
            transcribe(&settings, &body, &content_type)
                .await
                .unwrap_err()
                .status,
            403
        );
        assert!(server.received_requests().await.unwrap().is_empty());
        settings.enabled = true;
        settings.api_key.clear();
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "text": "local" })))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            transcribe(&settings, &body, &content_type).await.unwrap()["text"],
            "local"
        );
        assert!(
            !server.received_requests().await.unwrap()[0]
                .headers
                .contains_key("authorization")
        );
    }

    #[tokio::test]
    async fn dictation_upstream_error_timeout_and_bad_response_are_sanitized() {
        let server = MockServer::start().await;
        let (body, content_type) = upload(b"audio", "");
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401).set_body_string("fake-asr-key reflected"))
            .mount(&server)
            .await;
        let error = transcribe(&configured(&server), &body, &content_type)
            .await
            .unwrap_err();
        assert!(error.message.contains("401"));
        assert!(!error.message.contains("fake-asr-key"));
        server.reset().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "wrong": "result" })))
            .mount(&server)
            .await;
        assert!(
            transcribe(&configured(&server), &body, &content_type)
                .await
                .unwrap_err()
                .message
                .contains("text")
        );
        server.reset().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
            .mount(&server)
            .await;
        let mut settings = configured(&server);
        settings.timeout_seconds = 1;
        assert_eq!(
            transcribe(&settings, &body, &content_type)
                .await
                .unwrap_err()
                .status,
            504
        );
    }

    #[tokio::test]
    async fn dictation_response_body_timeout_returns_gateway_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 8192];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            // 立即返回响应头和首字节，超时必须发生在后续 response.chunk()。
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{").await.unwrap();
            tokio::time::sleep(Duration::from_secs(2)).await;
            let _ = stream.write_all(b"\"text\":\"ok\"}").await;
        });
        let settings = DictationSettings {
            enabled: true,
            base_url: format!("http://{addr}/v1"),
            timeout_seconds: 1,
            ..Default::default()
        };
        let (body, content_type) = upload(b"audio", "");
        let error = transcribe(&settings, &body, &content_type)
            .await
            .unwrap_err();
        assert_eq!(error.status, 504);
        assert!(error.message.contains("超时"));
        server.abort();
    }

    fn bridge_payload(settings: &DictationSettings, audio: &[u8], mime: &str) -> Value {
        json!({
            "requestId": uuid::Uuid::new_v4().to_string(),
            "helperToken": helper_token(),
            "serviceRevision": service_revision(settings),
            "audioBase64": base64::engine::general_purpose::STANDARD.encode(audio),
            "mimeType": mime,
            "filename": "untrusted.wav",
            "language": "zh"
        })
    }

    #[test]
    fn dictation_bridge_input_bounds_and_metadata_are_checked() {
        for payload in [
            json!({}),
            json!({ "audioBase64": "not-base64!" }),
            json!({ "audioBase64": "" }),
        ] {
            assert_eq!(bridge_audio(&payload).err().unwrap().status, 400);
        }
        let mut payload = bridge_payload(
            &DictationSettings::default(),
            b"binary",
            "audio/webm;codecs=opus",
        );
        let (audio, filename, mime, language) = bridge_audio(&payload).unwrap();
        assert_eq!(audio, b"binary");
        assert_eq!(filename, "dictation.webm");
        assert_eq!(mime, "audio/webm");
        assert_eq!(language, "zh");
        for mime in ["text/html", "audio/webm\r\nAuthorization: fake-key", ""] {
            payload["mimeType"] = json!(mime);
            assert_eq!(bridge_audio(&payload).err().unwrap().status, 400);
        }
        payload["mimeType"] = json!("audio/wav");
        payload["filename"] = json!("../secret.wav");
        assert_eq!(bridge_audio(&payload).err().unwrap().status, 400);
        payload["filename"] = json!("safe.wav");
        payload["language"] = json!("zh\r\nsecret");
        assert_eq!(bridge_audio(&payload).err().unwrap().status, 400);
        payload["language"] = json!("");
        payload["audioBase64"] = json!("A".repeat(MAX_AUDIO_BASE64_BYTES + 4));
        assert_eq!(bridge_audio(&payload).err().unwrap().status, 413);
        payload["audioBase64"] = json!(
            base64::engine::general_purpose::STANDARD.encode(vec![0u8; MAX_AUDIO_BODY_BYTES + 1])
        );
        assert_eq!(bridge_audio(&payload).err().unwrap().status, 413);
    }

    #[test]
    fn dictation_bridge_request_registry_is_bounded_and_expires() {
        let mut requests = BridgeRequests::default();
        let mut receivers = Vec::new();
        for _ in 0..MAX_BRIDGE_REQUESTS {
            receivers.push(requests.register(uuid::Uuid::new_v4()).unwrap());
        }
        assert_eq!(
            requests
                .register(uuid::Uuid::new_v4())
                .err()
                .unwrap()
                .status,
            429
        );
        let now = Instant::now();
        for _ in 0..MAX_FINISHED_REQUESTS + 20 {
            requests.remember(uuid::Uuid::new_v4(), true, now);
        }
        assert_eq!(requests.finished.len(), MAX_FINISHED_REQUESTS);
        requests.prune(now + FINISHED_REQUEST_TTL + Duration::from_secs(1));
        assert!(requests.finished.is_empty());
        assert_eq!(requests.active.len(), MAX_BRIDGE_REQUESTS);
    }

    #[tokio::test]
    async fn dictation_bridge_binds_audio_to_the_service_at_recording_start() {
        let server = MockServer::start().await;
        let current = configured(&server);
        assert!(public_status(&current).get("serviceRevision").is_none());
        for previous in [
            DictationSettings {
                provider: DictationProvider::SenseVoice,
                ..current.clone()
            },
            DictationSettings {
                base_url: format!("{}/old", server.uri()),
                ..current.clone()
            },
            DictationSettings {
                api_key: "fixture-previous".into(),
                ..current.clone()
            },
            DictationSettings {
                model: "previous".into(),
                ..current.clone()
            },
        ] {
            let payload = bridge_payload(&previous, &test_wav(&[1, 2]), "audio/wav");
            let error = transcribe_bridge(&current, &payload).await.unwrap_err();
            assert_eq!(error.status, 409);
            assert!(error.message.contains("重录"));
        }
        let mut missing = bridge_payload(&current, b"fixture", "audio/webm");
        missing.as_object_mut().unwrap().remove("serviceRevision");
        assert_eq!(
            transcribe_bridge(&current, &missing)
                .await
                .unwrap_err()
                .status,
            409
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn dictation_bridge_preserves_binary_and_sanitizes_upstream_fields() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header("Authorization", "Bearer fake-asr-key"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({ "text": "bridge transcript", "private": "fake-asr-key" }),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
        let audio = b"\x00\x80\xffA\r\n--binary-boundaryX\r\nmore";
        let payload = bridge_payload(&configured(&server), audio, "audio/wav");
        let result = transcribe_bridge(&configured(&server), &payload)
            .await
            .unwrap();
        assert_eq!(result, json!({ "text": "bridge transcript" }));
        let requests = server.received_requests().await.unwrap();
        assert!(find_bytes(&requests[0].body, audio).is_some());
        let body = String::from_utf8_lossy(&requests[0].body);
        assert!(body.contains("name=\"model\"\r\n\r\nwhisper-large-v3-turbo"));
        assert!(body.contains("name=\"language\"\r\n\r\nzh"));
        assert!(body.contains("filename=\"dictation.wav\""));
        assert_eq!(cancel_bridge(&payload).unwrap()["cancelled"], false);
        assert_eq!(
            transcribe_bridge(&configured(&server), &payload)
                .await
                .unwrap_err()
                .status,
            409
        );
    }

    #[tokio::test]
    async fn dictation_bridge_cancel_before_registration_rejects_late_audio() {
        let server = MockServer::start().await;
        let payload = bridge_payload(&configured(&server), b"late secret audio", "audio/wav");
        assert_eq!(cancel_bridge(&payload).unwrap()["cancelled"], true);
        assert_eq!(cancel_bridge(&payload).unwrap()["cancelled"], true);
        let error = transcribe_bridge(&configured(&server), &payload)
            .await
            .unwrap_err();
        assert_eq!(error.status, 499);
        assert!(server.received_requests().await.unwrap().is_empty());
        assert!(!error.message.contains("secret"));
    }

    #[tokio::test]
    async fn dictation_bridge_cancel_drops_delayed_upstream_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (started_sender, started_receiver) = tokio::sync::oneshot::channel();
        let (server_cancel_sender, server_cancel_receiver) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 4096];
            let header_end = loop {
                if let Some(end) = find_bytes(&bytes, b"\r\n\r\n") {
                    break end;
                }
                let count = stream.read(&mut buffer).await.unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&buffer[..count]);
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]);
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            while bytes.len() < header_end + 4 + length {
                let count = stream.read(&mut buffer).await.unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&buffer[..count]);
            }
            started_sender.send(()).unwrap();
            // 等主线程确认取消后再关闭连接；断言业务结果，不依赖 TCP FIN 的投递时机。
            let _ = server_cancel_receiver.await;
            let _ = stream.shutdown().await;
        });
        let settings = DictationSettings {
            enabled: true,
            base_url: format!("http://{addr}/v1"),
            timeout_seconds: 30,
            ..Default::default()
        };
        let payload = bridge_payload(&settings, b"delayed-audio", "audio/wav");
        let request_payload = payload.clone();
        let job = tokio::spawn(async move { transcribe_bridge(&settings, &request_payload).await });
        tokio::time::timeout(Duration::from_secs(3), started_receiver)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cancel_bridge(&payload).unwrap()["cancelled"], true);
        let _ = server_cancel_sender.send(());
        let error = tokio::time::timeout(Duration::from_secs(1), job)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.status, 499);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn dictation_bridge_errors_do_not_echo_credentials_or_audio() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_string("fake-asr-key secret-audio helper-token"),
            )
            .mount(&server)
            .await;
        let payload = bridge_payload(&configured(&server), b"secret-audio", "audio/wav");
        let error = transcribe_bridge(&configured(&server), &payload)
            .await
            .unwrap_err();
        assert_eq!(error.status, 502);
        assert!(error.message.contains("401"));
        for secret in [
            "fake-asr-key",
            "secret-audio",
            helper_token(),
            payload["audioBase64"].as_str().unwrap(),
        ] {
            assert!(!error.message.contains(secret));
        }
        let mut invalid = bridge_payload(&configured(&server), b"secret-audio", "audio/wav");
        invalid["helperToken"] = json!("fake-invalid-token");
        assert_eq!(
            transcribe_bridge(&configured(&server), &invalid)
                .await
                .unwrap_err()
                .status,
            403
        );
        assert_eq!(cancel_bridge(&invalid).unwrap_err().status, 403);
        invalid["helperToken"] = json!(helper_token());
        invalid["requestId"] = json!("not-a-uuid");
        assert_eq!(
            transcribe_bridge(&configured(&server), &invalid)
                .await
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(cancel_bridge(&invalid).unwrap_err().status, 400);
    }

    #[test]
    fn decode_local_audio_resamples_48khz_stereo_wav_to_16khz_mono() {
        // 构造 0.1 秒（4800 帧）48kHz 立体声 16-bit PCM WAV（1 kHz 正弦波），验证解封装 + 混音 + 重采样。
        let frames = 4800usize;
        let data_bytes = (frames * 2 * 2) as u32;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let s = ((2.0 * std::f32::consts::PI * 1000.0 * i as f32 / 48_000.0).sin() * 16_000.0)
                as i16;
            wav.extend_from_slice(&s.to_le_bytes());
            wav.extend_from_slice(&s.to_le_bytes());
        }
        let mono16k = decode_local_audio_to_16k_mono(&wav, "clip.wav", "audio/wav").unwrap();
        // 0.1 秒 @ 16 kHz = 1600 样本（允许 ±4 样本边界误差）。
        assert!((1596..=1604).contains(&mono16k.len()), "len={}", mono16k.len());
        let peak = mono16k.iter().copied().map(f32::abs).fold(0.0f32, f32::max);
        assert!(peak > 0.35 && peak < 0.65, "peak={peak}");
    }

    #[test]
    fn decode_local_audio_decodes_ogg_opus_and_resamples_to_16khz() {
        // 构造最小合规 Ogg Opus 字节流（OpusHead + OpusTags + 3 帧 20 ms 48 kHz 立体声 Opus 静音帧），
        // 验证 symphonia + symphonia-opus 纯 Rust 解码链路无外部依赖即可工作。
        fn ogg_crc(data: &[u8]) -> u32 {
            let mut crc = 0u32;
            for &byte in data {
                crc ^= (byte as u32) << 24;
                for _ in 0..8 {
                    crc = if crc & 0x8000_0000 != 0 {
                        (crc << 1) ^ 0x04c1_1db7
                    } else {
                        crc << 1
                    };
                }
            }
            crc
        }
        fn ogg_page(header_type: u8, granule: u64, seq: u32, packets: &[&[u8]]) -> Vec<u8> {
            let mut segs = Vec::new();
            let mut payload = Vec::new();
            for pkt in packets {
                assert!(pkt.len() < 255);
                segs.push(pkt.len() as u8);
                payload.extend_from_slice(pkt);
            }
            let mut page = Vec::with_capacity(27 + segs.len() + payload.len());
            page.extend_from_slice(b"OggS");
            page.push(0); // version
            page.push(header_type);
            page.extend_from_slice(&granule.to_le_bytes());
            page.extend_from_slice(&1u32.to_le_bytes()); // serial
            page.extend_from_slice(&seq.to_le_bytes());
            page.extend_from_slice(&0u32.to_le_bytes()); // crc placeholder
            page.push(segs.len() as u8);
            page.extend_from_slice(&segs);
            page.extend_from_slice(&payload);
            let crc = ogg_crc(&page);
            page[22..26].copy_from_slice(&crc.to_le_bytes());
            page
        }
        let opus_head: [u8; 19] = [
            b'O', b'p', b'u', b's', b'H', b'e', b'a', b'd', 1, 2, 0x00, 0x00, 0x80, 0xBB, 0x00,
            0x00, 0x00, 0x00, 0,
        ];
        let mut opus_tags = Vec::from(&b"OpusTags"[..]);
        opus_tags.extend_from_slice(&4u32.to_le_bytes());
        opus_tags.extend_from_slice(b"test");
        opus_tags.extend_from_slice(&0u32.to_le_bytes());
        // RFC 6716: TOC=0xFC (CELT FB stereo 20 ms), 静音帧
        let frame: [u8; 3] = [0xFC, 0xFF, 0xFE];

        let mut ogg = Vec::new();
        ogg.extend_from_slice(&ogg_page(0x02, 0, 0, &[&opus_head]));
        ogg.extend_from_slice(&ogg_page(0x00, 0, 1, &[&opus_tags]));
        ogg.extend_from_slice(&ogg_page(0x04, 960 * 3, 2, &[&frame, &frame, &frame]));

        let mono16k =
            decode_local_audio_to_16k_mono(&ogg, "codex.ogg", "audio/ogg;codecs=opus").unwrap();
        // 3 帧 × 20 ms = 60 ms @ 16 kHz = 960 样本
        assert!((940..=980).contains(&mono16k.len()), "len={}", mono16k.len());
    }

    #[test]
    fn sensevoice_language_maps_locale_tags() {
        assert_eq!(normalize_sensevoice_language("", "zh-CN").unwrap(), "zh");
        assert_eq!(normalize_sensevoice_language("", "en_US").unwrap(), "en");
        assert_eq!(normalize_sensevoice_language("", "fr-FR").unwrap(), "auto");
        assert_eq!(normalize_sensevoice_language("ja", "zh-CN").unwrap(), "ja");
        assert!(normalize_sensevoice_language("fr", "").is_err());
    }
}

#[cfg(test)]
mod enhancement_switch_tests {
    use super::*;

    #[tokio::test]
    async fn dictation_enhancement_switch_disables_runtime_and_preserves_saved_configuration() {
        let mut settings = BackendSettings::default();
        settings.enhancements_enabled = false;
        settings.dictation.enabled = true;
        settings.dictation.api_key = "fake-independent-asr-key".to_string();
        let effective = effective_settings(&settings);
        assert!(!effective.enabled);
        assert_eq!(public_status(&effective)["enabled"], false);
        let error = transcribe(&effective, b"", "").await.unwrap_err();
        assert_eq!(error.status, 403);
        assert!(settings.dictation.enabled);
        assert_eq!(settings.dictation.api_key, "fake-independent-asr-key");
        settings.enhancements_enabled = true;
        assert!(effective_settings(&settings).enabled);
    }
}
