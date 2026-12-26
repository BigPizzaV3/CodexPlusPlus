//! 云同步配置持久化（`<状态目录>/cloud-sync.json`）。
//!
//! 只存储后端连接参数、同步范围与最近一次同步元数据，**绝不持久化同步口令**。
//! 文件里包含 WebDAV 密码 / S3 Secret Key，在 Unix 上强制以 `0o600` 权限落盘。

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const SECRET_MASK: &str = "********";
pub const DEFAULT_WEBDAV_REMOTE_PATH: &str = "codex-plus/sync-v1.enc.json";
pub const DEFAULT_S3_PREFIX: &str = "codex-plus";
pub const DEFAULT_S3_REGION: &str = "auto";
pub const DEFAULT_S3_OBJECT_NAME: &str = "sync-v1.enc.json";
const CONFIG_FILE: &str = "cloud-sync.json";

fn default_true() -> bool {
    true
}

fn default_webdav_remote_path() -> String {
    DEFAULT_WEBDAV_REMOTE_PATH.to_string()
}

fn default_s3_prefix() -> String {
    DEFAULT_S3_PREFIX.to_string()
}

fn default_s3_region() -> String {
    DEFAULT_S3_REGION.to_string()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CloudSyncBackendKind {
    #[default]
    #[serde(alias = "webdav", alias = "WebDAV")]
    WebDav,
    #[serde(alias = "S3")]
    S3,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebDavConfig {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "default_webdav_remote_path")]
    pub remote_path: String,
}

