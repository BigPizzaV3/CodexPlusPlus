//! 云同步数据包采集、预览与安全恢复。
//!
//! 备份后，在 SettingsStore 的版本锁内写入设置、侧边配置与同步记录。
//! 网关恢复还会切换运行期状态，因此最后执行。失败时逆序回滚本次写入。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::gateway::store::{GatewayBackup, GatewayStore};
use crate::settings::{BackendSettings, SettingsStore, atomic_write};

use super::config::{self, CloudSyncConfig, CloudSyncScope};

pub const BUNDLE_SCHEMA_VERSION: u32 = 1;

/// 跨设备同步时可按设备保留的本机路径/启动参数字段。
pub const MACHINE_LOCAL_SETTINGS_KEYS: &[&str] = &[
    "codexAppPath",
    "ccsDbPath",
    "computerUseClaudePath",
    "weixinConnectWorkDir",
    "weixinConnectCodexPath",
    "codexLaunchArgs",
    "codexExtraArgs",
    "codexAppImageOverlayPath",
    "codexAppDreamSkinImagePath",
];

// 这些授权只在本机生效，不能因拉取另一台设备的快照而开始写入 WSL 或清理本机历史。
const DEVICE_LOCAL_KEYS: &[&str] = &[
    "codexWslSync",
    "sessionSourceRules",
    "sessionRetentionPolicies",
    "_sessionRetentionApproval",
    "usageHistoryEnabled",
    "usageExecutionDetailEnabled",
    "usageHistoryStorageMiB",
    "usageHistoryPreciseDays",
];

const GATEWAY_FILE: &str = "gateway.json";
const RELAY_PROXIES_FILE: &str = "relay-proxies.json";
const RELAY_FEATURES_FILE: &str = "relay-features.json";
const PROMPT_PRESETS_FILE: &str = "prompt-presets.json";
const RESTORE_LOCK_FILE: &str = "cloud-sync.restore.lock";

struct RestoreLock(fs::File);

impl Drop for RestoreLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

