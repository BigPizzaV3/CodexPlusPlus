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
use crate::settings::{BackendSettings, SettingsStore, atomic_write_secret, lock_json_file};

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
    "codexLaunchProxy",
    "codexBrowserProxyEnabled",
    "networkProxyMode",
    "networkProxyUrl",
    "networkProxyNoProxy",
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
    "nativeAuthSelection",
    "chatgptCompatRestore",
    "_weixinOutboundRevision",
];

fn device_local(key: &str) -> bool {
    DEVICE_LOCAL_KEYS.contains(&key) || key.starts_with("weixinConnect")
}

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

impl CloudSyncBundle {
    pub(super) fn has_content(&self) -> bool {
        self.settings.is_some() || self.gateway.is_some() || self.relay_proxies.is_some()
            || self.relay_features.is_some() || self.prompt_presets.is_some() || !self.resource_links.is_empty()
    }

    pub(super) fn missing_selected(
        &self,
        scope: &CloudSyncScope,
        previous: Option<&Self>,
    ) -> Vec<&'static str> {
        [
            ("settings.json", scope.include_settings, &self.settings, previous.map(|old| &old.settings)),
            (GATEWAY_FILE, scope.include_gateway, &self.gateway, previous.map(|old| &old.gateway)),
            (RELAY_PROXIES_FILE, scope.include_relay_sidecars, &self.relay_proxies, previous.map(|old| &old.relay_proxies)),
            (RELAY_FEATURES_FILE, scope.include_relay_sidecars, &self.relay_features, previous.map(|old| &old.relay_features)),
            (PROMPT_PRESETS_FILE, scope.include_prompt_presets, &self.prompt_presets, previous.map(|old| &old.prompt_presets)),
        ].into_iter()
            .filter_map(|(name, selected, local, old)| {
                (selected && local.is_none() && old.is_none_or(Option::is_some)).then_some(name)
            })
            .collect()
    }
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
    let text = if label == PROMPT_PRESETS_FILE { text.trim_start_matches('\u{feff}') } else { &text };
    ensure!(!text.trim().is_empty(), "{label} 文件为空，已停止同步");
    let value: Value = serde_json::from_str(text)
        .with_context(|| format!("解析 {label} 失败：{}", path.display()))?;
    Ok(Some(value))
}

fn check_sync_paths(state_dir: &Path, settings_path: &Path) -> anyhow::Result<()> {
    let mut paths = vec![
        state_dir.join(RESTORE_LOCK_FILE),
        settings_path.with_extension("json.publish.lock"),
    ];
    for path in [
        settings_path.to_owned(),
        config::config_path_in(state_dir),
        state_dir.join(RELAY_PROXIES_FILE),
        state_dir.join(RELAY_FEATURES_FILE),
        state_dir.join(PROMPT_PRESETS_FILE),
        state_dir.join(GATEWAY_FILE),
    ] {
        paths.push(path.with_extension("json.lock"));
        paths.push(path);
    }
    crate::settings::ensure_distinct_files(&paths)
}

// 同时读取多个文件的锁序与本机编辑一致。网关在最后，由恢复时的 GatewayStore 自行加锁。
fn lock_sidecars(
    state_dir: &Path,
    scope: &CloudSyncScope,
) -> anyhow::Result<Vec<crate::settings::SettingsFileLock>> {
    let mut locks = Vec::new();
    if scope.include_relay_sidecars {
        locks.push(lock_json_file(&state_dir.join(RELAY_PROXIES_FILE))?);
        locks.push(lock_json_file(&state_dir.join(RELAY_FEATURES_FILE))?);
    }
    if scope.include_prompt_presets {
        locks.push(lock_json_file(&state_dir.join(PROMPT_PRESETS_FILE))?);
    }
    Ok(locks)
}

fn ensure_current_settings_path(state_dir: &Path, settings_path: &Path) -> anyhow::Result<()> {
    if state_dir == crate::paths::default_app_state_dir() {
        ensure!(settings_path == crate::paths::default_settings_path(), "云同步期间设置路径已改变，请重新加载");
    }
    Ok(())
}

fn validate_settings(value: &Value) -> anyhow::Result<()> {
    let object = value.as_object().context("settings.json 应为配置对象")?;
    let known = serde_json::to_value(BackendSettings::default())?;
    ensure!(
        object.keys().any(|key| known.get(key).is_some() || DEVICE_LOCAL_KEYS.contains(&key.as_str())
            || MACHINE_LOCAL_SETTINGS_KEYS.contains(&key.as_str()) || key == "codexAppWhaleWidgetEnabled"),
        "settings.json 缺少可识别的 Codex++ 设置，已停止同步"
    );
    if let Some(profiles) = object.get("relayProfiles") {
        let profiles = profiles.as_array().context("settings.json 供应商列表格式无效")?;
        check_provider_ids(profiles, "/id", "settings.json")?;
    }
    Ok(())
}