impl Default for WebDavConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            username: String::new(),
            password: String::new(),
            remote_path: default_webdav_remote_path(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3Config {
    #[serde(default)]
    pub endpoint: String,
    #[serde(default = "default_s3_region")]
    pub region: String,
    #[serde(default)]
    pub bucket: String,
    #[serde(default = "default_s3_prefix")]
    pub prefix: String,
    #[serde(default)]
    pub access_key_id: String,
    #[serde(default)]
    pub secret_access_key: String,
    #[serde(default = "default_true")]
    pub force_path_style: bool,
}

impl Default for S3Config {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            region: default_s3_region(),
            bucket: String::new(),
            prefix: default_s3_prefix(),
            access_key_id: String::new(),
            secret_access_key: String::new(),
            force_path_style: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudSyncScope {
    #[serde(default = "default_true")]
    pub include_settings: bool,
    #[serde(default = "default_true")]
    pub include_gateway: bool,
    #[serde(default = "default_true")]
    pub include_relay_sidecars: bool,
    #[serde(default = "default_true")]
    pub include_prompt_presets: bool,
    #[serde(default = "default_true")]
    pub preserve_local_paths: bool,
}

impl Default for CloudSyncScope {
    fn default() -> Self {
        Self {
            include_settings: true,
            include_gateway: true,
            include_relay_sidecars: true,
            include_prompt_presets: true,
            preserve_local_paths: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudSyncConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub backend: CloudSyncBackendKind,
    #[serde(default)]
    pub webdav: WebDavConfig,
    #[serde(default)]
    pub s3: S3Config,
    #[serde(default)]
    pub scope: CloudSyncScope,
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub device_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_push_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pull_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_remote_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_remote_device: Option<String>,
}

impl Default for CloudSyncConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: CloudSyncBackendKind::default(),
            webdav: WebDavConfig::default(),
            s3: S3Config::default(),
            scope: CloudSyncScope::default(),
            device_id: String::new(),
            device_name: String::new(),
            last_push_at_ms: None,
            last_pull_at_ms: None,
            last_remote_sha256: None,
            last_remote_device: None,
        }
    }
}

impl CloudSyncConfig {
    /// 返回给前端展示用的打码副本：已有密钥替换为 [`SECRET_MASK`]，空密钥保持空串。
    pub fn masked_for_ui(&self) -> Self {
        let mut masked = self.clone();
        if !masked.webdav.password.is_empty() {
            masked.webdav.password = SECRET_MASK.to_string();
        }
        if !masked.s3.secret_access_key.is_empty() {
            masked.s3.secret_access_key = SECRET_MASK.to_string();
        }
        masked
    }

    pub fn has_webdav_password(&self) -> bool {
        !self.webdav.password.is_empty()
    }

    pub fn has_s3_secret(&self) -> bool {
        !self.s3.secret_access_key.is_empty()
    }

    /// 云端地址或账号改变时，不能把打码的旧凭据转送给新目标。
    pub fn checked_merge_from_ui(existing: &Self, incoming: Self) -> anyhow::Result<Self> {
        if incoming.webdav.password == SECRET_MASK && existing.has_webdav_password() {
            anyhow::ensure!(incoming.webdav.url == existing.webdav.url
                && incoming.webdav.username == existing.webdav.username,
                "WebDAV 地址或用户名已变更，请重新输入密码。");
        }
        if incoming.s3.secret_access_key == SECRET_MASK && existing.has_s3_secret() {
            anyhow::ensure!(
                incoming.s3.endpoint == existing.s3.endpoint
                    && incoming.s3.access_key_id == existing.s3.access_key_id
                    && incoming.s3.bucket == existing.s3.bucket
                    && incoming.s3.force_path_style == existing.s3.force_path_style,
                "S3 地址、Bucket、路径风格或 Access Key ID 已变更，请重新输入密钥。"
            );
        }
        Ok(Self::merge_from_ui(existing, incoming))
    }

    /// 合并前端提交的配置：若密钥字段仍为 [`SECRET_MASK`]，保留原有密钥不覆盖。
    pub fn merge_from_ui(existing: &Self, mut incoming: Self) -> Self {
        if incoming.webdav.password == SECRET_MASK {
            incoming.webdav.password = existing.webdav.password.clone();
        }
        if incoming.s3.secret_access_key == SECRET_MASK {
            incoming.s3.secret_access_key = existing.s3.secret_access_key.clone();
        }
        if incoming.webdav.remote_path.trim().is_empty() {
            incoming.webdav.remote_path = default_webdav_remote_path();
        }
        if incoming.s3.region.trim().is_empty() {
            incoming.s3.region = default_s3_region();
        }
        if incoming.device_id.trim().is_empty() && !existing.device_id.trim().is_empty() {
            incoming.device_id = existing.device_id.clone();
        }
        if incoming.device_name.trim().is_empty() && !existing.device_name.trim().is_empty() {
            incoming.device_name = existing.device_name.clone();
        }
        // 只有本机成功上传或确认恢复过的同一目标可作为覆盖基线。界面可能仍持有旧摘要。
        let same_target = incoming.backend == existing.backend
            && match incoming.backend {
                CloudSyncBackendKind::WebDav => {
                    let (a, b) = (&incoming.webdav, &existing.webdav);
                    a.url == b.url && a.username == b.username && a.remote_path == b.remote_path
                }
                CloudSyncBackendKind::S3 => {
                    let (a, b) = (&incoming.s3, &existing.s3);
                    a.endpoint == b.endpoint
                        && a.bucket == b.bucket
                        && a.prefix == b.prefix
                        && a.region == b.region
                        && a.access_key_id == b.access_key_id
                        && a.force_path_style == b.force_path_style
                }
            };
        incoming.last_push_at_ms = existing.last_push_at_ms.filter(|_| same_target);
        incoming.last_pull_at_ms = existing.last_pull_at_ms.filter(|_| same_target);
        incoming.last_remote_sha256 = existing.last_remote_sha256.clone().filter(|_| same_target);
        incoming.last_remote_device = existing.last_remote_device.clone().filter(|_| same_target);
        incoming.ensure_device_identity();
        incoming
    }

    /// 确保 `device_id` 与 `device_name` 有稳定默认值。
    pub fn ensure_device_identity(&mut self) {
        if self.device_id.trim().is_empty() {
            self.device_id = Uuid::new_v4().to_string();
        }
        if self.device_name.trim().is_empty() {
            self.device_name = default_device_name();
        }
    }
}

fn default_device_name() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME", "HOST", "USER", "USERNAME"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "Codex++ Device".to_string()
}

pub fn config_path_in(state_dir: &Path) -> PathBuf {
    state_dir.join(CONFIG_FILE)
}