fn acquire_restore_lock(state_dir: &Path) -> anyhow::Result<RestoreLock> {
    fs::create_dir_all(state_dir).context("创建云同步状态目录失败")?;
    let lock_path = state_dir.join(RESTORE_LOCK_FILE);
    if let Ok(meta) = fs::symlink_metadata(&lock_path) {
        ensure!(
            !meta.file_type().is_symlink(),
            "云同步恢复锁路径不能是符号链接：{}",
            lock_path.display()
        );
    }
    let mut options = fs::OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(&lock_path)
        .with_context(|| format!("打开云同步恢复锁失败：{}", lock_path.display()))?;
    fs2::FileExt::lock_exclusive(&file).context("获取云同步恢复排他锁失败")?;
    Ok(RestoreLock(file))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudSyncBundle {
    pub schema: u32,
    pub app_version: String,
    pub device_id: String,
    pub device_name: String,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_proxies: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_features: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_presets: Option<Value>,
    // 用户为本次上传选择的资源。只在加密包内传递，不随配置落盘或自动安装。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_links: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloudSyncPreview {
    pub schema: u32,
    pub app_version: String,
    pub device_id: String,
    pub device_name: String,
    pub created_at_ms: u64,
    pub remote_sha256: String,
    pub has_settings: bool,
    pub has_gateway: bool,
    pub has_relay_sidecars: bool,
    pub has_prompt_presets: bool,
    pub provider_count: usize,
    pub gateway_provider_count: usize,
    pub gateway_group_count: usize,
    pub prompt_preset_count: usize,
    pub resource_count: usize,
    #[serde(default)]
    pub skipped_resource_count: usize,
    pub conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyBundleReport {
    pub backup_dir: String,
    pub restored_items: Vec<String>,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn read_optional_json(path: &Path, label: &str) -> anyhow::Result<Option<Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("读取 {label} 失败：{}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(&text)
        .with_context(|| format!("解析 {label} 失败：{}", path.display()))?;
    Ok(Some(value))
}

/// 从指定状态目录与 settings 路径采集需要同步的数据包。
pub fn collect_bundle_at(
    state_dir: &Path,
    settings_path: &Path,
    device_id: &str,
    device_name: &str,
    scope: &CloudSyncScope,
) -> anyhow::Result<CloudSyncBundle> {
    let settings = if scope.include_settings {
        let mut value = read_optional_json(settings_path, "settings.json")?;
        if let Some(Value::Object(map)) = value.as_mut() {
            // 剥离瞬态版本字段，避免误导远端合并或条件保存检查。
            map.remove("settingsRevision");
            map.remove("revision");
            for &key in DEVICE_LOCAL_KEYS {
                map.remove(key);
            }
        }
        value
    } else {
        None
    };

    let gateway = if scope.include_gateway {
        read_optional_json(&state_dir.join(GATEWAY_FILE), GATEWAY_FILE)?
    } else {
        None
    };

    let (relay_proxies, relay_features) = if scope.include_relay_sidecars {
        (
            read_optional_json(&state_dir.join(RELAY_PROXIES_FILE), RELAY_PROXIES_FILE)?,
            read_optional_json(&state_dir.join(RELAY_FEATURES_FILE), RELAY_FEATURES_FILE)?,
        )
    } else {
        (None, None)
    };

    let prompt_presets = if scope.include_prompt_presets {
        read_optional_json(&state_dir.join(PROMPT_PRESETS_FILE), PROMPT_PRESETS_FILE)?
    } else {
        None
    };

    Ok(CloudSyncBundle {
        schema: BUNDLE_SCHEMA_VERSION,
        app_version: crate::version::VERSION.to_string(),
        device_id: device_id.to_string(),
        device_name: device_name.to_string(),
        created_at_ms: now_ms(),
        settings,
        gateway,
        relay_proxies,
        relay_features,
        prompt_presets,
        resource_links: Vec::new(),
    })
}

/// 根据数据包内容和上次同步的远端摘要生成拉取预览信息。
pub fn preview_from_bundle(
    bundle: &CloudSyncBundle,
    remote_sha256: String,
    last_remote_sha256: Option<&str>,
) -> CloudSyncPreview {
    let provider_count = bundle
        .settings
        .as_ref()
        .and_then(|v| v.get("relayProfiles"))
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);

    let gateway_provider_count = bundle
        .gateway
        .as_ref()
        .and_then(|v| v.get("providers"))
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);

    let gateway_group_count = bundle
        .gateway
        .as_ref()
        .map(|gw| {
            let shared = gw
                .get("groups")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            if shared > 0 {
                shared
            } else {
                gw.get("agentGroups")
                    .and_then(Value::as_object)
                    .map(|map| {
                        map.values()
                            .filter_map(Value::as_array)
                            .map(Vec::len)
                            .max()
                            .unwrap_or(0)
                    })
                    .unwrap_or(0)
            }
        })
        .unwrap_or(0);

    let prompt_preset_count = bundle
        .prompt_presets
        .as_ref()
        .map(|value| {
            if let Some(arr) = value.as_array() {
                arr.len()
            } else if let Some(arr) = value.get("presets").and_then(Value::as_array) {
                arr.len()
            } else if let Some(arr) = value.get("items").and_then(Value::as_array) {
                arr.len()
            } else if let Some(obj) = value.as_object() {
                obj.len()
            } else {
                0
            }
        })
        .unwrap_or(0);

    let conflict = last_remote_sha256
        .map(str::trim)
        .filter(|prev| !prev.is_empty())
        .is_some_and(|prev| prev != remote_sha256);

    CloudSyncPreview {
        schema: bundle.schema,
        app_version: bundle.app_version.clone(),
        device_id: bundle.device_id.clone(),
        device_name: bundle.device_name.clone(),
        created_at_ms: bundle.created_at_ms,
        remote_sha256,
        has_settings: bundle.settings.is_some(),
        has_gateway: bundle.gateway.is_some(),
        has_relay_sidecars: bundle.relay_proxies.is_some() || bundle.relay_features.is_some(),
        has_prompt_presets: bundle.prompt_presets.is_some(),
        provider_count,
        gateway_provider_count,
        gateway_group_count,
        prompt_preset_count,
        resource_count: bundle.resource_links.len(),
        skipped_resource_count: 0,
        conflict,
    }
}

fn create_backup_dir(state_dir: &Path) -> anyhow::Result<PathBuf> {
    let backups_root = state_dir.join("backups");
    let now = time::OffsetDateTime::now_utc();
    let stamp = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
        now.millisecond(),
    );
    let base_name = format!("cloud-sync-before-restore-{stamp}");
    fs::create_dir_all(&backups_root)?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    for suffix in 0..=100 {
        let name = if suffix == 0 {
            base_name.clone()
        } else {
            format!("{base_name}-{suffix}")
        };
        let candidate = backups_root.join(name);
        match builder.create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err).context("创建恢复前备份目录失败"),
        }
    }
    anyhow::bail!("无法分配独立的恢复前备份目录")
}