fn check_provider_ids(providers: &[Value], pointer: &str, label: &str) -> anyhow::Result<()> {
    let mut ids = std::collections::HashSet::new();
    for provider in providers {
        let id = provider.pointer(pointer).and_then(Value::as_str).unwrap_or("").trim();
        ensure!(!id.is_empty() && ids.insert(id), "{label} 供应商 ID 为空或重复，已停止同步");
    }
    Ok(())
}

fn validate_sidecars(proxies: Option<&Value>, features: Option<&Value>) -> anyhow::Result<()> {
    use std::collections::BTreeMap;
    if let Some(proxies) = proxies {
        BTreeMap::<String, String>::deserialize(proxies)
            .context("relay-proxies.json 格式无效，已停止同步")?;
    }
    if let Some(features) = features {
        BTreeMap::<String, BTreeMap<String, bool>>::deserialize(features)
            .context("relay-features.json 格式无效，已停止同步")?;
    }
    Ok(())
}

fn portable_gateway(mut value: Value) -> anyhow::Result<Value> {
    let object = value.as_object_mut().context("gateway.json 应为配置对象")?;
    ensure!(
        ["providers", "groups", "agentGroups", "autoGroups", "autoModels", "imageModel", "imageModels"]
            .iter().any(|key| object.contains_key(*key)),
        "gateway.json 缺少可识别的供应商或模型配置，已停止同步"
    );
    for key in [
        "bindings", "localLoginDiscovery", "bodyCapture", "otlp", "restoreOnExit", "restoredAtExit",
        "lightweightOnClose", "trayPanel", "redaction",
    ] {
        object.remove(key);
    }
    if let Some(providers) = object.get_mut("providers").and_then(Value::as_array_mut) {
        check_provider_ids(providers, "/relay/id", GATEWAY_FILE)?;
        for provider in providers.iter_mut().filter_map(Value::as_object_mut) {
            provider.retain(|key, _| crate::native_auth::projection_key_slot(key).is_none());
        }
    }
    Ok(value)
}

/// 从指定状态目录与 settings 路径采集需要同步的数据包。
pub fn collect_bundle_at(
    state_dir: &Path,
    settings_path: &Path,
    device_id: &str,
    device_name: &str,
    scope: &CloudSyncScope,
) -> anyhow::Result<CloudSyncBundle> {
    let _sync = acquire_restore_lock(state_dir)?;
    check_sync_paths(state_dir, settings_path)?;
    let _sidecars = lock_sidecars(state_dir, scope)?;
    let _settings = scope.include_settings.then(|| lock_json_file(settings_path)).transpose()?;
    if scope.include_settings {
        ensure_current_settings_path(state_dir, settings_path)?;
    }
    let _gateway = scope.include_gateway.then(|| lock_json_file(&state_dir.join(GATEWAY_FILE))).transpose()?;

    let settings = if scope.include_settings {
        let mut value = read_optional_json(settings_path, "settings.json")?;
        if let Some(settings) = value.as_mut() {
            validate_settings(settings)?;
            BackendSettings::deserialize(&*settings).context("本机 settings.json 格式无效，已停止同步")?;
            if let Some(map) = settings.as_object_mut() {
                map.retain(|key, _| !device_local(key) && key != "settingsRevision" && key != "revision");
            }
        }
        value
    } else {
        None
    };

    let gateway = if scope.include_gateway {
        let value = read_optional_json(&state_dir.join(GATEWAY_FILE), GATEWAY_FILE)?
            .map(portable_gateway).transpose()?;
        if let Some(gateway) = &value {
            GatewayBackup::from_value(gateway.clone()).context("本机 gateway.json 格式无效，已停止同步")?;
        }
        value
    } else {
        None
    };

    let (relay_proxies, relay_features) = if scope.include_relay_sidecars {
        let proxies = read_optional_json(&state_dir.join(RELAY_PROXIES_FILE), RELAY_PROXIES_FILE)?;
        let features = read_optional_json(&state_dir.join(RELAY_FEATURES_FILE), RELAY_FEATURES_FILE)?;
        validate_sidecars(proxies.as_ref(), features.as_ref())?;
        (proxies, features)
    } else {
        (None, None)
    };

    let prompt_presets = if scope.include_prompt_presets {
        read_optional_json(&state_dir.join(PROMPT_PRESETS_FILE), PROMPT_PRESETS_FILE)?
            .as_ref().map(prepare_prompt_presets).transpose()?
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
    for suffix in 0..=100 {
        let name = if suffix == 0 {
            base_name.clone()
        } else {
            format!("{base_name}-{suffix}")
        };
        let candidate = backups_root.join(name);
        match crate::paths::create_private_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err).context("创建恢复前备份目录失败"),
        }
    }
    anyhow::bail!("无法分配独立的恢复前备份目录")
}

