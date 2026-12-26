//! WebDAV / S3 端到端加密云同步。
//!
//! 本地配置先打包为 [`bundle::CloudSyncBundle`]，再用用户口令经 PBKDF2-HMAC-SHA256 + gzip +
//! AES-256-GCM 封装为 [`crypto::EncryptedEnvelope`] 后上传到用户自备的 WebDAV 或 S3 存储。

pub mod bundle;
pub mod config;
pub mod crypto;
mod resources;
pub mod s3;
pub mod webdav;

use std::path::Path;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

pub use resources::{checked_resource, resource_label, skill_candidates, stage_resource_preview_at};
use resources::{incoming_resources, resources_from_links};

pub use bundle::{
    ApplyBundleReport, BUNDLE_SCHEMA_VERSION, CloudSyncBundle, CloudSyncPreview,
    MACHINE_LOCAL_SETTINGS_KEYS, apply_bundle_at, collect_bundle_at, preview_from_bundle,
};
pub use config::{
    CloudSyncBackendKind, CloudSyncConfig, CloudSyncScope, DEFAULT_S3_OBJECT_NAME,
    DEFAULT_S3_PREFIX, DEFAULT_S3_REGION, DEFAULT_WEBDAV_REMOTE_PATH, S3Config, SECRET_MASK,
    WebDavConfig, config_path_in, default_config_path, load_config, load_config_at, save_config,
    save_config_at, save_config_from_ui,
};
pub use crypto::{
    DEFAULT_PBKDF2_ITERATIONS, ENVELOPE_VERSION, EncryptedEnvelope, decrypt_bytes, encrypt_bytes,
    encrypt_bytes_with_iterations, pbkdf2_hmac_sha256, sha256_hex,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudSyncTestResult {
    pub ok: bool,
    pub backend: CloudSyncBackendKind,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudSyncPushResult {
    pub backend: CloudSyncBackendKind,
    pub pushed_at_ms: u64,
    pub remote_sha256: String,
    pub bytes_uploaded: usize,
    pub preview: CloudSyncPreview,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudSyncPullResult {
    pub backend: CloudSyncBackendKind,
    pub pulled_at_ms: u64,
    pub remote_sha256: String,
    pub backup_dir: String,
    pub restored_items: Vec<String>,
    pub preview: CloudSyncPreview,
    pub resources: Vec<SyncResource>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncResource {
    pub label: String,
    pub link: String,
}

/// 测试当前选定云同步后端的连接与权限。
pub async fn test_connection(config: &CloudSyncConfig) -> anyhow::Result<CloudSyncTestResult> {
    let message = match config.backend {
        CloudSyncBackendKind::WebDav => webdav::test_connection(&config.webdav).await?,
        CloudSyncBackendKind::S3 => s3::test_connection(&config.s3).await?,
    };
    Ok(CloudSyncTestResult {
        ok: true,
        backend: config.backend,
        message,
    })
}

const MAX_ENVELOPE_BYTES: u64 = 64 * 1024 * 1024;

fn check_envelope_size(bytes: u64) -> anyhow::Result<()> {
    anyhow::ensure!(bytes <= MAX_ENVELOPE_BYTES, "云端同步文件超过 64 MiB 上限");
    Ok(())
}

struct RemoteSnapshot {
    bytes: Vec<u8>,
    strong_etag: Option<String>,
}

// 摘要和强 ETag 必须来自同一次 GET。弱标签、多个标签、通配符都不能作为替换条件。
impl RemoteSnapshot {
    async fn read(mut response: reqwest::Response) -> anyhow::Result<Self> {
        use reqwest::header::ETAG;
        anyhow::ensure!(response.status() == reqwest::StatusCode::OK, "云端未返回完整快照");
        let mut tags = response.headers().get_all(ETAG).iter();
        let strong_etag = tags.next().and_then(|value| {
            let tag = value.to_str().ok()?;
            let opaque = tag.strip_prefix('"')?.strip_suffix('"')?;
            (tags.next().is_none()
                && !opaque.is_empty()
                && opaque.bytes().all(|b| b.is_ascii_graphic() && b != b'"'))
                .then(|| tag.to_owned())
        });
        let mut bytes = Vec::new();
        check_envelope_size(response.content_length().unwrap_or(0))?;
        while let Some(chunk) = response.chunk().await.context("读取云端快照失败")? {
            check_envelope_size(bytes.len().saturating_add(chunk.len()) as u64)?;
            bytes.extend_from_slice(&chunk);
        }
        Ok(Self { bytes, strong_etag })
    }
}

enum PutCondition {
    Create,
    Replace(String),
}

impl PutCondition {
    fn header(&self) -> (&'static str, &str) {
        match self {
            Self::Create => ("if-none-match", "*"),
            Self::Replace(etag) => ("if-match", etag),
        }
    }

    fn check_response(status: reqwest::StatusCode) -> anyhow::Result<()> {
        match status.as_u16() {
            409 | 412 => bail!(
                "云端快照在上传前已变更（HTTP {status}），请重新预览并确认拉取后再上传。"
            ),
            400 | 405 | 428 | 501 => bail!(
                "云端未接受条件上传（HTTP {status}），为避免覆盖其他设备的快照，已停止上传。"
            ),
            _ => Ok(()),
        }
    }
}

async fn download_remote(config: &CloudSyncConfig) -> anyhow::Result<Option<RemoteSnapshot>> {
    match config.backend {
        CloudSyncBackendKind::WebDav => webdav::get_snapshot(&config.webdav).await,
        CloudSyncBackendKind::S3 => s3::get_snapshot(&config.s3).await,
    }
}

async fn upload_remote_bytes(
    config: &CloudSyncConfig,
    bytes: &[u8],
    local: &CloudSyncBundle,
    passphrase: &str,
) -> anyhow::Result<()> {
    let condition = match download_remote(config).await? {
        None => PutCondition::Create,
        Some(snapshot) => {
            let digest = sha256_hex(&snapshot.bytes);
            if config.last_remote_sha256.as_deref() != Some(&digest) {
                bail!("云端已有本机尚未确认的快照，已停止上传。请先预览并确认拉取，或改用新的远端路径。")
            }
            let etag = snapshot.strong_etag.context(
                "云端没有提供唯一的强 ETag，无法安全覆盖快照，请改用新的远端路径。",
            )?;
            // 从未配置的可选项可以缺省，但不能用缺失的本机文件覆盖已经备份的同一项。
            if !local.missing_selected(&config.scope, None).is_empty() {
                let previous = decode_bundle(&snapshot.bytes, passphrase)
                    .context("无法核对缺少的本机项目，已停止覆盖云端快照")?;
                let missing = local.missing_selected(&config.scope, Some(&previous));
                if !missing.is_empty() {
                    bail!("本机缺少已选的同步文件：{}。为保留云端备份，已停止上传。", missing.join("、"));
                }
            }
            PutCondition::Replace(etag)
        }
    };
    match config.backend {
        CloudSyncBackendKind::WebDav => webdav::put_bytes(&config.webdav, bytes, &condition).await,
        CloudSyncBackendKind::S3 => s3::put_bytes(&config.s3, bytes, &condition).await,
    }
}

/// 采集本地配置并加密推送到云端（使用默认 PBKDF2 迭代次数）。
pub async fn push_at(
    state_dir: &Path,
    settings_path: &Path,
    config: &mut CloudSyncConfig,
    passphrase: &str,
) -> anyhow::Result<CloudSyncPushResult> {
    push_at_with_iterations(
        state_dir,
        settings_path,
        config,
        passphrase,
        DEFAULT_PBKDF2_ITERATIONS,
        &[],
    )
    .await
}

/// 采集本地配置并按指定 PBKDF2 迭代次数加密推送到云端。
pub async fn push_at_with_iterations(
    state_dir: &Path,
    settings_path: &Path,
    config: &mut CloudSyncConfig,
    passphrase: &str,
    iterations: u32,
    resource_links: &[String],
) -> anyhow::Result<CloudSyncPushResult> {
    let resources = resources_from_links(resource_links)?;
    let record = config::SyncRecord::begin(state_dir)?;
    let mut next = config.clone();
    next.ensure_device_identity();

    let mut collected = collect_bundle_at(
        state_dir,
        settings_path,
        &next.device_id,
        &next.device_name,
        &config.scope,
    )?;
    collected.resource_links = resources.into_iter().map(|item| item.link).collect();
    // 只有设备专属字段的旧设置经过过滤会得到空对象，不能覆盖远端可用的配置。
    collected.settings = collected.settings.filter(|value| {
        value.as_object().is_some_and(|settings| !settings.is_empty())
    });
    if !collected.has_content() {
        bail!("本机未找到已选的同步内容，请检查文件和同步范围后重试。");
    }
    let plaintext = serde_json::to_vec(&collected).context("序列化云同步数据包失败")?;
    let envelope = encrypt_bytes_with_iterations(&plaintext, passphrase, iterations)?;
    let mut envelope_bytes =
        serde_json::to_vec_pretty(&envelope).context("序列化加密信封失败")?;
    envelope_bytes.push(b'\n');
    check_envelope_size(envelope_bytes.len() as u64)?;

    let remote_sha256 = sha256_hex(&envelope_bytes);
    upload_remote_bytes(config, &envelope_bytes, &collected, passphrase).await?;

    let pushed_at_ms = bundle::now_ms();
    next.last_push_at_ms = Some(pushed_at_ms);
    next.last_remote_sha256 = Some(remote_sha256.clone());
    next.last_remote_device = Some(next.device_name.clone());
    record.finish(state_dir, &next).context("快照已上传，但本机未能保存同步记录，请先预览并确认拉取")?;
    *config = next;

    let preview = preview_from_bundle(&collected, remote_sha256.clone(), None);
    Ok(CloudSyncPushResult {
        backend: config.backend,
        pushed_at_ms,
        remote_sha256,
        bytes_uploaded: envelope_bytes.len(),
        preview,
    })
}

/// 使用默认状态目录与 settings 路径推送本地配置到云端。
pub async fn push(
    config: &mut CloudSyncConfig,
    passphrase: &str,
    resource_links: &[String],
) -> anyhow::Result<CloudSyncPushResult> {
    let state_dir = crate::paths::default_app_state_dir();
    let settings_path = crate::paths::default_settings_path();
    push_at_with_iterations(
        &state_dir, &settings_path, config, passphrase, DEFAULT_PBKDF2_ITERATIONS, resource_links,
    ).await
}

async fn fetch_and_decrypt_bundle(
    config: &CloudSyncConfig,
    passphrase: &str,
) -> anyhow::Result<Option<(CloudSyncBundle, String, Vec<SyncResource>)>> {
    let Some(snapshot) = download_remote(config).await? else {
        return Ok(None);
    };
    let envelope_bytes = snapshot.bytes;
    let remote_sha256 = sha256_hex(&envelope_bytes);
    let parsed = decode_bundle(&envelope_bytes, passphrase)?;
    let resources = incoming_resources(&parsed.resource_links)?;
    Ok(Some((parsed, remote_sha256, resources)))
}

fn decode_bundle(envelope_bytes: &[u8], passphrase: &str) -> anyhow::Result<CloudSyncBundle> {
    let envelope: EncryptedEnvelope = serde_json::from_slice(envelope_bytes)
        .context("解析云端加密信封失败：文件不是有效的 JSON 格式")?;
    let plaintext = decrypt_bytes(&envelope, passphrase)?;
    serde_json::from_slice(&plaintext).context("解析解密后的云同步数据包失败")
}

/// 下载并解密云端快照以预览内容与冲突状态，不修改任何本地文件。
pub async fn preview_pull_at(
    config: &CloudSyncConfig,
    passphrase: &str,
) -> anyhow::Result<Option<CloudSyncPreview>> {
    let Some((parsed, remote_sha256, resources)) = fetch_and_decrypt_bundle(config, passphrase).await? else {
        return Ok(None);
    };
    let mut preview = preview_from_bundle(
        &parsed,
        remote_sha256,
        config.last_remote_sha256.as_deref(),
    );
    preview.skipped_resource_count = parsed.resource_links.len() - resources.len();
    Ok(Some(preview))
}

/// 预览云端快照（默认入口，与 [`preview_pull_at`] 等价）。
pub async fn preview_pull(
    config: &CloudSyncConfig,
    passphrase: &str,
) -> anyhow::Result<Option<CloudSyncPreview>> {
    preview_pull_at(config, passphrase).await
}

async fn confirmed_bundle(
    config: &CloudSyncConfig,
    passphrase: &str,
    preview_sha256: &str,
) -> anyhow::Result<(CloudSyncBundle, String, Vec<SyncResource>)> {
    let Some((parsed, remote_sha256, resources)) = fetch_and_decrypt_bundle(config, passphrase).await? else {
        bail!("云端尚无同步快照");
    };
    if remote_sha256 != preview_sha256 {
        bail!("云端快照在预览后已变更，请重新预览并确认恢复。");
    }
    anyhow::ensure!(parsed.schema == BUNDLE_SCHEMA_VERSION, "不支持的云同步数据包格式版本");
    Ok((parsed, remote_sha256, resources))
}

/// 仅取回已预览快照的候选项，不写本机配置、不授予下一次上传覆盖云端的权限。
pub async fn read_resources(
    config: &CloudSyncConfig,
    passphrase: &str,
    preview_sha256: &str,
) -> anyhow::Result<Vec<SyncResource>> {
    let (_, _, resources) = confirmed_bundle(config, passphrase, preview_sha256).await?;
    Ok(resources)
}

/// 从云端拉取、解密并安全恢复配置到指定目录（恢复前自动备份）。
pub async fn pull_at(
    state_dir: &Path,
    settings_path: &Path,
    config: &mut CloudSyncConfig,
    passphrase: &str,
    scope_override: Option<&CloudSyncScope>,
    preview_sha256: &str,
) -> anyhow::Result<CloudSyncPullResult> {
    let record = config::SyncRecord::begin(state_dir)?;
    let mut next = config.clone();
    next.ensure_device_identity();

    let (parsed, remote_sha256, resources) = confirmed_bundle(config, passphrase, preview_sha256).await?;
    let mut preview = preview_from_bundle(
        &parsed,
        remote_sha256.clone(),
        config.last_remote_sha256.as_deref(),
    );

    preview.skipped_resource_count = parsed.resource_links.len() - resources.len();
    let effective_scope = scope_override.unwrap_or(&config.scope);

    let pulled_at_ms = bundle::now_ms();
    next.last_pull_at_ms = Some(pulled_at_ms);
    next.last_remote_sha256 = Some(remote_sha256.clone());
    next.last_remote_device = Some(parsed.device_name.clone());
    let report = bundle::restore_at(state_dir, settings_path, &parsed, effective_scope, Some((record, &next)))?;
    *config = next;

    Ok(CloudSyncPullResult {
        backend: config.backend,
        pulled_at_ms,
        remote_sha256,
        backup_dir: report.backup_dir,
        restored_items: report.restored_items,
        preview,
        resources,
    })
}

/// 从云端拉取并恢复配置到默认状态目录与 settings 路径。
pub async fn pull(
    config: &mut CloudSyncConfig,
    passphrase: &str,
    scope_override: Option<&CloudSyncScope>,
    preview_sha256: &str,
) -> anyhow::Result<CloudSyncPullResult> {
    let state_dir = crate::paths::default_app_state_dir();
    let settings_path = crate::paths::default_settings_path();
    pull_at(
        &state_dir,
        &settings_path,
        config,
        passphrase,
        scope_override,
        preview_sha256,
    )
    .await
}

#[test]
fn envelope_size_limit_is_inclusive() {
    assert!(check_envelope_size(MAX_ENVELOPE_BYTES).is_ok());
    assert!(check_envelope_size(MAX_ENVELOPE_BYTES + 1).is_err());
}