fn backup_file_if_exists(src: &Path, dst: &Path) -> anyhow::Result<()> {
    if src.try_exists()? && src.is_file() {
        fs::copy(src, dst).with_context(|| format!("恢复前备份 {} 失败", src.display()))?;
    }
    Ok(())
}

fn current_bytes(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    if !path.try_exists()? {
        ensure!(!path.is_symlink(), "无法恢复到失效的链接：{}", path.display());
        return Ok(None);
    }
    ensure!(path.is_file(), "恢复路径不是普通文件：{}", path.display());
    Ok(Some(fs::read(path)?))
}

// 自定义设置路径可能通过 ..、目录链接或硬链接与另一份配置重合。
// 锁文件也要一并核对，否则同一次恢复可能在第二次加锁时永久等待自己。
fn check_restore_paths(paths: &[PathBuf]) -> anyhow::Result<()> {
    let mut existing = std::collections::HashSet::new();
    let mut missing = std::collections::HashSet::new();
    for path in paths {
        // 目录不能与普通文件共用锁。沿用发布阶段的类型校验和失败备份流程。
        if path.is_dir() {
            continue;
        }
        let unique = if path.try_exists()? {
            ensure!(path.is_file(), "恢复路径不是普通文件：{}", path.display());
            let file = fs::File::open(path)?;
            existing.insert(crate::codex_sqlite::opened_file_identity(&file)?)
        } else {
            ensure!(!path.is_symlink(), "无法恢复到失效的链接：{}", path.display());
            let parent = path.parent().context("恢复路径缺少父目录")?;
            if !parent.try_exists()? {
                continue;
            }
            let name = path.file_name().context("恢复路径缺少文件名")?;
            #[cfg(any(windows, target_os = "macos"))]
            let name = name.to_ascii_lowercase();
            missing.insert(fs::canonicalize(parent)?.join(name))
        };
        ensure!(unique, "本机配置文件或写锁路径冲突：{}", path.display());
    }
    Ok(())
}

struct WrittenFile {
    path: PathBuf,
    before: Option<Vec<u8>>,
    written: Vec<u8>,
}

impl WrittenFile {
    fn rollback(&self, backup_dir: &Path) -> anyhow::Result<()> {
        let current = current_bytes(&self.path)?;
        if current == self.before {
            return Ok(());
        }
        ensure!(current.as_ref() == Some(&self.written), "文件已有其他修改，未覆盖新数据");
        if let Some(original) = &self.before {
            atomic_write(&self.path, original)?;
        } else {
            // 仅移走本次新建且内容未变的文件，不删除用户文件。
            let name = self.path.file_name().context("恢复文件名无效")?;
            let unapplied = backup_dir.join(format!("unapplied-{}", name.to_string_lossy()));
            fs::rename(&self.path, unapplied)?;
        }
        Ok(())
    }
}