fn backup_file_if_exists(src: &Path, dst: &Path) -> anyhow::Result<()> {
    if src.try_exists()? && src.is_file() {
        atomic_write_secret(dst, &fs::read(src)?).with_context(|| format!("恢复前备份 {} 失败", src.display()))?;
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
            atomic_write_secret(&self.path, original)?;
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
    if let Some(object) = store.as_object_mut() {
        object.remove("activeByAgent");
    }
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
    sync_record: Option<(config::SyncRecord, &CloudSyncConfig)>,
) -> anyhow::Result<ApplyBundleReport> {
    ensure!(
        bundle.schema == BUNDLE_SCHEMA_VERSION,
        "不支持的云同步数据包格式版本：{}",
        bundle.schema
    );

    // 跨进程串行化整个恢复流程（含备份与 include_settings == false 恢复），防止并发恢复/推送互相覆盖。
    let _restore_lock = acquire_restore_lock(state_dir)?;

    check_sync_paths(state_dir, settings_path)?;
    let _record_lock = sync_record.as_ref()
        .map(|_| lock_json_file(&config::config_path_in(state_dir))).transpose()?;
    let _sidecar_locks = lock_sidecars(state_dir, scope)?;
    let store = SettingsStore::new(settings_path.to_owned());
    let write = store.write_lock()?;
    ensure_current_settings_path(state_dir, settings_path)?;
    let local = if (scope.include_settings && bundle.settings.is_some())
        || (scope.include_gateway && bundle.gateway.is_some())
    {
        Some(store.load().context("读取本机设置失败，已中止恢复")?)
    } else {
        None
    };
    let prepared_settings = match (&bundle.settings, &local) {
        (Some(remote), Some(local)) if scope.include_settings => {
            validate_settings(remote)?;
            let mut merged = remote.as_object().context("云端配置格式无效")?.clone();
            merged.remove("settingsRevision");
            merged.remove("revision");
            let preserve = |key: &str| device_local(key)
                || (scope.preserve_local_paths && MACHINE_LOCAL_SETTINGS_KEYS.contains(&key));
            merged.retain(|key, _| !preserve(key));
            // 兼容只写出局部偏好的早期快照，不能让缺省字段清空目标机供应商。
            let sparse = !merged.contains_key("relayProfiles") && !merged.contains_key("relayBaseUrl");
            if let Some(Value::Object(current)) = read_optional_json(settings_path, "settings.json")? {
                for (key, value) in current {
                    if preserve(&key) || sparse {
                        merged.entry(key).or_insert(value);
                    }
                }
            }
            let mut parsed: BackendSettings = serde_json::from_value(Value::Object(merged))
                .context("云端 settings.json 格式无效，已中止恢复")?;
            parsed.settings_revision = local.settings_revision.clone();
            crate::connect::outbound::validate_settings_change(local, &parsed)?;
            Some(parsed)
        }
        _ => None,
    };

    let prepared_gateway = if scope.include_gateway {
        bundle.gateway.clone().map(portable_gateway).transpose()?
    } else {
        None
    };
    if let Some(gateway) = &prepared_gateway {
        GatewayBackup::from_value(gateway.clone()).context("云端 gateway.json 格式无效，已中止恢复")?;
    }

    if scope.include_relay_sidecars {
        validate_sidecars(bundle.relay_proxies.as_ref(), bundle.relay_features.as_ref())?;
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
            atomic_write_secret(&path, &bytes).with_context(|| format!("写入 {name} 失败"))?;
            written.push(WrittenFile { path, before, written: bytes });
            restored_items.push(name.to_string());
        }
        if let Some((baseline, record)) = sync_record {
            let path = config::config_path_in(state_dir);
            let bytes = config::config_bytes(record)?;
            let before = baseline.write_locked(&path, &bytes)?;
            written.push(WrittenFile { path, before, written: bytes });
        }
        if let Some(gateway) = prepared_gateway {
            let before = current_bytes(&backup_dir.join(GATEWAY_FILE))?;
            // 持有设置发布锁时，网关的常规非阻塞读取看不到刚写出的直连配置。
            let published = store.load().context("读取恢复后的供应商配置失败")?;
            GatewayStore::at(state_dir.join(GATEWAY_FILE))
                .restore_backup(gateway, before, &published)
                .context("写入恢复后的 gateway.json 失败")?;
            restored_items.push(GATEWAY_FILE.to_string());
        }
        Ok(())
    };
    let result = if let Some(settings) = prepared_settings {
        write
            .save_with_prepared_commit(&settings, |_| Ok(()), |_| publish_with_rollback(&backup_dir, publish))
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