pub fn default_config_path() -> PathBuf {
    config_path_in(&crate::paths::default_app_state_dir())
}

pub fn load_config_at(state_dir: &Path) -> anyhow::Result<CloudSyncConfig> {
    let path = config_path_in(state_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut cfg = CloudSyncConfig::default();
            cfg.ensure_device_identity();
            return Ok(cfg);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("读取云同步配置失败：{}", path.display()));
        }
    };
    if text.trim().is_empty() {
        let mut cfg = CloudSyncConfig::default();
        cfg.ensure_device_identity();
        return Ok(cfg);
    }
    let mut cfg: CloudSyncConfig = serde_json::from_str(&text)
        .with_context(|| format!("解析云同步配置失败：{}", path.display()))?;
    cfg.ensure_device_identity();
    Ok(cfg)
}

pub fn load_config() -> anyhow::Result<CloudSyncConfig> {
    load_config_at(&crate::paths::default_app_state_dir())
}

pub(super) fn config_bytes(config: &CloudSyncConfig) -> anyhow::Result<Vec<u8>> {
    let mut to_save = config.clone();
    to_save.ensure_device_identity();
    let mut bytes = serde_json::to_vec_pretty(&to_save).context("序列化云同步配置失败")?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(super) fn write_config_bytes(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    // atomic_write_with 会继承原文件权限。先收紧旧权限，新文件在写入密钥前设置权限，
    // 避免替换完成后 chmod 失败却向恢复事务报告未写入。
    #[cfg(unix)]
    if path.try_exists()? {
        anyhow::ensure!(path.is_file(), "云同步配置路径不是文件");
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    crate::settings::atomic_write_with(path, |file| {
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)
    })
    .with_context(|| format!("写入云同步配置失败：{}", path.display()))
}

pub fn save_config_at(state_dir: &Path, config: &CloudSyncConfig) -> anyhow::Result<()> {
    let path = config_path_in(state_dir);
    let _lock = crate::settings::lock_json_file(&path)?;
    write_config_bytes(&path, &config_bytes(config)?)
}

pub fn save_config_from_ui(incoming: CloudSyncConfig) -> anyhow::Result<CloudSyncConfig> {
    let state_dir = crate::paths::default_app_state_dir();
    let path = config_path_in(&state_dir);
    let _lock = crate::settings::lock_json_file(&path)?;
    let mut merged = CloudSyncConfig::checked_merge_from_ui(&load_config_at(&state_dir)?, incoming)?;
    merged.ensure_device_identity();
    write_config_bytes(&path, &config_bytes(&merged)?)?;
    Ok(merged)
}

// 网络传输期间不持锁。只允许本次传输更新它开始时看到的那一版配置。
pub(super) struct SyncRecord {
    before: Option<Vec<u8>>,
}

impl SyncRecord {
    pub(super) fn begin(state_dir: &Path) -> anyhow::Result<Self> {
        let path = config_path_in(state_dir);
        let _lock = crate::settings::lock_json_file(&path)?;
        let before = if path.is_file() { Some(fs::read(&path)?) } else { None };
        Ok(Self { before })
    }

    pub(super) fn write_locked(
        self,
        path: &Path,
        bytes: &[u8],
    ) -> anyhow::Result<Option<Vec<u8>>> {
        let current = match fs::read(path) {
            Ok(value) => Some(value),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => None,
            Err(error) => return Err(error).context("读取本机 cloud-sync.json 失败"),
        };
        anyhow::ensure!(current == self.before, "传输期间云同步配置已更新，请重新载入后再同步");
        write_config_bytes(path, bytes)?;
        Ok(current)
    }

    pub(super) fn finish(self, state_dir: &Path, next: &CloudSyncConfig) -> anyhow::Result<()> {
        let path = config_path_in(state_dir);
        let _lock = crate::settings::lock_json_file(&path)?;
        self.write_locked(&path, &config_bytes(next)?)?;
        Ok(())
    }
}

pub fn save_config(config: &CloudSyncConfig) -> anyhow::Result<()> {
    save_config_at(&crate::paths::default_app_state_dir(), config)
}