// 在 SettingsStore 释放写锁前逆序回滚。某一项无法恢复时仍继续处理其余文件。
fn publish_with_rollback(
    backup_dir: &Path,
    publish: impl FnOnce(&mut Vec<WrittenFile>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut written = Vec::new();
    if let Err(error) = publish(&mut written) {
        let mut failures = Vec::new();
        for file in written.iter().rev() {
            if let Err(err) = file.rollback(backup_dir) {
                failures.push(format!("{}：{err:#}", file.path.display()));
            }
        }
        if failures.is_empty() {
            return Err(error);
        }
        anyhow::bail!("{error:#}，部分文件未能回滚：{}", failures.join("、"));
    }
    Ok(())
}

// 预览兼容旧版数组和 items，恢复时也要转成预设库实际读取的对象格式。
// 只改容器，保留预设条目和库里当前版本尚不认识的字段。
fn prepare_prompt_presets(remote: &Value) -> anyhow::Result<Value> {
    let mut store = remote.clone();
    if store.is_array() {
        store = serde_json::json!({ "presets": store });
    } else if let Some(object) = store.as_object_mut()
        && !object.contains_key("presets")
        && let Some(items) = object.remove("items")
    {
        object.insert("presets".into(), items);
    }
    ensure!(store.get("presets").is_some_and(Value::is_array), "云端预设库缺少预设列表");
    crate::prompt_presets::PromptPresetsStore::deserialize(&store)
        .context("云端 prompt-presets.json 格式无效，已中止恢复")?;
    Ok(store)
}

/// 将解密后的云同步数据包恢复到指定本地目录。
pub fn apply_bundle_at(
    state_dir: &Path,
    settings_path: &Path,
    bundle: &CloudSyncBundle,
    scope: &CloudSyncScope,
) -> anyhow::Result<ApplyBundleReport> {
    restore_at(state_dir, settings_path, bundle, scope, None)
}

pub(super) fn restore_at(
    state_dir: &Path,
    settings_path: &Path,
    bundle: &CloudSyncBundle,
    scope: &CloudSyncScope,
    sync_record: Option<&CloudSyncConfig>,
) -> anyhow::Result<ApplyBundleReport> {
    ensure!(
        bundle.schema == BUNDLE_SCHEMA_VERSION,
        "不支持的云同步数据包格式版本：{}",
        bundle.schema
    );

    // 跨进程串行化整个恢复流程（含备份与 include_settings == false 恢复），防止并发恢复/推送互相覆盖。
    let _restore_lock = acquire_restore_lock(state_dir)?;

    // 在修改任何本地文件之前，先校验将要写入的结构，避免部分恢复。
    let store = SettingsStore::new(settings_path.to_path_buf());
    let prepared_settings = if scope.include_settings {
        if let Some(remote_settings) = &bundle.settings {
            let revision = store.revision()?;
            ensure!(revision != "missing" || !settings_path.is_symlink(), "本机设置链接已失效");
            let mut merged = remote_settings.clone();
            if let Value::Object(remote_obj) = &mut merged {
                remote_obj.remove("settingsRevision");
                remote_obj.remove("revision");
                let local = read_optional_json(settings_path, "settings.json")?;
                let paths = if scope.preserve_local_paths { MACHINE_LOCAL_SETTINGS_KEYS } else { &[] };
                for &key in DEVICE_LOCAL_KEYS.iter().chain(paths) {
                    if let Some(value) = local.as_ref().and_then(|settings| settings.get(key)) {
                        remote_obj.insert(key.to_string(), value.clone());
                    } else {
                        remote_obj.remove(key);
                    }
                }
            }
            let mut parsed: BackendSettings = serde_json::from_value(merged)
                .context("云端 settings.json 格式无效，已中止恢复")?;
            parsed.settings_revision = revision;
            Some(parsed)
        } else {
            None
        }
    } else {
        None
    };

    let prepared_gateway = if scope.include_gateway {
        if let Some(remote_gateway) = &bundle.gateway {
            let gw = GatewayBackup::from_value(remote_gateway.clone())
                .context("云端 gateway.json 格式无效，已中止恢复")?;
            Some(gw)
        } else {
            None
        }
    } else {
        None
    };

    if scope.include_relay_sidecars {
        use std::collections::BTreeMap;
        if let Some(proxies) = &bundle.relay_proxies {
            BTreeMap::<String, String>::deserialize(proxies)
                .context("云端 relay-proxies.json 格式无效，已中止恢复")?;
        }
        if let Some(features) = &bundle.relay_features {
            BTreeMap::<String, BTreeMap<String, bool>>::deserialize(features)
                .context("云端 relay-features.json 格式无效，已中止恢复")?;
        }
    }
    let prepared_presets = bundle.prompt_presets.as_ref()
        .filter(|_| scope.include_prompt_presets)
        .map(prepare_prompt_presets)
        .transpose()?;

    // 和本机编辑共用跨进程锁，覆盖备份、版本比较、发布和可能的回滚。
    let sidecars: Vec<_> = [
        (RELAY_PROXIES_FILE, scope.include_relay_sidecars, &bundle.relay_proxies),
        (RELAY_FEATURES_FILE, scope.include_relay_sidecars, &bundle.relay_features),
        (PROMPT_PRESETS_FILE, scope.include_prompt_presets, &prepared_presets),
    ]
    .into_iter()
    .filter_map(|(name, enabled, value)| {
        let value = value.as_ref().filter(|_| enabled)?;
        Some((name, state_dir.join(name), value))
    })
    .collect();
    // 单独恢复预设或代理时也要保护本机设置文件。
    let mut paths = vec![settings_path.to_path_buf(), state_dir.join(RESTORE_LOCK_FILE)];
    if prepared_settings.is_some() {
        if let Some(parent) = settings_path.parent() {
            fs::create_dir_all(parent)?;
        }
        paths.push(settings_path.with_extension("json.lock"));
    }
    if prepared_gateway.is_some() {
        paths.push(state_dir.join(GATEWAY_FILE));
    }
    if sync_record.is_some() {
        paths.push(config::config_path_in(state_dir));
    }
    for (_, path, _) in &sidecars {
        paths.push(path.with_extension("json.lock"));
        paths.push(path.clone());
    }
    check_restore_paths(&paths)?;
    let mut locks = Vec::new();
    for (_, path, _) in &sidecars {
        locks.push(crate::settings::lock_json_file(path)?);
    }
    let backup_dir = create_backup_dir(state_dir)?;
    backup_file_if_exists(settings_path, &backup_dir.join("settings.json"))?;
    for name in [GATEWAY_FILE, RELAY_PROXIES_FILE, RELAY_FEATURES_FILE, PROMPT_PRESETS_FILE] {
        backup_file_if_exists(&state_dir.join(name), &backup_dir.join(name))?;
    }

    let mut restored_items = Vec::new();
    if prepared_settings.is_some() {
        restored_items.push("settings.json".to_string());
    }
    let publish = |written: &mut Vec<WrittenFile>| -> anyhow::Result<()> {
        for (name, path, value) in sidecars {
            let before = current_bytes(&backup_dir.join(name))?;
            ensure!(current_bytes(&path)? == before, "备份后 {name} 已变更，请重新恢复");
            let mut bytes = serde_json::to_vec_pretty(value)?;
            bytes.push(b'\n');
            atomic_write(&path, &bytes).with_context(|| format!("写入 {name} 失败"))?;
            written.push(WrittenFile { path, before, written: bytes });
            restored_items.push(name.to_string());
        }
        if let Some(record) = sync_record {
            let path = config::config_path_in(state_dir);
            let before = current_bytes(&path)?;
            let bytes = config::config_bytes(record)?;
            config::write_config_bytes(&path, &bytes)?;
            written.push(WrittenFile { path, before, written: bytes });
        }
        if let Some(gateway) = prepared_gateway {
            let before = current_bytes(&backup_dir.join(GATEWAY_FILE))?;
            GatewayStore::at(state_dir.join(GATEWAY_FILE))
                .restore_backup(gateway, before)
                .context("写入恢复后的 gateway.json 失败")?;
            restored_items.push(GATEWAY_FILE.to_string());
        }
        Ok(())
    };
    let result = if let Some(settings) = prepared_settings {
        store
            .save_with_commit(&settings, |_| publish_with_rollback(&backup_dir, publish))
            .map(|_| ())
    } else {
        publish_with_rollback(&backup_dir, publish)
    };
    if let Err(error) = result {
        anyhow::bail!("云同步恢复失败：{error:#}。恢复前备份：{}", backup_dir.display());
    }

    Ok(ApplyBundleReport {
        backup_dir: backup_dir.to_string_lossy().into_owned(),
        restored_items,
    })
}
