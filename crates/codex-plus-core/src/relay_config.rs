use anyhow::Context;
use fs2::FileExt;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::Digest as _;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use toml_edit::{DocumentMut, Item, Table, TableLike};

use crate::settings::{
    BackendSettings, RelayMode, RelayProfile, RelayProtocol, RelaySessionProvider, SettingsStore,
};

const RELAY_PROVIDER: &str = "custom";
const MANAGED_SESSION_PROVIDER: &str = "codex_plus_managed";
const CONFIG_WRITE_LOCK_FILE: &str = ".codex-plus-config.lock";

/// 统一锁序（全局无环）：
/// 1. `crate::official_login::native_auth_write_guard` / `native_auth_selection_write_guard`
/// 2. `SettingsStore::write_lock`（`settings.json.lock`）
/// 3. `relay_config::native_auth_write_guard`（本模块按规范化 home 路径的进程内锁 + `fs2` 跨进程文件锁）
///
/// 第 3 层绝不回取第 1 层或第 2 层，因此任何持有 `settings.json.lock` 的调用方
/// （如 `aggregate_catalog`）均可安全再获取本锁；同线程嵌套重入通过 `thread_local!`
/// 计数放行，不会自死锁。
struct HomeProcessLock {
    key: PathBuf,
    state: Arc<(Mutex<bool>, Condvar)>,
}

impl HomeProcessLock {
    fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<(Mutex<bool>, Condvar)>>> {
        static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<(Mutex<bool>, Condvar)>>>> =
            OnceLock::new();
        REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn acquire(key: &Path) -> Self {
        let state = {
            let mut map = Self::registry()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.entry(key.to_path_buf())
                .or_insert_with(|| Arc::new((Mutex::new(false), Condvar::new())))
                .clone()
        };
        let (lock, cvar) = &*state;
        let mut held = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while *held {
            held = cvar
                .wait(held)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *held = true;
        drop(held);
        Self {
            key: key.to_path_buf(),
            state,
        }
    }
}

impl Drop for HomeProcessLock {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        let mut held = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *held = false;
        cvar.notify_one();
        drop(held);
        if let Ok(mut map) = Self::registry().lock()
            && map
                .get(&self.key)
                .is_some_and(|entry| Arc::ptr_eq(entry, &self.state) && Arc::strong_count(entry) == 2)
        {
            map.remove(&self.key);
        }
    }
}

thread_local! {
    static CONFIG_WRITE_LOCK_DEPTH: RefCell<HashMap<PathBuf, usize>> =
        RefCell::new(HashMap::new());
    static OFFICIAL_NATIVE_AUTH_GUARD_DEPTH: Cell<usize> = const { Cell::new(0) };
}

pub(crate) struct ConfigWriteGuard {
    key: PathBuf,
    file: Option<File>,
    process_lock: Option<HomeProcessLock>,
}

impl Drop for ConfigWriteGuard {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = FileExt::unlock(&file);
            drop(file);
        }
        CONFIG_WRITE_LOCK_DEPTH.with(|depths| {
            let mut depths = depths.borrow_mut();
            if let Some(count) = depths.get_mut(&self.key) {
                if *count <= 1 {
                    depths.remove(&self.key);
                } else {
                    *count -= 1;
                }
            }
        });
        drop(self.process_lock.take());
    }
}

fn canonical_config_lock_key(home: &Path) -> PathBuf {
    let absolute = std::path::absolute(home).unwrap_or_else(|_| home.to_path_buf());
    std::fs::canonicalize(&absolute).unwrap_or(absolute)
}

fn open_config_lock_file(lock_path: &Path) -> anyhow::Result<File> {
    if let Ok(meta) = std::fs::symlink_metadata(lock_path) {
        anyhow::ensure!(
            !meta.file_type().is_symlink(),
            "拒绝使用符号链接作为配置锁文件：{}",
            lock_path.display()
        );
    }
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(lock_path)
        .with_context(|| format!("打开配置锁文件失败：{}", lock_path.display()))
}

/// 统一的 `config.toml` 跨进程写锁：
/// - 同一线程对同一规范化 `home` 路径可安全重入（不自死锁）；
/// - 同进程不同线程通过按路径 `HomeProcessLock` 串行；
/// - 跨进程通过 `<home>/.codex-plus-config.lock` 的 `fs2` 排他锁串行。
pub(crate) fn native_auth_write_guard(home: &Path) -> anyhow::Result<ConfigWriteGuard> {
    // 先确保目录存在再 canonicalize，避免 macOS `/var` -> `/private/var` 等软链导致
    // 外层与内层拿到不同规范化键而自死锁。
    std::fs::create_dir_all(home)?;
    let key = canonical_config_lock_key(home);
    let reentered = CONFIG_WRITE_LOCK_DEPTH.with(|depths| {
        let mut depths = depths.borrow_mut();
        if let Some(count) = depths.get_mut(&key)
            && *count > 0
        {
            *count += 1;
            true
        } else {
            false
        }
    });
    if reentered {
        return Ok(ConfigWriteGuard {
            key,
            file: None,
            process_lock: None,
        });
    }

    let process_lock = HomeProcessLock::acquire(&key);
    let lock_path = key.join(CONFIG_WRITE_LOCK_FILE);
    let file = open_config_lock_file(&lock_path)?;
    FileExt::lock_exclusive(&file).context("获取 config.toml 跨进程写锁失败")?;
    CONFIG_WRITE_LOCK_DEPTH.with(|depths| {
        depths.borrow_mut().insert(key.clone(), 1);
    });
    Ok(ConfigWriteGuard {
        key,
        file: Some(file),
        process_lock: Some(process_lock),
    })
}

pub(crate) struct ReentrantOfficialNativeAuthGuard {
    active: bool,
    _inner: Option<crate::official_login::NativeAuthWriteGuard>,
}

impl Drop for ReentrantOfficialNativeAuthGuard {
    fn drop(&mut self) {
        if self.active {
            OFFICIAL_NATIVE_AUTH_GUARD_DEPTH.with(|depth| {
                depth.set(depth.get().saturating_sub(1));
            });
        }
    }
}

/// 第 1 层 `official_login::native_auth_write_guard` 的同线程可重入包装，
/// 防止外层 apply/clear 与内层 `write_codex_live_atomic` 在默认 home 上自死锁。
pub(crate) fn reentrant_official_native_auth_write_guard(
    home: &Path,
) -> anyhow::Result<ReentrantOfficialNativeAuthGuard> {
    reentrant_native_auth_guard(home, false)
}

/// 切身份从释放虚拟登录到落盘或回滚共用发布锁。首次选择也必须排除进行中的刷新。
pub(crate) fn reentrant_native_auth_selection_guard(
    home: &Path,
) -> anyhow::Result<ReentrantOfficialNativeAuthGuard> {
    reentrant_native_auth_guard(home, true)
}

fn reentrant_native_auth_guard(
    home: &Path,
    selecting: bool,
) -> anyhow::Result<ReentrantOfficialNativeAuthGuard> {
    if !crate::native_auth::is_default_home(home) {
        return Ok(ReentrantOfficialNativeAuthGuard {
            active: false,
            _inner: None,
        });
    }
    let already_held = OFFICIAL_NATIVE_AUTH_GUARD_DEPTH.with(|depth| {
        let current = depth.get();
        if current > 0 {
            depth.set(current + 1);
            true
        } else {
            false
        }
    });
    if already_held {
        return Ok(ReentrantOfficialNativeAuthGuard {
            active: true,
            _inner: None,
        });
    }
    let inner = if selecting {
        Some(crate::official_login::native_auth_selection_write_guard()?)
    } else {
        crate::official_login::native_auth_write_guard(home)?
    };
    let active = inner.is_some();
    if active {
        OFFICIAL_NATIVE_AUTH_GUARD_DEPTH.with(|depth| depth.set(1));
    }
    Ok(ReentrantOfficialNativeAuthGuard {
        active,
        _inner: inner,
    })
}

#[derive(Clone, Copy)]
enum ManagedSessionProviderScan {
    IndexOnly,
    LegacyRollouts,
}

const LEGACY_RELAY_PROVIDERS: &[&str] = &["CodexPlusPlus", "CodexPP"];
const CC_SWITCH_MODEL_CATALOG_FILENAME: &str = "cc-switch-model-catalog.json";
const CHAT_UPSTREAM_BASE_URL_KEY: &str = "codex_plus_chat_base_url";
const PROVIDER_SPECIFIC_COMMON_ROOT_KEYS: &[&str] = &[
    "model",
    "model_provider",
    "base_url",
    "openai_base_url",
    "chatgpt_base_url",
    "model_catalog_json",
    "OPENAI_API_KEY",
    CHAT_UPSTREAM_BASE_URL_KEY,
];
const RESERVED_MODEL_PROVIDER_IDS: &[&str] = &[
    "amazon-bedrock",
    "openai",
    "ollama",
    "lmstudio",
    "oss",
    "ollama-chat",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatGptAuthStatus {
    pub authenticated: bool,
    pub source: String,
    pub account_label: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayConfigStatus {
    pub configured: bool,
    pub requires_openai_auth: bool,
    pub has_bearer_token: bool,
    pub config_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayStatus {
    pub authenticated: bool,
    pub auth_source: String,
    pub account_label: Option<String>,
    pub config_path: String,
    pub configured: bool,
    pub requires_openai_auth: bool,
    pub has_bearer_token: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayApplyResult {
    pub config_path: String,
    pub backup_path: Option<String>,
    pub configured: bool,
    #[serde(skip)]
    home: PathBuf,
    #[serde(skip)]
    changes: Vec<RelayFileChange>,
    #[serde(skip)]
    projection: Option<crate::native_auth::ProjectionChange>,
}

/// 持锁写入时记录原文和本次真正发布的字节。凭据只用于回滚，不能进入日志或 IPC。
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RelayFileChange {
    pub(crate) path: PathBuf,
    pub(crate) before: Option<Vec<u8>>,
    /// None 表示本次提交删除了文件。
    pub(crate) written: Option<Vec<u8>>,
}

impl std::fmt::Debug for RelayFileChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayFileChange").field("path", &self.path).finish_non_exhaustive()
    }
}

impl RelayFileChange {
    pub(crate) fn restore(&self) -> anyhow::Result<()> {
        let current = read_optional_bytes(&self.path)?;
        if current == self.before {
            return Ok(());
        }
        anyhow::ensure!(
            current == self.written,
            "文件已被其他程序修改，已保留当前文件和备份"
        );
        restore_optional_file(&self.path, self.before.as_deref())
    }
}

impl RelayApplyResult {
    fn from_live(home: &Path, backup_path: Option<String>, changes: Vec<RelayFileChange>) -> Self {
        let status = relay_config_status_from_home(home);
        Self {
            config_path: status.config_path,
            backup_path,
            configured: status.configured,
            home: canonical_config_lock_key(home),
            changes,
            projection: None,
        }
    }

    /// 供应商切换与保存重启共用同一写后校验。纯官方模式允许没有 custom provider。
    pub fn ensure_configured_for(self, mode: RelayMode) -> anyhow::Result<Self> {
        if mode != RelayMode::PureApi || self.configured {
            return Ok(self);
        }
        let reason = "纯 API 配置写入后未检测到完整 custom provider，请检查 config.toml 和供应商 API Key。";
        if let Err(error) = self.rollback_live() {
            anyhow::bail!("{reason}回滚实时文件时发生冲突或失败：{error}");
        }
        anyhow::bail!(reason)
    }

    /// 同步重启等待期间不能持有配置锁，失败时重新加锁，逐一核对实际写入版本。
    pub fn rollback_live(self) -> anyhow::Result<()> {
        if self.changes.is_empty() {
            return Ok(());
        }
        let _official_guard = reentrant_official_native_auth_write_guard(&self.home)?;
        let _config_guard = native_auth_write_guard(&self.home)?;
        let mut failures = Vec::new();
        let auth_path = self.home.join("auth.json");
        let config_path = self.home.join("config.toml");
        let mut config_conflict = false;
        for change in self.changes.iter().rev() {
            // 外部写入者可能基于新指针编辑了其它键。保留它正在使用的目录和闸门。
            if config_conflict && change.path.parent().is_some_and(|dir| dir.ends_with("model-catalogs")) {
                continue;
            }
            if let Err(error) = change.restore() {
                config_conflict |= change.path == config_path;
                failures.push(format!("{}：{error}", change.path.display()));
            } else if change.path == auth_path && let Some(projection) = &self.projection
                && let Err(error) = projection.restore(&crate::gateway::store::GatewayStore::default())
            {
                failures.push(format!("恢复原生登录代次失败：{error}"));
            }
        }
        anyhow::ensure!(failures.is_empty(), "{}", failures.join("；"));
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayProfileTestResult {
    pub http_status: u16,
    pub endpoint: String,
    pub response_preview: String,
    pub protocol_valid: bool,
    pub completion_status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexContextEntry {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub summary: String,
    pub toml_body: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexContextEntries {
    pub mcp_servers: Vec<CodexContextEntry>,
    pub skills: Vec<CodexContextEntry>,
    pub plugins: Vec<CodexContextEntry>,
}

pub fn default_codex_home_dir() -> PathBuf {
    crate::codex_home::default_codex_home_dir()
}

pub fn default_relay_status() -> RelayStatus {
    relay_status_from_home(&default_codex_home_dir())
}

pub fn set_codex_goals_feature_in_home(home: &Path, enabled: bool) -> anyhow::Result<()> {
    let _guard = native_auth_write_guard(home)?;
    let config_path = home.join("config.toml");
    let existing = std::fs::read_to_string(&config_path).unwrap_or_default();
    let updated = match parse_toml_document(&existing) {
        Ok(mut doc) => {
            if enabled {
                let features = table_mut_or_insert(&mut doc, "features")?;
                features["goals"] = toml_edit::value(true);
            } else if let Some(features) = table_mut_if_exists(&mut doc, "features") {
                features.remove("goals");
                if features.is_empty() {
                    doc.as_table_mut().remove("features");
                }
            }
            ensure_trailing_newline(doc.to_string())
        }
        Err(_) => set_codex_goals_feature_text_fallback(&existing, enabled),
    };
    crate::settings::atomic_write_secret(&config_path, updated.as_bytes())
}

fn set_codex_goals_feature_text_fallback(existing: &str, enabled: bool) -> String {
    let mut output: Vec<String> = Vec::new();
    let mut in_features = false;
    let mut features_header_idx: Option<usize> = None;
    let mut features_has_other_content = false;
    let mut wrote_goals = false;

    let finalize_features = |output: &mut Vec<String>,
                             header_idx: &mut Option<usize>,
                             has_other: &mut bool,
                             wrote_goals: &mut bool| {
        let Some(start) = header_idx.take() else {
            return;
        };
        if enabled {
            if !*wrote_goals {
                let mut insert_at = output.len();
                while insert_at > start + 1 && output[insert_at - 1].trim().is_empty() {
                    insert_at -= 1;
                }
                output.insert(insert_at, "goals = true".to_string());
                *wrote_goals = true;
            }
        } else if !*has_other {
            // 关闭 goals 且 [features] 中无其他键或注释时，移除空的表头与尾随空行。
            output.truncate(start);
        }
        *has_other = false;
    };

    for line in existing.lines() {
        let trimmed = line.trim();
        let is_table_header = trimmed.starts_with('[')
            && !trimmed.starts_with("[[")
            && trimmed
                .split_once('#')
                .map_or(trimmed, |(head, _)| head.trim_end())
                .ends_with(']');
        let is_array_header = trimmed.starts_with("[[");

        if is_table_header || is_array_header {
            if in_features {
                finalize_features(
                    &mut output,
                    &mut features_header_idx,
                    &mut features_has_other_content,
                    &mut wrote_goals,
                );
                in_features = false;
            }
            let header_without_comment = trimmed
                .split_once('#')
                .map_or(trimmed, |(head, _)| head.trim_end());
            if header_without_comment == "[features]" {
                in_features = true;
                features_header_idx = Some(output.len());
                features_has_other_content = false;
                output.push(line.to_string());
                continue;
            }
        }

        if in_features {
            if root_line_key(line) == Some("goals") {
                if enabled && !wrote_goals {
                    output.push("goals = true".to_string());
                    wrote_goals = true;
                }
                continue;
            }
            if !trimmed.is_empty() {
                features_has_other_content = true;
            }
        }

        output.push(line.to_string());
    }

    if in_features {
        finalize_features(
            &mut output,
            &mut features_header_idx,
            &mut features_has_other_content,
            &mut wrote_goals,
        );
    }

    let mut updated = output.join("\n").trim_end().to_string();
    if enabled && !wrote_goals {
        if !updated.is_empty() {
            updated.push_str("\n\n");
        }
        updated.push_str("[features]\ngoals = true");
    }
    ensure_trailing_newline(updated)
}

fn table_mut_or_insert<'a>(doc: &'a mut DocumentMut, key: &str) -> anyhow::Result<&'a mut Table> {
    if !doc.as_table().contains_key(key) {
        doc[key] = toml_edit::table();
    } else if let Some(inline) = doc.get(key).and_then(Item::as_inline_table).cloned() {
        doc[key] = Item::Table(inline.into_table());
    } else if doc.get(key).and_then(Item::as_table).is_none() {
        doc[key] = toml_edit::table();
    }
    doc.get_mut(key)
        .and_then(Item::as_table_mut)
        .ok_or_else(|| anyhow::anyhow!("{key} 必须是 TOML table"))
}

fn table_mut_if_exists<'a>(doc: &'a mut DocumentMut, key: &str) -> Option<&'a mut dyn TableLike> {
    doc.get_mut(key).and_then(Item::as_table_like_mut)
}

pub fn relay_status_from_home(home: &Path) -> RelayStatus {
    let auth = chatgpt_auth_status_from_home(home);
    let config = relay_config_status_from_home(home);
    RelayStatus {
        authenticated: auth.authenticated,
        auth_source: auth.source,
        account_label: auth.account_label,
        config_path: config.config_path,
        configured: config.configured,
        requires_openai_auth: config.requires_openai_auth,
        has_bearer_token: config.has_bearer_token,
    }
}

pub fn chatgpt_auth_status_from_home(home: &Path) -> ChatGptAuthStatus {
    let auth_path = home.join("auth.json");
    if let Some(account_label) = auth_json_chatgpt_account_label(&auth_path) {
        return ChatGptAuthStatus {
            authenticated: true,
            source: auth_path.to_string_lossy().to_string(),
            account_label,
            message: "已通过 auth.json 和 config.toml 检测到 ChatGPT 登录。".to_string(),
        };
    }

    ChatGptAuthStatus {
        authenticated: false,
        source: String::new(),
        account_label: None,
        message: "未检测到 ChatGPT 登录账号。".to_string(),
    }
}

pub fn relay_config_status_from_home(home: &Path) -> RelayConfigStatus {
    let config_path = home.join("config.toml");
    let contents = std::fs::read_to_string(&config_path).unwrap_or_default();
    let auth_contents = std::fs::read_to_string(home.join("auth.json")).unwrap_or_default();
    let has_auth_api_key = codex_auth_api_key(&auth_contents).is_some();
    let root_provider = root_key_string(&contents, "model_provider");
    let provider = root_provider.as_ref().and_then(|provider| {
        let active = table_values(&contents, &format!("model_providers.{provider}"));
        if provider != "openai" {
            return active;
        }

        if active
            .as_ref()
            .is_some_and(|values| provider_values_are_configured(values, has_auth_api_key))
        {
            return active;
        }

        let uses_managed_openai_identity = root_key_string(&contents, OPENAI_BASE_URL_KEY)
            .is_some_and(|value| crate::protocol_proxy::is_managed_protocol_proxy_base_url(&value));
        if !uses_managed_openai_identity {
            return active;
        }

        table_values(&contents, &format!("model_providers.{RELAY_PROVIDER}"))
            .filter(|values| provider_values_are_configured(values, has_auth_api_key))
            .or(active)
    });
    let requires_openai_auth = provider
        .as_ref()
        .and_then(|values| values.get("requires_openai_auth"))
        .map(|value| value.trim() == "true")
        .unwrap_or(false);
    let has_bearer_token = provider
        .as_ref()
        .and_then(|values| values.get("experimental_bearer_token"))
        .map(|value| unquote_toml_string(value).trim().to_string())
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    let has_base_url = provider
        .as_ref()
        .and_then(|values| values.get("base_url"))
        .map(|value| !unquote_toml_string(value).trim().is_empty())
        .unwrap_or(false);
    RelayConfigStatus {
        configured: root_provider.is_some()
            && (has_bearer_token || has_auth_api_key)
            && has_base_url,
        requires_openai_auth,
        has_bearer_token,
        config_path: config_path.to_string_lossy().to_string(),
    }
}

fn provider_values_are_configured(
    values: &HashMap<String, String>,
    has_auth_api_key: bool,
) -> bool {
    let has_base_url = values
        .get("base_url")
        .is_some_and(|value| !unquote_toml_string(value).trim().is_empty());
    let has_bearer_token = values
        .get("experimental_bearer_token")
        .is_some_and(|value| !unquote_toml_string(value).trim().is_empty());
    has_base_url && (has_bearer_token || has_auth_api_key)
}

pub fn responses_proxy_configured_in_home(home: &Path) -> bool {
    let contents = match std::fs::read_to_string(home.join("config.toml")) {
        Ok(contents) => contents,
        Err(_) => return false,
    };
    provider_string_from_config(&contents, "base_url").as_deref()
        == Some(
            crate::protocol_proxy::local_responses_proxy_base_url(
                crate::protocol_proxy::protocol_proxy_port(),
            )
            .as_str(),
        )
}

/// live `config.toml` 是否把 Codex 请求指向本机协议代理。
///
/// 覆盖两种形态：
/// - 普通中转：活动 provider 的 `model_providers.<id>.base_url` 是本机代理地址；
/// - 官方会话身份（Remote Control / 官方 + API 混合）：根键 `openai_base_url`
///   指向本机代理。
///
/// 只认活动 provider，避免配置里残留的其它 provider 造成误判。管理器据此判断
/// 「Codex 即使不经过 Codex++ 启动也会把请求发给本地代理」，从而决定是否常驻
/// 本地 helper。
pub fn live_config_uses_managed_protocol_proxy_in_home(home: &Path) -> bool {
    let contents = match std::fs::read_to_string(home.join("config.toml")) {
        Ok(contents) => contents,
        Err(_) => return false,
    };
    live_config_contents_use_managed_protocol_proxy(&contents)
}

fn live_config_contents_use_managed_protocol_proxy(contents: &str) -> bool {
    if root_key_string(contents, OPENAI_BASE_URL_KEY)
        .is_some_and(|value| crate::protocol_proxy::is_managed_protocol_proxy_base_url(&value))
    {
        return true;
    }
    let Ok(doc) = parse_toml_document(contents) else {
        return false;
    };
    let Some(provider_id) = active_provider_id(&doc) else {
        return false;
    };
    doc.get("model_providers")
        .and_then(Item::as_table)
        .and_then(|providers| providers.get(&provider_id))
        .and_then(Item::as_table)
        .and_then(|provider| provider.get("base_url"))
        .and_then(Item::as_str)
        .is_some_and(|value| crate::protocol_proxy::is_managed_protocol_proxy_base_url(value))
}

pub fn ensure_active_protocol_proxy_config_in_home(
    home: &Path,
    settings: &BackendSettings,
) -> anyhow::Result<bool> {
    // 总开关只约束配置接管；已有代理服务是否继续运行由启动器另行决定。
    if !settings.relay_profiles_enabled {
        return Ok(false);
    }
    let profile = settings.active_relay_profile();
    let known_managed = managed_proxy_base_urls_for_profile(&profile);
    let transport_uses_proxy = settings.active_relay_transport_uses_protocol_proxy();
    let openai_identity_uses_proxy = settings.active_relay_session_provider()
        == RelaySessionProvider::Openai
        || (profile.relay_mode == crate::settings::RelayMode::Official
            && profile.official_mix_api_key);

    let config_path = home.join("config.toml");
    if !home.exists() && !transport_uses_proxy && !openai_identity_uses_proxy {
        return Ok(false);
    }
    let _guard = if home.exists() {
        Some(native_auth_write_guard(home)?)
    } else {
        None
    };
    let existing = match std::fs::read_to_string(&config_path) {
        Ok(existing) => existing,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && !transport_uses_proxy
                && !openai_identity_uses_proxy =>
        {
            return Ok(false);
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("读取 {} 失败", config_path.display()));
        }
    };
    let mut doc = parse_toml_document(&existing)?;
    let managed = managed_openai_base_url();
    let mut changed = false;
    let session_provider_id = active_session_provider_id(&doc);
    let transport_provider_id = if session_provider_id == "openai" {
        RELAY_PROVIDER.to_string()
    } else {
        active_or_default_provider_id(&doc)
    };

    // Existing configs can retain the built-in OpenAI display name after an
    // upgrade. Codex uses that name to enable remote compaction v2, which
    // third-party relays do not implement, so repair it before launch.
    let provider_name_needs_repair = session_provider_id != "openai"
        && doc
            .get("model_providers")
            .and_then(Item::as_table)
            .and_then(|providers| providers.get(&transport_provider_id))
            .and_then(Item::as_table)
            .and_then(|provider| provider.get("name"))
            .and_then(Item::as_str)
            .map(str::trim)
            == Some("OpenAI");
    if provider_name_needs_repair {
        let provider = doc
            .get_mut("model_providers")
            .and_then(Item::as_table_mut)
            .and_then(|providers| providers.get_mut(&transport_provider_id))
            .and_then(Item::as_table_mut)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "活动 provider 需要修复 model_providers.{transport_provider_id}.name"
                )
            })?;
        // 优先换成供应商显示名（issue #192），显示名不可用时退回 provider id。
        let repaired_name =
            codex_provider_display_name(&profile).unwrap_or_else(|| transport_provider_id.clone());
        provider["name"] = toml_edit::value(repaired_name);
        changed = true;
    }

    if transport_uses_proxy {
        // 启动器可能拿着网关恢复前的直连设置快照进入这里。若磁盘上的活动配置
        // 已经恢复成 Codex++ 网关入口，保留它，避免把 `/gw/codex/v1` 再覆盖成
        // 旧直连配置需要的本地协议代理 `/v1`（#4077）。只在同时带有托管网关
        // 模型目录时保护，用户手写的其它本地地址仍按原规则处理。
        let has_live_gateway_catalog = doc
            .get("model_catalog_json")
            .and_then(Item::as_str)
            .is_some_and(|path| {
                path.replace('\\', "/")
                    .ends_with("model-catalogs/codex-plus-gateway.json")
            });
        let provider = doc
            .get_mut("model_providers")
            .and_then(Item::as_table_mut)
            .and_then(|providers| providers.get_mut(&transport_provider_id))
            .and_then(Item::as_table_mut)
            .ok_or_else(|| {
                anyhow::anyhow!("活动协议代理需要现有 model_providers.{transport_provider_id} 配置")
            })?;
        let current = provider
            .get("base_url")
            .and_then(Item::as_str)
            .map(str::trim);
        let live_gateway_config = current.is_some_and(is_managed_codex_gateway_url)
            && has_live_gateway_catalog;
        if current != Some(managed.as_str()) && !live_gateway_config {
            provider["base_url"] = toml_edit::value(managed.as_str());
            changed = true;
        }
    }

    if openai_identity_uses_proxy {
        let before = doc
            .get(OPENAI_BASE_URL_KEY)
            .and_then(Item::as_str)
            .map(str::trim)
            .map(ToString::to_string);
        update_remote_control_openai_base_url_with_known(&mut doc, true, managed.clone(), &known_managed);
        let after = doc
            .get(OPENAI_BASE_URL_KEY)
            .and_then(Item::as_str)
            .map(str::trim)
            .map(ToString::to_string);
        changed |= before != after;
    }

    if settings.active_relay_id != crate::gateway::apply::CODEX_GATEWAY_RELAY_ID {
        changed |= sync_managed_session_provider(&mut doc, false);
    }

    if !changed {
        return Ok(false);
    }
    crate::settings::atomic_write_secret(
        &config_path,
        ensure_trailing_newline(doc.to_string()).as_bytes(),
    )?;
    Ok(true)
}

// 新版桌面端在主进程 RPC 内恢复会话，不一定经过渲染层的请求补丁。
// 为旧会话保留可解析的 provider，传输始终跟随当前生效配置，不保留旧代理端口或 Key。
fn sync_managed_session_provider(doc: &mut DocumentMut, needed: bool) -> bool {
    if !needed
        && doc
            .get("model_providers")
            .and_then(|providers| providers.get(MANAGED_SESSION_PROVIDER))
            .is_none()
    {
        return false;
    }
    let active = match doc.get("model_provider") {
        None => "openai",
        Some(item) => match item.as_str().map(str::trim).filter(|id| !id.is_empty()) {
            Some(id) => id,
            None => return remove_managed_session_provider(doc),
        },
    }
    .to_string();
    if active == MANAGED_SESSION_PROVIDER {
        return false;
    }
    if doc
        .get("model_providers")
        .is_some_and(|providers| !providers.is_table_like())
    {
        return false;
    }
    let mut provider = doc
        .get("model_providers")
        .and_then(|providers| providers.get(&active))
        .filter(|provider| provider.is_table_like())
        .cloned();
    if active == "openai" {
        // 内置 openai 不接受同名表覆盖；别名也不能继承该表里的残留凭据。
        let mut builtin = Table::new();
        builtin["name"] = toml_edit::value("OpenAI");
        builtin["wire_api"] = toml_edit::value("responses");
        builtin["requires_openai_auth"] = toml_edit::value(true);
        provider = Some(Item::Table(builtin));
    }
    let Some(mut provider) = provider else {
        return remove_managed_session_provider(doc);
    };
    if let Some(inline) = provider.as_inline_table().cloned() {
        provider = Item::Table(inline.into_table());
    }
    // openai_base_url 是内置 OpenAI provider 的实际传输覆盖。
    if active == "openai" {
        if let Some(url) = doc.get(OPENAI_BASE_URL_KEY).and_then(Item::as_str) {
            provider["base_url"] = toml_edit::value(url);
        }
        // 当 active == "openai" 且托管的 [model_providers.custom] 指向本地网关/代理并显式启用了
        // supports_websockets = true 时，同步到 [model_providers.codex_plus_managed]（不影响 official_http）。
        let propagate_ws = doc
            .get("model_providers")
            .and_then(|providers| providers.get(RELAY_PROVIDER))
            .and_then(Item::as_table_like)
            .is_some_and(|custom| {
                custom.get("supports_websockets").and_then(Item::as_bool) == Some(true)
                    && custom
                        .get("base_url")
                        .and_then(Item::as_str)
                        .is_some_and(is_local_codex_gateway_or_proxy_url)
            });
        if propagate_ws {
            provider["supports_websockets"] = toml_edit::value(true);
        }
    }
    if doc
        .get("model_providers")
        .and_then(|providers| providers.get(MANAGED_SESSION_PROVIDER))
        .is_some_and(|existing| existing.to_string() == provider.to_string())
    {
        return false;
    }
    if doc.get("model_providers").is_none() {
        doc["model_providers"] = toml_edit::table();
    } else if let Some(inline) = doc["model_providers"].as_inline_table().cloned() {
        doc["model_providers"] = Item::Table(inline.into_table());
    }
    doc["model_providers"][MANAGED_SESSION_PROVIDER] = provider;
    true
}

fn remove_managed_session_provider(doc: &mut DocumentMut) -> bool {
    doc.get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
        .and_then(|providers| providers.remove(MANAGED_SESSION_PROVIDER))
        .is_some()
}

fn managed_session_provider_needed(home: &Path, scan: ManagedSessionProviderScan) -> bool {
    let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    crate::codex_sqlite::codex_session_db_paths_from_home(&home)
        .iter()
        .any(|path| managed_session_provider_needed_in_db(path, &home, scan))
}

fn managed_session_provider_needed_in_db(
    path: &Path,
    home: &Path,
    scan: ManagedSessionProviderScan,
) -> bool {
    let Ok(connection) =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return false;
    };
    if connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM threads WHERE model_provider = ?1)",
            [MANAGED_SESSION_PROVIDER],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
    {
        return true;
    }

    if matches!(scan, ManagedSessionProviderScan::IndexOnly) {
        return false;
    }

    // 旧版修复流程可能已经把 state_5.sqlite 中的 provider 改成 custom，
    // 但原始 rollout 的 session_meta 仍保留 codex_plus_managed。原生
    // thread/resume 读取的是这份历史身份，不能只依赖当前索引中的 provider。
    let mut statement = match connection.prepare(
        "SELECT rollout_path FROM threads WHERE rollout_path IS NOT NULL AND rollout_path <> ''",
    ) {
        Ok(statement) => statement,
        Err(_) => return false,
    };
    let paths = statement.query_map([], |row| row.get::<_, String>(0));
    let Ok(paths) = paths else {
        return false;
    };
    paths.flatten().any(|raw| {
        managed_rollout_path(home, Path::new(&raw))
            .is_some_and(|path| rollout_declares_managed_provider(&path))
    })
}

fn managed_rollout_path(home: &Path, raw: &Path) -> Option<std::path::PathBuf> {
    let home = home.canonicalize().ok()?;
    let raw = raw.to_string_lossy();
    let raw = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let path = Path::new(raw);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        home.join(path)
    };
    let path = path.canonicalize().ok()?;
    if !path_is_within(&home, &path) {
        return None;
    }
    Some(path)
}

fn path_is_within(root: &Path, candidate: &Path) -> bool {
    if candidate.strip_prefix(root).is_ok() {
        return true;
    }
    #[cfg(windows)]
    {
        fn normalized(path: &Path) -> String {
            let text = path.to_string_lossy().replace('/', "\\");
            let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
            text.trim_end_matches('\\').to_ascii_lowercase()
        }
        let root = normalized(root);
        let candidate = normalized(candidate);
        candidate == root || candidate.starts_with(&(root + "\\"))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn rollout_declares_managed_provider(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    use std::io::BufRead;
    std::io::BufReader::new(file)
        .lines()
        .take(8)
        .flatten()
        .find_map(|line| {
            let value = serde_json::from_str::<Value>(&line).ok()?;
            (value.get("type").and_then(Value::as_str) == Some("session_meta"))
                .then(|| {
                    value
                        .get("payload")
                        .and_then(|payload| payload.get("model_provider"))
                        .and_then(Value::as_str)
                        .map(|provider| provider == MANAGED_SESSION_PROVIDER)
                })
                .flatten()
        })
        .unwrap_or(false)
}

pub fn ensure_managed_session_provider_in_home(
    home: &Path,
    settings: &BackendSettings,
) -> anyhow::Result<bool> {
    if !settings.relay_profiles_enabled
        || settings.active_relay_id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
    {
        return Ok(false);
    }
    repair_managed_session_provider_in_home(home, ManagedSessionProviderScan::IndexOnly, None)
}

fn repair_managed_session_provider_in_home(
    home: &Path,
    scan: ManagedSessionProviderScan,
    changes: Option<&mut Vec<RelayFileChange>>,
) -> anyhow::Result<bool> {
    if !home.exists() {
        return Ok(false);
    }
    let _guard = native_auth_write_guard(home)?;
    let path = home.join("config.toml");
    let before = read_optional_bytes(&path)?;
    let text = read_optional_text(&path)?;
    let mut doc = parse_toml_document(&text)?;
    let has_managed = doc
        .get("model_providers")
        .and_then(|providers| providers.get(MANAGED_SESSION_PROVIDER))
        .is_some();
    if !sync_managed_session_provider(
        &mut doc,
        !has_managed && managed_session_provider_needed(home, scan),
    ) {
        return Ok(false);
    }
    create_live_backup(home, before.as_deref(), None)?;
    let written = ensure_trailing_newline(doc.to_string()).into_bytes();
    if read_optional_bytes(&path)? != before {
        anyhow::bail!("Codex 配置已被其他窗口更新，请重试");
    }
    crate::settings::atomic_write_secret(&path, &written)?;
    if let Some(changes) = changes {
        let path = _guard.key.join("config.toml");
        // 同一次切换可能先应用供应商、再补一次历史会话映射。回滚只认最后发布的版本。
        if let Some(previous) = changes.iter_mut().find(|change| change.path == path) {
            if before != previous.written {
                previous.before = before;
            }
            previous.written = Some(written);
        } else {
            changes.push(RelayFileChange {
                path,
                before,
                written: Some(written),
            });
        }
    }
    Ok(true)
}

pub fn apply_relay_config_to_home(
    home: &Path,
    base_url: &str,
    bearer_token: &str,
) -> anyhow::Result<RelayApplyResult> {
    apply_relay_config_to_home_with_protocol(
        home,
        base_url,
        bearer_token,
        RelayProtocol::Responses,
        crate::protocol_proxy::protocol_proxy_port(),
    )
}

pub fn apply_relay_config_to_home_with_protocol(
    home: &Path,
    base_url: &str,
    bearer_token: &str,
    protocol: RelayProtocol,
    proxy_port: u16,
) -> anyhow::Result<RelayApplyResult> {
    apply_relay_config_to_home_with_session_provider(
        home,
        base_url,
        bearer_token,
        protocol,
        proxy_port,
        RelaySessionProvider::Custom,
    )
}

/// 解析"要不要把默认成员的官方登录同步进 Codex"，以及要写进去的凭据。
///
/// 返回 `None` 表示本次切换不碰 Token 段（开关关着、不是聚合、或刚升级还没设置过）；
/// 返回 `Some(contents)` 是要同步的 auth.json 片段；`Some("")` 表示开关开着
/// 但默认成员没有可用的官方登录凭据，此时要顺手清掉 live 里残留的登录态。
pub(crate) fn resolve_synced_chatgpt_tokens_with_settings(
    profile: &RelayProfile,
    settings: Option<&BackendSettings>,
) -> SyncedChatgptTokens {
    if profile.relay_mode != crate::settings::RelayMode::Aggregate {
        return None;
    }
    let loaded;
    let settings = match settings {
        Some(settings) => settings,
        None => {
            let Ok(disk) = crate::settings::SettingsStore::default().load() else {
                return None;
            };
            loaded = disk;
            &loaded
        }
    };
    if settings.native_auth_selection.is_some() {
        return None;
    }
    let aggregate = settings
        .aggregate_relay_profiles
        .iter()
        .find(|aggregate| aggregate.id == profile.id)?;
    if !aggregate.sync_default_member_login {
        return None;
    }
    let default_relay_id = aggregate.default_relay_id.trim();
    if default_relay_id.is_empty() {
        return Some(String::new());
    }
    let Some(member) = settings
        .relay_profiles
        .iter()
        .find(|relay| relay.id == default_relay_id)
    else {
        return Some(String::new());
    };
    // 只有"纯官方登录"成员才有可写的 ChatGPT 凭据；带 URL/Key 的官方混入走 API 通道。
    // 拿不到凭据时返回空串：调用方据此清掉 live 里可能残留的、已经不参与聚合的登录态。
    if !crate::official_login::is_official_login_profile(member) {
        return Some(String::new());
    }
    Some(member.auth_contents.clone())
}

/// 聚合是否会把默认成员的 ChatGPT 登录同步进 Codex（开关开着且成员确有可用凭据）。
fn aggregate_syncs_member_login_with_settings(
    profile: &RelayProfile,
    settings: Option<&BackendSettings>,
) -> bool {
    resolve_synced_chatgpt_tokens_with_settings(profile, settings).is_some_and(|contents| {
        !crate::official_login::chatgpt_account_id_from_auth_contents(&contents).is_empty()
    })
}

pub fn apply_relay_config_to_home_with_session_provider(
    home: &Path,
    base_url: &str,
    bearer_token: &str,
    protocol: RelayProtocol,
    proxy_port: u16,
    session_provider: RelaySessionProvider,
) -> anyhow::Result<RelayApplyResult> {
    let base_url = base_url.trim();
    if base_url.is_empty() {
        anyhow::bail!("中转 Base URL 不能为空");
    }
    let bearer_token = bearer_token.trim();
    if bearer_token.is_empty() {
        anyhow::bail!("中转 Key 不能为空");
    }
    if session_provider == RelaySessionProvider::Openai && protocol != RelayProtocol::Responses {
        anyhow::bail!("OpenAI 会话身份仅支持 Responses API");
    }
    let _official_guard = reentrant_official_native_auth_write_guard(home)?;
    let _config_guard = native_auth_write_guard(home)?;
    let codex_base_url = codex_base_url_for_protocol(base_url, protocol, proxy_port);
    let updated = upsert_model_provider_config_with_session_provider(
        "",
        &codex_base_url,
        bearer_token,
        true,
        session_provider,
    )?;
    // 保留 live auth.json 里已有的其它凭据（尤其是官方 OAuth `tokens`）：
    // 整体覆盖成只含代理 Key 的 JSON 会清掉登录态，重启后 Codex 退回登录页
    // （issue #1604 / PR #1813 的数据完整性风险）。
    let auth_contents = auth_contents_with_proxy_key(home, "", bearer_token, None)?;
    write_codex_live_atomic(home, Some(&updated), Some(auth_contents.as_bytes()))
}

pub fn apply_pure_api_config_to_home(
    home: &Path,
    base_url: &str,
    bearer_token: &str,
) -> anyhow::Result<RelayApplyResult> {
    apply_pure_api_config_to_home_with_protocol(
        home,
        base_url,
        bearer_token,
        RelayProtocol::Responses,
        crate::protocol_proxy::protocol_proxy_port(),
    )
}

pub fn apply_relay_files_to_home(
    home: &Path,
    config_contents: &str,
    auth_contents: &str,
) -> anyhow::Result<RelayApplyResult> {
    apply_relay_files_to_home_with_settings(home, config_contents, auth_contents, None)
}

fn apply_relay_files_to_home_with_settings(
    home: &Path,
    config_contents: &str,
    auth_contents: &str,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<RelayApplyResult> {
    if config_contents.trim().is_empty() {
        anyhow::bail!("config.toml 内容不能为空");
    }
    let _official_guard = reentrant_official_native_auth_write_guard(home)?;
    let _config_guard = native_auth_write_guard(home)?;

    write_codex_live_atomic_with_settings(
        home,
        Some(config_contents),
        Some(auth_contents.as_bytes()),
        settings,
    )
}

pub fn apply_relay_files_to_home_with_common(
    home: &Path,
    config_contents: &str,
    auth_contents: &str,
    common_config_contents: &str,
) -> anyhow::Result<RelayApplyResult> {
    let config_contents = merge_common_config_into_config(config_contents, common_config_contents)?;
    apply_relay_files_to_home(home, &config_contents, auth_contents)
}

pub fn apply_relay_files_to_home_with_context(
    home: &Path,
    config_contents: &str,
    auth_contents: &str,
    common_config_contents: &str,
    context_window: &str,
    auto_compact_limit: &str,
) -> anyhow::Result<RelayApplyResult> {
    let _official_guard = reentrant_official_native_auth_write_guard(home)?;
    let _config_guard = native_auth_write_guard(home)?;
    let selected_common = prepare_common_config_for_apply(common_config_contents)?;
    let config_with_common = merge_common_config_into_config(config_contents, &selected_common)?;
    let config_with_common =
        preserve_unmanaged_live_context_entries(home, &config_with_common, common_config_contents)?;
    let config_with_limits =
        apply_context_limits_to_config(&config_with_common, context_window, auto_compact_limit)?;
    apply_relay_files_to_home(home, &config_with_limits, auth_contents)
}

pub fn apply_relay_profile_files_to_home_with_context(
    home: &Path,
    profile: &RelayProfile,
    common_config_contents: &str,
) -> anyhow::Result<RelayApplyResult> {
    apply_relay_profile_files_to_home_with_context_and_settings(
        home,
        profile,
        common_config_contents,
        None,
    )
}

pub fn apply_relay_profile_files_to_home_with_context_and_settings(
    home: &Path,
    profile: &RelayProfile,
    common_config_contents: &str,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<RelayApplyResult> {
    let _official_guard = reentrant_official_native_auth_write_guard(home)?;
    let _config_guard = native_auth_write_guard(home)?;
    let selected_common = if profile.use_common_config {
        prepare_common_config_for_apply(common_config_contents)?
    } else {
        String::new()
    };
    let profile_config = complete_relay_profile_config_with_proxy_port_and_settings(
        profile,
        crate::protocol_proxy::protocol_proxy_port(),
        settings,
    )?;
    let config_with_common = merge_common_config_into_config(&profile_config, &selected_common)?;
    let config_with_common = apply_aggregate_memory_models_to_config_text_with_settings(
        profile,
        &config_with_common,
        settings,
    )?;
    let config_with_common =
        preserve_unmanaged_live_context_entries(home, &config_with_common, common_config_contents)?;
    let config_with_limits = apply_context_limits_to_config(
        &config_with_common,
        &profile.context_window,
        &profile.auto_compact_limit,
    )?;
    with_model_catalog_rollback(|changes| {
        let config_with_catalog = apply_model_catalog_to_config_with_settings(
            home,
            profile,
            &config_with_limits,
            settings,
            changes,
        )?;
        let compatible_config =
            apply_deepseek_responses_compatibility(profile, &config_with_catalog)?;
        // 聚合 profile 的快照里没有凭据，必须现生成一份含代理 token 的合法 JSON，
        // 否则会把 auth.json 写成空文件（issue #1604）。
        let auth_contents = if profile.relay_mode == crate::settings::RelayMode::Aggregate {
            auth_contents_with_proxy_key(
                home,
                &profile.auth_contents,
                &relay_profile_api_key(profile),
                None,
            )?
        } else {
            profile.auth_contents.clone()
        };
        apply_relay_files_to_home_with_settings(home, &compatible_config, &auth_contents, settings)
    })
}

/// issue #2264：用户未声明默认模型时，重启后 Codex 会把默认 model 回落到
/// model_list 第一条，目标模式任务自动继续时被静默换模型。这里在 apply 时把
/// 未归档目标任务的持久化模型注入 profile.model（config_contents 不动），使
/// 回落链变为 profile.model → 目标任务模型 → model_list 第一条。
/// 显式配置了默认模型的用户不受影响——唯一的例外是值恰好等于 model_list
/// 第一条的存量污染（旧版把第一条写进 config.toml 后被 backfill 固化进
/// profile，并非用户显式意图），此时目标任务对齐优先。
fn align_profile_model_with_active_goal_thread(home: &Path, profile: &RelayProfile) -> RelayProfile {
    if profile.model_list.trim().is_empty() {
        return profile.clone();
    }
    let Some(goal_model) = crate::codex_sqlite::latest_unarchived_goal_thread_model(home)
        .and_then(|model| sanitize_relay_model_name(&model))
    else {
        return profile.clone();
    };
    if !gateway_goal_model_available(profile, &goal_model) {
        return profile.clone();
    }
    let declared = relay_profile_model(profile).trim().to_string();
    if !declared.is_empty() && declared != model_list_head(profile) && declared != goal_model {
        return profile.clone();
    }
    // issue #3441：这次 apply 带着用户明确选择的模型（写进 profile.model 字段、
    // 与 live 根 model 不同）时，即使它恰好等于 model_list 第一条，也不得被目标
    // 任务对齐拉回旧模型——否则切到列表第一条后请求仍走旧模型。显式意图只认
    // profile.model 字段；config_contents 里的根 model = 是工具写入区（#1097/
    // #2264 的固化污染都在那里），不作为显式切换的依据。live 根 model 为空
    // （尚无 config.toml）时同样没有「切换前的旧状态」，维持 #2264 对齐。
    let explicit = profile.model.trim();
    if !explicit.is_empty()
        && !live_root_model(home).trim().is_empty()
        && explicit != goal_model
        && explicit != live_root_model(home)
    {
        return profile.clone();
    }
    let mut next = profile.clone();
    next.model = goal_model;
    // config_contents 里的工具写入 model 行会盖过注入的 profile.model
    // （relay_profile_model 是 config 优先），需要剥掉让注入生效。
    next.config_contents =
        strip_tool_written_model_from_config(home, profile, &next.config_contents);
    next
}

fn gateway_goal_model_available(profile: &RelayProfile, model: &str) -> bool {
    if profile.id != crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
        || !model.get(..crate::gateway::store::GROUP_MODEL_PREFIX.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(crate::gateway::store::GROUP_MODEL_PREFIX))
    {
        return true;
    }
    profile.model_list.split(['\r', '\n', ',']).any(|item| {
        crate::model_suffix::parse_model_suffix(item).0.eq_ignore_ascii_case(model)
    })
}

/// model_list 第一条（剥 catalog 后缀），与写入 config.toml 时的隐式默认一致。
fn model_list_head(profile: &RelayProfile) -> String {
    profile
        .model_list
        .split(['\r', '\n', ','])
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(|first| crate::model_suffix::parse_model_suffix(first).0)
        .unwrap_or_default()
}

/// issue #2264：config.toml 根部的 `model =` 可能是工具写入的隐式默认——
/// model_list 第一条，或目标任务对齐值——而非用户显式意图。backfill 时这类
/// 值不得固化进 profile（config_contents / profile.model），否则会反过来挡住
/// 后续的目标任务对齐，模型漂移重现。值与当前目标任务模型相等时视为工具
/// 写入是安全的：apply 每次都会按最新目标模型重新注入，不需要 backfill 保存。
fn live_model_is_tool_written(home: &Path, profile: &RelayProfile, model: &str) -> bool {
    if profile.relay_mode == RelayMode::Official && !profile.official_mix_api_key {
        return false;
    }
    let model = model.trim();
    if model.is_empty() {
        return false;
    }
    if model == model_list_head(profile) {
        return true;
    }
    crate::codex_sqlite::latest_unarchived_goal_thread_model(home)
        .map(|goal_model| goal_model.trim() == model)
        .unwrap_or(false)
}

/// backfill 场景下剥掉 config 文本里工具写入的隐式默认 `model =` 根键。
fn strip_tool_written_model_from_config(
    home: &Path,
    profile: &RelayProfile,
    config_text: &str,
) -> String {
    let Some(model) = root_key_string(config_text, "model") else {
        return config_text.to_string();
    };
    if !live_model_is_tool_written(home, profile, &model) {
        return config_text.to_string();
    }
    match parse_toml_document(config_text) {
        Ok(mut doc) => {
            doc.as_table_mut().remove("model");
            normalize_optional_toml(doc)
        }
        Err(_) => config_text.to_string(),
    }
}

/// issue #2264：重启链路上的模型漂移修复点。launcher 启动时不重放完整 apply
/// （避免覆盖 Codex 在 UI 选择后回写的 live 值），但 config.toml 里若还是
/// 「工具写入的隐式默认」——为空、等于 profile 模板声明值、或等于 model_list
/// 第一条——且存在未归档目标任务，就把根 model 改写为目标任务模型。返回是否
/// 发生了改写。用户/Codex 回写的 live 值不属于工具写入集合，一律保留。
pub fn align_live_config_model_with_goal_thread(
    home: &Path,
    profile: &RelayProfile,
) -> anyhow::Result<bool> {
    let config_path = home.join("config.toml");
    if !config_path.exists() {
        return Ok(false);
    }
    let _guard = native_auth_write_guard(home)?;
    let Ok(text) = std::fs::read_to_string(&config_path) else {
        return Ok(false);
    };
    let live_model = root_key_string(&text, "model").unwrap_or_default();
    let live = live_model.trim();
    let declared = relay_profile_model(profile).trim().to_string();
    let head = model_list_head(profile);
    if !live.is_empty() && live != declared && live != head {
        return Ok(false);
    }
    let Some(goal_model) = crate::codex_sqlite::latest_unarchived_goal_thread_model(home)
        .and_then(|model| sanitize_relay_model_name(&model))
    else {
        return Ok(false);
    };
    if !gateway_goal_model_available(profile, &goal_model) {
        return Ok(false);
    }
    if goal_model == live {
        return Ok(false);
    }
    // issue #3441：待迁移记录说明用户刚把默认模型明确切到 pending.to。live 与
    // 之一致时，这次启动不得再用目标任务模型把它拉回旧模型（否则切到
    // model_list 第一条后，重启又请求旧模型）。记录随后由
    // apply_pending_thread_model_migration 消费，启动器必须先跑这里再消费。
    let pending_migration_to = crate::codex_sqlite::peek_pending_thread_model_migration_to(home);
    if pending_migration_to.is_some_and(|to| to == live) {
        return Ok(false);
    }
    let mut doc = parse_toml_document(&text)?;
    doc["model"] = toml_edit::value(goal_model.as_str());
    crate::settings::atomic_write_secret(&config_path, doc.to_string().as_bytes())?;
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "launcher.goal_thread_model_aligned",
        serde_json::json!({
            "from": live,
            "to": goal_model,
        }),
    );
    Ok(true)
}

pub fn apply_relay_profile_to_home_with_switch_rules(
    home: &Path,
    profile: &RelayProfile,
    common_config_contents: &str,
) -> anyhow::Result<RelayApplyResult> {
    apply_relay_profile_to_home_with_switch_rules_and_proxy_port(
        home,
        profile,
        common_config_contents,
        crate::protocol_proxy::protocol_proxy_port(),
    )
}

/// 全局保留偏好由调用者显式传入；旧入口保持默认关闭。
pub fn apply_relay_profile_with_preservation(
    home: &Path,
    profile: &RelayProfile,
    common: &str,
    proxy_port: u16,
    preserve_nonprovider: bool,
) -> anyhow::Result<RelayApplyResult> {
    apply_relay_profile_with_preservation_and_settings(
        home,
        profile,
        common,
        proxy_port,
        preserve_nonprovider,
        None,
    )
}

pub fn apply_relay_profile_with_preservation_and_settings(
    home: &Path,
    profile: &RelayProfile,
    common: &str,
    proxy_port: u16,
    preserve_nonprovider: bool,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<RelayApplyResult> {
    if !preserve_nonprovider {
        return apply_relay_profile_to_home_with_switch_rules_and_settings(
            home, profile, common, proxy_port, settings,
        );
    }
    let _official_guard = reentrant_official_native_auth_write_guard(home)?;
    let _config_guard = native_auth_write_guard(home)?;
    let mut effective = profile.clone();
    let config = if profile.use_common_config {
        merge_common_config_into_config(&profile.config_contents, &prepare_common_config_for_apply(common)?)?
    } else { profile.config_contents.clone() };
    effective.config_contents = preserve_live_nonprovider_settings(home, &config)?;
    effective.use_common_config = false;
    apply_relay_profile_to_home_with_switch_rules_and_settings(
        home, &effective, common, proxy_port, settings,
    )
}

/// 多开管理器和独立 worker 必须按相同锁序读、改、回滚实例配置和登录文件。
pub fn with_isolated_instance_config_lock<T>(
    home: &Path,
    operation: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let _official_guard = reentrant_official_native_auth_write_guard(home)?;
    let _config_guard = native_auth_write_guard(home)?;
    operation()
}

/// 多开实例专用（issue #2794）：把纯 API 供应商整理成「只用供应商 Key」的形态。
///
/// 主实例切到纯 API 时会保留 live 的 ChatGPT 登录态（#2173，CUA 插件靠它），profile
/// 快照里也可能留着从官方 profile 改过来时的 `tokens` / `auth_mode`。这些原样写进多开
/// 实例的 auth.json，实例就以官方账号登录；会话身份为 `openai` 时 `openai_base_url`
/// 指向的还是主进程的本地代理（端口按主进程算），主进程按它自己的官方登录转发，结果
/// 消耗官方额度、调不到供应商。多开实例要与主实例互不干扰，所以这里：
/// - auth.json 只保留 `OPENAI_API_KEY`（与 `apply_pure_api_config_to_home_*` 的写法一致）；
/// - 会话身份 `openai` 改回 `custom`，并去掉 `openai_base_url`；
/// - 当前 provider 的 `requires_openai_auth` 置为 false，不让 Codex 去读账号登录态。
///
/// 非纯 API 的 profile（官方登录、官方 + API 混合）原样返回，行为不变。
pub fn pure_api_profile_for_isolated_instance(
    profile: &RelayProfile,
) -> anyhow::Result<RelayProfile> {
    let mut profile = profile.clone();
    if profile.relay_mode != RelayMode::PureApi {
        return Ok(profile);
    }
    // 与写进 `experimental_bearer_token` 的是同一把 Key（当前选中的 Key 优先）；
    // 免 Key 供应商返回空串，auth.json 写空对象。
    let api_key = relay_profile_api_key(&profile);
    let auth = if api_key.is_empty() {
        json!({})
    } else {
        json!({ "OPENAI_API_KEY": api_key })
    };
    profile.auth_contents = format!("{}\n", serde_json::to_string_pretty(&auth)?);

    if !profile.config_contents.trim().is_empty() {
        let mut doc = parse_toml_document(&profile.config_contents)?;
        if active_provider_id(&doc).as_deref() == Some("openai") {
            // `openai` 会话身份下真正的传输 provider 就是 `custom`（见补全逻辑）。
            set_provider_id(&mut doc, RELAY_PROVIDER);
            doc.as_table_mut().remove(OPENAI_BASE_URL_KEY);
        }
        let provider_id = active_or_default_provider_id(&doc);
        if let Some(provider) = doc
            .get_mut("model_providers")
            .and_then(Item::as_table_like_mut)
            .and_then(|providers| providers.get_mut(&provider_id))
            .and_then(Item::as_table_like_mut)
            && provider.get("requires_openai_auth").is_some()
        {
            provider.insert("requires_openai_auth", toml_edit::value(false));
        }
        profile.config_contents = ensure_trailing_newline(doc.to_string());
    }
    Ok(profile)
}

pub fn preserve_live_nonprovider_settings(home: &Path, config: &str) -> anyhow::Result<String> {
    let mut target = parse_toml_document(config)?;
    let live = read_optional_text(&home.join("config.toml"))?;
    if live.trim().is_empty() { return Ok(normalize_optional_toml(target)); }
    // 同上：live 损坏时跳过补缺，不阻断切换。
    let Ok(live) = parse_toml_document(&normalize_duplicate_toml_text(&live)) else {
        return Ok(normalize_optional_toml(target));
    };
    // 按项目补缺，不递归提升一个已有项目的 trust 权限。
    preserve_missing_table_keys(&mut target, &live, "projects");
    if target.get("notify").is_none() {
        if let Some(notify) = live.get("notify") { target["notify"] = notify.clone(); }
    }
    // opt-in（#3016）：MCP 条目由独立的 MCP 页管理，live 的形状是权威——
    // 模板快照里的同 id 旧条目只是陈旧副本（例如旧 args 路径），用 live 覆盖。
    // 例外：Codex++ / Codex 自己生成并按实例补全的条目以目标为准。
    if let Some(live_servers) = live.get("mcp_servers").and_then(Item::as_table_like) {
        for (id, item) in live_servers.iter() {
            if CODEX_PLUS_OWNED_MCP_SERVER_IDS.contains(&id)
                || !item
                    .as_table_like()
                    .is_some_and(mcp_server_entry_has_transport)
            {
                continue;
            }
            if target.get("mcp_servers").is_none() {
                target["mcp_servers"] = toml_edit::table();
            }
            if let Some(target_servers) = target
                .get_mut("mcp_servers")
                .and_then(Item::as_table_like_mut)
            {
                target_servers.insert(id, item.clone());
            }
        }
    }
    Ok(normalize_optional_toml(target))
}

/// 与 [`apply_relay_profile_to_home_with_switch_rules`] 相同，但允许调用方指定
/// 协议代理端口。多开实例各自运行一个 helper，必须在写入 config.toml 时使用
/// 实例自己的端口，不能先写默认 57321 再依赖启动器补救。
pub fn apply_relay_profile_to_home_with_switch_rules_and_proxy_port(
    home: &Path,
    profile: &RelayProfile,
    common_config_contents: &str,
    proxy_port: u16,
) -> anyhow::Result<RelayApplyResult> {
    apply_relay_profile_to_home_with_switch_rules_and_settings(
        home,
        profile,
        common_config_contents,
        proxy_port,
        None,
    )
}

/// 多开首次引入账号与正常切换共用引用校验和登录字段筛选。
pub fn resolve_relay_profile_for_apply(
    profile: &RelayProfile,
) -> anyhow::Result<RelayProfile> {
    let mut resolved_profile = crate::native_auth::resolve_profile_credentials(profile)
        .context("无法读取引用的 ChatGPT 账号，请重新选择账号")?;
    if crate::official_login::is_official_login_profile(profile)
        && !profile.official_account_ref.trim().is_empty()
    {
        // 引用可能失效或被换成纯 API 账号。只投影所选账号的登录字段，保留原始刷新时间。
        anyhow::ensure!(
            crate::official_login::official_login_from_auth_contents(&resolved_profile.auth_contents).is_some(),
            "所引用的 ChatGPT 账号没有可用登录，请重新选择账号"
        );
        let mut login = parse_json_object(&resolved_profile.auth_contents)
            .context("所引用的 ChatGPT 登录格式无效")?;
        login.retain(|key, _| matches!(key.as_str(), "tokens" | "auth_mode" | "last_refresh"));
        resolved_profile.auth_contents = serde_json::to_string_pretty(&login)?;
    }
    Ok(resolved_profile)
}

/// 旧版官方档没有登录快照。保持显式原生身份优先，其余情况核对引用和实际写入的登录，
/// 同账号桌面刷新过的登录可用，账号池主账号发生替换则停止提交。
fn verify_referenced_login(
    home: &Path,
    profile: &RelayProfile,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<()> {
    let reference = profile.official_account_ref.trim();
    if reference.is_empty() || !crate::official_login::is_official_login_profile(profile) {
        return Ok(());
    }
    if crate::native_auth::is_default_home(home) {
        let explicit = match settings {
            Some(settings) => settings.native_auth_selection.is_some(),
            None => SettingsStore::default().load()?.native_auth_selection.is_some(),
        };
        if explicit {
            return Ok(());
        }
    }
    let current = crate::native_auth::gateway_auth(reference)
        .context("引用的 ChatGPT 账号已失效，请重新选择账号")?;
    let written = read_optional_text(&home.join("auth.json"))?;
    let login_tokens = |text: &str| parse_json_object(text)?.remove("tokens");
    let expected = login_tokens(&profile.auth_contents).context("引用的 ChatGPT 账号缺少登录凭据")?;
    anyhow::ensure!(
        login_tokens(&current).as_ref() == Some(&expected)
            && crate::official_login::official_login_from_auth_contents(&written).is_some()
            && (login_tokens(&written).as_ref() == Some(&expected)
                || crate::native_auth::same_account(&profile.auth_contents, &written)),
        "引用的 ChatGPT 账号与当前登录不符，请重新选择账号"
    );
    Ok(())
}

pub fn apply_relay_profile_to_home_with_switch_rules_and_settings(
    home: &Path,
    profile: &RelayProfile,
    common_config_contents: &str,
    proxy_port: u16,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<RelayApplyResult> {
    let _official_guard = reentrant_official_native_auth_write_guard(home)?;
    let _config_guard = native_auth_write_guard(home)?;
    let resolved_profile = resolve_relay_profile_for_apply(profile)?;
    let profile = &resolved_profile;
    let previous_model = live_root_model(home);
    let mut result = apply_relay_profile_to_home_inner_with_settings(
        home,
        profile,
        common_config_contents,
        proxy_port,
        settings,
    )?;
    if let Err(error) = verify_referenced_login(home, profile, settings) {
        if let Err(restore_error) = result.rollback_live() {
            return Err(error.context(format!("核对官方登录失败，回滚实时文件失败：{restore_error}")));
        }
        return Err(error);
    }
    // 写后检查失败的切换会回滚，不能向启动器发布这个目标的迁移记录。
    if profile.relay_mode == RelayMode::PureApi && !result.configured {
        return Ok(result);
    }
    if profile.id != crate::gateway::apply::CODEX_GATEWAY_RELAY_ID {
        if let Err(error) =
            repair_managed_session_provider_in_home(home, ManagedSessionProviderScan::LegacyRollouts, Some(&mut result.changes))
        {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "relay_config.managed_session_provider_repair_failed",
                serde_json::json!({ "message": format!("{error:#}") }),
            );
        }
    }
    // issue #2081：默认模型变了就记一笔，旧会话迁移留到下次启动前执行（opt-in）。
    let new_model = live_root_model(home);
    match crate::codex_sqlite::record_pending_thread_model_migration_change(
        home,
        &previous_model,
        &new_model,
    ) {
        Ok(Some(change)) => result.changes.push(change),
        Ok(None) => {}
        Err(error) => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "relay_config.record_thread_model_migration_failed",
                serde_json::json!({ "message": error.to_string() }),
            );
        }
    }
    Ok(result)
}

fn live_root_model(home: &Path) -> String {
    std::fs::read_to_string(home.join("config.toml"))
        .ok()
        .and_then(|text| root_key_string(&text, "model"))
        .unwrap_or_default()
}

fn apply_relay_profile_to_home_inner_with_settings(
    home: &Path,
    profile: &RelayProfile,
    common_config_contents: &str,
    proxy_port: u16,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<RelayApplyResult> {
    if profile.relay_mode == RelayMode::Official && !profile.official_mix_api_key {
        return apply_official_profile_to_home_with_settings(
            home,
            profile,
            common_config_contents,
            settings,
        );
    }
    let profile = align_profile_model_with_active_goal_thread(home, profile);
    let profile = &profile;
    let selected_common = if profile.use_common_config {
        prepare_common_config_for_apply(common_config_contents)?
    } else {
        String::new()
    };
    let profile_config =
        complete_relay_profile_config_with_proxy_port_and_settings(profile, proxy_port, settings)?;
    let config_with_common = merge_common_config_into_config(&profile_config, &selected_common)?;
    let config_with_common = apply_aggregate_memory_models_to_config_text_with_settings(
        profile,
        &config_with_common,
        settings,
    )?;
    let config_with_common =
        preserve_unmanaged_live_context_entries(home, &config_with_common, common_config_contents)?;
    let config_with_limits = apply_context_limits_to_config(
        &config_with_common,
        &profile.context_window,
        &profile.auto_compact_limit,
    )?;
    with_model_catalog_rollback(|changes| {
        let config_with_catalog = apply_model_catalog_to_config_with_settings(
            home,
            profile,
            &config_with_limits,
            settings,
            changes,
        )?;
        let compatible_config =
            apply_deepseek_responses_compatibility(profile, &config_with_catalog)?;

        if profile.relay_mode == crate::settings::RelayMode::PureApi {
            // 与 Aggregate / Official 分支对称：先读 live auth.json 再合并，
            // 不能直接把 profile 快照整体写进去（issue #2173）。
            // 纯 API 供应商每切换一次就可能把 live 里的 `tokens` 抹掉，从而静默
            // 摧毁「OpenAI 会话身份」这个唯一能让 CUA 浏览器插件可用的 workaround——
            // 用户表现为「本来能用，某天开始报 unsupported Codex auth method: apikey」，
            // 且没有任何配置报错。
            let auth_contents = pure_api_auth_contents_with_live_login(home, profile)?;
            apply_relay_files_to_home_with_settings(
                home,
                &compatible_config,
                &auth_contents,
                settings,
            )
        } else if profile.relay_mode == crate::settings::RelayMode::Aggregate {
            // 聚合模式的实际请求发往本地代理，它需要 API 模式的凭据。
            // 不能走 Official 分支删 OPENAI_API_KEY，否则 auth.json 会被清成空文件/空对象，
            // Codex 判定未登录而弹登录页（issue #1604）。
            //
            // 聚合默认只写代理 Key，Codex 侧看不到官方成员的账号态；用户在聚合里打开
            // 「同步默认成员登录」后，这里再把该成员的 ChatGPT 凭据并进去，账号在 Codex
            // 里就是登录态（`resolve_synced_chatgpt_tokens_with_settings` 负责判定，默认返回 None）。
            let synced_login = resolve_synced_chatgpt_tokens_with_settings(profile, settings);
            let mut auth_contents = auth_contents_with_proxy_key(
                home,
                &profile.auth_contents,
                &relay_profile_api_key(profile),
                synced_login.as_deref(),
            )?;
            // 把默认成员的登录态并进 `tokens` 段：同账号用 live 的更新一代，代理 Key 与
            // 用户自己的字段都保留。`synced_login` 为空串表示成员没有可用凭据 → 清掉残留。
            if let Some(member_auth) = synced_login.as_deref()
                && let Some(merged) = crate::official_login::auth_contents_with_member_login(
                    &auth_contents,
                    member_auth,
                    true,
                )
            {
                auth_contents = merged;
            }
            apply_relay_files_to_home_with_settings(
                home,
                &compatible_config,
                &auth_contents,
                settings,
            )
        } else {
            let auth_contents = official_profile_auth_for_switch(home, &profile.auth_contents)?;
            apply_relay_files_to_home_with_settings(
                home,
                &compatible_config,
                &auth_contents,
                settings,
            )
        }
    })
}

pub fn apply_relay_profile_config_to_home_with_context(
    home: &Path,
    profile: &RelayProfile,
    common_config_contents: &str,
) -> anyhow::Result<RelayApplyResult> {
    apply_relay_profile_config_to_home_with_context_and_settings(
        home,
        profile,
        common_config_contents,
        None,
    )
}

pub fn apply_relay_profile_config_to_home_with_context_and_settings(
    home: &Path,
    profile: &RelayProfile,
    common_config_contents: &str,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<RelayApplyResult> {
    let _official_guard = reentrant_official_native_auth_write_guard(home)?;
    let _config_guard = native_auth_write_guard(home)?;
    let selected_common = if profile.use_common_config {
        prepare_common_config_for_apply(common_config_contents)?
    } else {
        String::new()
    };
    let profile_config = complete_relay_profile_config_with_proxy_port_and_settings(
        profile,
        crate::protocol_proxy::protocol_proxy_port(),
        settings,
    )?;
    let config_with_common = merge_common_config_into_config(&profile_config, &selected_common)?;
    let config_with_common = apply_aggregate_memory_models_to_config_text_with_settings(
        profile,
        &config_with_common,
        settings,
    )?;
    let config_with_limits = apply_context_limits_to_config(
        &config_with_common,
        &profile.context_window,
        &profile.auto_compact_limit,
    )?;
    with_model_catalog_rollback(|changes| {
        let config_with_catalog = apply_model_catalog_to_config_with_settings(
            home,
            profile,
            &config_with_limits,
            settings,
            changes,
        )?;
        let compatible_config =
            apply_deepseek_responses_compatibility(profile, &config_with_catalog)?;
        apply_relay_config_file_to_home_with_settings(home, &compatible_config, settings)
    })
}

pub fn apply_relay_config_file_to_home(
    home: &Path,
    config_contents: &str,
) -> anyhow::Result<RelayApplyResult> {
    apply_relay_config_file_to_home_with_settings(home, config_contents, None)
}

fn apply_relay_config_file_to_home_with_settings(
    home: &Path,
    config_contents: &str,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<RelayApplyResult> {
    let config_contents = config_contents
        .strip_prefix('\u{feff}')
        .unwrap_or(config_contents);
    if config_contents.trim().is_empty() {
        anyhow::bail!("config.toml 内容不能为空");
    }
    let _official_guard = reentrant_official_native_auth_write_guard(home)?;
    let _config_guard = native_auth_write_guard(home)?;

    write_codex_live_atomic_with_settings(home, Some(config_contents), None, settings)
}

pub fn apply_pure_api_config_to_home_with_protocol(
    home: &Path,
    base_url: &str,
    bearer_token: &str,
    protocol: RelayProtocol,
    proxy_port: u16,
) -> anyhow::Result<RelayApplyResult> {
    apply_pure_api_config_to_home_with_session_provider(
        home,
        base_url,
        bearer_token,
        protocol,
        proxy_port,
        RelaySessionProvider::Custom,
    )
}

pub fn apply_pure_api_config_to_home_with_session_provider(
    home: &Path,
    base_url: &str,
    bearer_token: &str,
    protocol: RelayProtocol,
    proxy_port: u16,
    session_provider: RelaySessionProvider,
) -> anyhow::Result<RelayApplyResult> {
    let base_url = base_url.trim();
    if base_url.is_empty() {
        anyhow::bail!("中转 Base URL 不能为空");
    }
    let bearer_token = bearer_token.trim();
    if bearer_token.is_empty() {
        anyhow::bail!("中转 Key 不能为空");
    }
    if session_provider == RelaySessionProvider::Openai && protocol != RelayProtocol::Responses {
        anyhow::bail!("OpenAI 会话身份仅支持 Responses API");
    }
    let codex_base_url = codex_base_url_for_protocol(base_url, protocol, proxy_port);
    let updated = upsert_model_provider_config_with_session_provider(
        "",
        &codex_base_url,
        bearer_token,
        false,
        session_provider,
    )?;
    let auth_contents = serde_json::to_string_pretty(&json!({
        "OPENAI_API_KEY": bearer_token
    }))?;
    write_codex_live_atomic(
        home,
        Some(&updated),
        Some(auth_contents.as_bytes()),
    )
}

pub async fn test_relay_profile(
    profile: &RelayProfile,
    model: &str,
) -> anyhow::Result<RelayProfileTestResult> {
    // 官方 profile 的 `configContents` 在管理端归一化时会被清空
    // （App.tsx 里 `relayMode === "official"` 分支写空串），于是 `relay_profile_base_url`
    // 返回空串、被下面的空值校验直接拒绝 —— 而官方模式下界面根本没有 base_url 输入框，
    // 用户无处可填（issue #1488）。这里给官方模式兜一个内置地址。
    let official_login = crate::official_login::is_official_login_profile(profile);
    // 官方 OAuth 凭据只能发往官方登录端点。不要让 RelayProfile 中的自定义
    // base_url 改变测试请求目标，否则保存的 access token 会被带到任意上游。
    let base_url = if official_login {
        crate::official_login::official_base_url()
    } else {
        relay_profile_base_url(profile)
    };
    let base_url = base_url.trim().trim_end_matches('/');
    if base_url.is_empty() {
        anyhow::bail!("Base URL 不能为空");
    }
    // 纯官方登录 profile 没有 API Key，测试请求同样要带该账号的 OAuth access token。
    let api_key = if crate::official_login::is_official_login_profile(profile)
        && crate::official_login::official_login_available(profile)
    {
        crate::official_login::resolve_official_credential(profile, false)
            .await?
            .access_token
    } else {
        relay_profile_api_key(profile)
    };
    let api_key = api_key.trim();
    if api_key.is_empty() && !profile.uses_no_auth() {
        anyhow::bail!("API Key 不能为空");
    }

    let user_agent = if profile.protocol == RelayProtocol::AnthropicMessages && profile.anthropic_impersonate_claude_code {
        crate::anthropic_bridge::CLAUDE_CODE_USER_AGENT
    } else if !profile.user_agent.trim().is_empty() { profile.user_agent.trim() }
    else { "CodexPlusPlus/RelayTest" };
    let client = crate::http_client::proxied_client_for_relay(user_agent, &profile)?;
    let test_model = model.trim();
    if test_model.is_empty() {
        anyhow::bail!("测试模型不能为空");
    }

    let endpoint = match profile.protocol {
        RelayProtocol::Responses => crate::protocol_proxy::responses_url(base_url),
        RelayProtocol::ChatCompletions => crate::protocol_proxy::chat_completions_url(base_url),
        RelayProtocol::AnthropicMessages => {
            crate::anthropic_bridge::anthropic_messages_url(base_url)
        }
        RelayProtocol::Gemini => {
            crate::gemini_bridge::gemini_generate_url(base_url, test_model, false)
        }
    };

    let payload = relay_profile_test_payload(profile.protocol, test_model);
    let response = relay_test_request(&client, &endpoint, profile, api_key, &payload)
        .send()
        .await?;
    let http_status = response.status().as_u16();

    // 如果 404 且 base_url 末尾没有 /v1，尝试自动补 /v1 后再发一次。
    // 许多上游（中转站、自建代理）暴露的路径以 /v1/ 开头，
    // 用户容易遗漏这个前缀，导致 /responses 或 /chat/completions 404。
    let complete_endpoint = ["/responses", "/chat/completions", "/messages", ":generatecontent", ":streamgeneratecontent"].iter()
        .any(|suffix| base_url.trim_end_matches('#').to_ascii_lowercase().ends_with(suffix));
    if http_status == 404
        && profile.protocol != RelayProtocol::Gemini
        && !base_url.ends_with("/v1")
        && !base_url.ends_with('#')
        && !complete_endpoint
    {
        let v1_url = format!("{base_url}/v1");
        let v1_endpoint = match profile.protocol {
            RelayProtocol::Responses => crate::protocol_proxy::responses_url(&v1_url),
            RelayProtocol::ChatCompletions => crate::protocol_proxy::chat_completions_url(&v1_url),
            RelayProtocol::AnthropicMessages => {
                crate::anthropic_bridge::anthropic_messages_url(&v1_url)
            }
            RelayProtocol::Gemini => {
                crate::gemini_bridge::gemini_generate_url(&v1_url, test_model, false)
            }
        };
        let v1_response = relay_test_request(&client, &v1_endpoint, profile, api_key, &payload)
            .send()
            .await?;
        let v1_status = v1_response.status().as_u16();
        if v1_status < 400 {
            let response_text = read_relay_test_text(v1_response).await?;
            let (protocol_valid, completion_status) = validate_relay_test_response(profile.protocol, v1_status, &response_text);
            if protocol_valid { return Ok(RelayProfileTestResult {
                protocol_valid,
                completion_status,
                http_status: v1_status,
                endpoint: v1_endpoint,
                response_preview: format!(
                    "（Base URL 建议加上 /v1 前缀）{}",
                    response_text.chars().take(280).collect::<String>()
                ),
            }); }
        }
    }

    let response_text = read_relay_test_text(response).await?;
    let (protocol_valid, completion_status) = validate_relay_test_response(profile.protocol, http_status, &response_text);
    Ok(RelayProfileTestResult {
        http_status,
        endpoint,
        response_preview: response_text.chars().take(320).collect(),
        protocol_valid,
        completion_status,
    })
}

const RELAY_TEST_RESPONSE_MAX_BYTES: usize = 4 * 1024 * 1024;

async fn read_relay_test_text(mut response: reqwest::Response) -> anyhow::Result<String> {
    let bytes = crate::protocol_proxy::read_limited_upstream_body(
        &mut response,
        RELAY_TEST_RESPONSE_MAX_BYTES,
    )
    .await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// 模型协议验收与 HTTP 连通分开；合法但被 token 预算截断的响应显示警告。
pub fn validate_relay_test_response(protocol: RelayProtocol, status: u16, text: &str) -> (bool, String) {
    let failed = || (false, "failed".to_string());
    if !(200..300).contains(&status) { return failed(); }
    let Ok(value) = serde_json::from_str::<Value>(text) else { return failed(); };
    if value.get("error").is_some_and(|v| !v.is_null()) { return failed(); }
    let state = match protocol {
        RelayProtocol::Responses => {
            if value.get("output").and_then(Value::as_array).is_none() { return failed(); }
            // 测试请求自己把输出限制在 16 token，推理模型因此截断属正常，不算告警（#2638）
            let truncated_by_test_limit = value
                .pointer("/incomplete_details/reason")
                .and_then(Value::as_str)
                == Some("max_output_tokens");
            match value.get("status").and_then(Value::as_str) {
                Some("completed") => "completed",
                Some("incomplete") if truncated_by_test_limit => "completed",
                Some("incomplete") => "incomplete",
                _ => return failed(),
            }
        },
        RelayProtocol::ChatCompletions => {
            let Some(choices) = value.get("choices").and_then(Value::as_array).filter(|v| !v.is_empty()) else { return failed(); };
            if choices.iter().any(|c| !c.get("message").is_some_and(Value::is_object)) { return failed(); }
            if choices.iter().all(|c| matches!(c.get("finish_reason").and_then(Value::as_str), Some("stop" | "tool_calls" | "function_call" | "length"))) { "completed" }
            else if choices.iter().all(|c| matches!(c.get("finish_reason").and_then(Value::as_str), Some("stop" | "tool_calls" | "function_call" | "length" | "content_filter"))) { "incomplete" }
            else { return failed(); }
        },
        RelayProtocol::AnthropicMessages => {
            if value.get("type").and_then(Value::as_str) != Some("message") || value.get("content").and_then(Value::as_array).is_none() { return failed(); }
            match value.get("stop_reason").and_then(Value::as_str) {
                Some("end_turn" | "stop_sequence" | "tool_use" | "max_tokens") => "completed",
                Some("pause_turn" | "refusal") => "incomplete",
                _ => return failed(),
            }
        },
        RelayProtocol::Gemini => {
            let root = value.get("response").filter(|v| v.is_object()).unwrap_or(&value);
            let Some(candidates) = root.get("candidates").and_then(Value::as_array).filter(|v| !v.is_empty()) else { return failed(); };
            match candidates[0].get("finishReason").and_then(Value::as_str) {
                Some("STOP" | "MAX_TOKENS") => "completed",
                Some("SAFETY" | "RECITATION" | "OTHER") => "incomplete",
                // 部分 Gemini 兼容网关在短响应里省略 finishReason 但返回了 content.parts。
                None if candidates[0].pointer("/content/parts").and_then(Value::as_array).is_some() => "completed",
                _ => return failed(),
            }
        },
    };
    (true, state.to_string())
}

/// 供应商测试请求：Content-Type + 认证 + 供应商自定义请求头。
///
/// 自定义头走 `relay_headers`，与协议代理、模型列表共用同一套优先级与过滤规则，
/// 避免三处行为不一致（issue #1685）。
fn relay_test_request(
    client: &reqwest::Client,
    endpoint: &str,
    profile: &RelayProfile,
    api_key: &str,
    payload: &Value,
) -> reqwest::RequestBuilder {
    let request = client
        .post(endpoint)
        .header(reqwest::header::CONTENT_TYPE, "application/json");
    // 认证字段按协议注入（Anthropic 上游是 x-api-key，其余是 Bearer），
    // 与协议代理转发共用 `relay_headers`，避免两处行为不一致。
    crate::relay_headers::apply_with_api_key(request, profile, api_key).json(payload)
}

fn relay_profile_test_payload(protocol: RelayProtocol, model: &str) -> Value {
    match protocol {
        RelayProtocol::Responses => serde_json::json!({
            "model": model,
            "input": "hi",
            "max_output_tokens": 16
        }),
        RelayProtocol::ChatCompletions => {
            let mut payload = serde_json::json!({
                "model": model,
                "messages": [
                    { "role": "user", "content": "hi" }
                ]
            });
            // GPT-5 及以后的模型只认 max_completion_tokens（#3962）。
            payload[crate::protocol_proxy::chat_output_limit_field(model)] = serde_json::json!(16);
            payload
        }
        RelayProtocol::AnthropicMessages => serde_json::json!({
            "model": model,
            "messages": [
                { "role": "user", "content": "hi" }
            ],
            "max_tokens": 16
        }),
        RelayProtocol::Gemini => serde_json::json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "hi" }] }
            ],
            "generationConfig": {
                "maxOutputTokens": 16
            }
        }),
    }
}

fn codex_base_url_for_protocol(base_url: &str, protocol: RelayProtocol, proxy_port: u16) -> String {
    match protocol {
        RelayProtocol::Responses => base_url.to_string(),
        // 需要协议转换的上游一律让 Codex 连本机代理，由代理决定真实上游协议。
        RelayProtocol::ChatCompletions | RelayProtocol::AnthropicMessages | RelayProtocol::Gemini => {
            crate::protocol_proxy::local_responses_proxy_base_url(proxy_port)
        }
    }
}

const OPENAI_BASE_URL_KEY: &str = "openai_base_url";

fn managed_openai_base_url() -> String {
    crate::protocol_proxy::local_responses_proxy_base_url(
        crate::protocol_proxy::protocol_proxy_port(),
    )
}

fn update_remote_control_openai_base_url(doc: &mut DocumentMut, enabled: bool) {
    update_remote_control_openai_base_url_with(doc, enabled, managed_openai_base_url());
}

fn update_remote_control_openai_base_url_with(doc: &mut DocumentMut, enabled: bool, managed: String) {
    update_remote_control_openai_base_url_with_known(
        doc,
        enabled,
        managed,
        &crate::protocol_proxy::managed_protocol_proxy_base_urls(),
    );
}

fn update_remote_control_openai_base_url_with_known(
    doc: &mut DocumentMut,
    enabled: bool,
    managed: String,
    known_managed: &[String],
) {
    let current = doc
        .get(OPENAI_BASE_URL_KEY)
        .and_then(Item::as_str)
        .map(str::trim)
        .map(ToString::to_string);

    // 迁移两次及以上时，历史受管地址也必须跟进；其它回环地址原样保留。
    let ours = |value: &str| {
        let normalized = normalize_relay_endpoint(value);
        normalized == normalize_relay_endpoint(&managed)
            || known_managed.iter().any(|url| normalized == normalize_relay_endpoint(url))
    };
    if enabled {
        if current.as_deref().is_none_or(ours) {
            doc[OPENAI_BASE_URL_KEY] = toml_edit::value(managed);
        }
    } else if current.as_deref().is_some_and(ours) {
        doc.as_table_mut().remove(OPENAI_BASE_URL_KEY);
    }
}

fn active_session_provider_id(doc: &DocumentMut) -> String {
    active_provider_id(doc).unwrap_or_else(|| RELAY_PROVIDER.to_string())
}

pub fn relay_session_provider_from_config(contents: &str) -> RelaySessionProvider {
    parse_toml_document(contents)
        .ok()
        .and_then(|doc| active_provider_id(&doc))
        .filter(|provider| provider == "openai")
        .map(|_| RelaySessionProvider::Openai)
        .unwrap_or_default()
}

// 网关和协议代理共用端口。只认本工具的当前或历史端口，不能按路径接管用户的中转。
fn is_managed_codex_gateway_url(value: &str) -> bool {
    value
        .trim()
        .trim_end_matches('/')
        .strip_suffix("/gw/codex/v1")
        .is_some_and(|origin| {
            crate::protocol_proxy::is_managed_protocol_proxy_base_url(&format!("{origin}/v1"))
        })
}

/// 判断 `base_url` 是否指向本地 Codex 网关（含 WSL 网卡地址的 `/gw/codex`）或本地协议代理（回环 `/v1`）。
pub(crate) fn is_local_codex_gateway_or_proxy_url(value: &str) -> bool {
    let trimmed = value.trim();
    if crate::protocol_proxy::is_managed_protocol_proxy_base_url(trimmed)
        || is_managed_codex_gateway_url(trimmed)
    {
        return true;
    }
    let Ok(url) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    if url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let normalized_host = host.trim_start_matches('[').trim_end_matches(']');
    let parsed_ip = normalized_host.parse::<std::net::IpAddr>().ok();
    let host_is_loopback = normalized_host.eq_ignore_ascii_case("localhost")
        || parsed_ip.is_some_and(|ip| ip.is_loopback());
    let host_is_private_v4 = matches!(
        parsed_ip,
        Some(std::net::IpAddr::V4(ip)) if ip.is_private() || ip.is_link_local()
    );
    let path = url.path().trim_end_matches('/');
    if matches!(path, "/gw/codex" | "/gw/codex/v1") {
        host_is_loopback || host_is_private_v4
    } else if path == "/v1" {
        host_is_loopback && url.port().is_some()
    } else {
        false
    }
}

fn is_local_chatgpt_compat_endpoint(endpoint: &str) -> bool {
    reqwest::Url::parse(endpoint.trim()).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && matches!(url.path().trim_end_matches('/'), "/backend-api" | "/backend-api/codex")
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.host_str().is_some_and(|host| {
                let bare = host.trim_start_matches('[').trim_end_matches(']');
                bare.eq_ignore_ascii_case("localhost")
                    || bare
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
            })
    })
}

fn remove_managed_remote_control_openai_base_url(contents: &str) -> anyhow::Result<String> {
    let mut doc = parse_toml_document(contents)?;
    // 旧版无独立快照时只清受管代理、网关及已知的本地 ChatGPT 兼容路径。
    // 仅凭主机是回环地址，无法认定这是切换前残留的覆盖。
    for key in [OPENAI_BASE_URL_KEY, "chatgpt_base_url"] {
        if doc.get(key).and_then(Item::as_str).is_some_and(|url| {
            crate::protocol_proxy::is_managed_protocol_proxy_base_url(url)
                || is_managed_codex_gateway_url(url)
                || is_local_chatgpt_compat_endpoint(url)
        }) {
            doc.as_table_mut().remove(key);
        }
    }
    sync_managed_session_provider(&mut doc, false);
    Ok(normalize_optional_toml(doc))
}

pub fn clear_relay_config_to_home(home: &Path) -> anyhow::Result<RelayApplyResult> {
    clear_relay_config_to_home_with_auth(home, None)
}

/// 卸载 Codex++ 时调用：live `config.toml` 仍指向本机协议代理时恢复为官方配置。
///
/// 卸载后本地代理不再运行，残留的 `base_url = "http://127.0.0.1:57321/v1"`
/// 会让官方 Codex 每次请求都 502（issue #406）。只在确认指向本机代理时才清理
/// （等价于在管理器里「启用官方」，会先写备份）；直连远程中转站、官方登录等
/// 其它配置原样保留。返回是否改动了 live 配置。
pub fn clear_managed_proxy_config_for_uninstall(home: &Path) -> anyhow::Result<bool> {
    if !live_config_uses_managed_protocol_proxy_in_home(home) {
        return Ok(false);
    }
    clear_relay_config_to_home(home)?;
    Ok(true)
}

pub fn clear_relay_config_to_home_with_auth(
    home: &Path,
    auth_contents: Option<&str>,
) -> anyhow::Result<RelayApplyResult> {
    clear_relay_config_to_home_with_auth_and_settings(home, auth_contents, None)
}

fn clear_relay_config_to_home_with_auth_and_settings(
    home: &Path,
    auth_contents: Option<&str>,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<RelayApplyResult> {
    let _official_guard = reentrant_official_native_auth_write_guard(home)?;
    let _config_guard = native_auth_write_guard(home)?;
    let auth_bytes = match auth_contents {
        Some(contents) if !contents.trim().is_empty() => {
            Some(official_profile_auth_for_switch(home, contents)?.into_bytes())
        }
        _ => pure_api_auth_json_removed(home)?,
    };
    let config_path = home.join("config.toml");
    let existing = std::fs::read_to_string(&config_path).unwrap_or_default();
    // 必须在删除 model_provider 之前读：下面的根键清理会把判断依据删掉。
    // 用它决定要不要连 model 一起清——中转站选的模型名留在官方模式下，
    // 模型选择器仍会显示它（issue #2216）。
    let active_provider = parse_toml_document(&existing)
        .ok()
        .and_then(|doc| active_provider_id(&doc));
    let mut doc = parse_toml_document(&existing)?;
    // 官方 HTTP provider 只改变传输方式，重启同步不能取消它，否则会重新启用 WebSocket。
    // 只认可无额外路由/凭据字段的显式配置，不能仅凭 provider 名字保留第三方连接。
    let preserve_official_http = active_provider
        .as_deref()
        .and_then(|id| doc.get("model_providers")?.get(id))
        .and_then(Item::as_table_like)
        .is_some_and(|provider| {
            provider.get("wire_api").and_then(Item::as_str) == Some("responses")
                && provider.get("requires_openai_auth").and_then(Item::as_bool) == Some(true)
                && provider.get("supports_websockets").and_then(Item::as_bool) == Some(false)
                && provider.iter().all(|(key, _)| {
                    matches!(
                        key,
                        "name" | "wire_api" | "requires_openai_auth" | "supports_websockets"
                    )
                })
        });
    // 除上面确认的官方 HTTP 配置外，中转站与旧版 provider 的整段配置一律移除：
    // 只删认证字段会留下 base_url（切回官方后请求仍发往中转站，issue #2216），
    // 而「未被激活就跳过」会让切走时残留的 token 继续留在文件里。
    // 这里清的是 Codex++ 自己管理的 provider（custom / 旧版名），
    // 用户自定义的其它 provider（如 custom1）不受影响。
    for legacy_provider in LEGACY_RELAY_PROVIDERS {
        if !preserve_official_http || active_provider.as_deref() != Some(*legacy_provider) {
            remove_provider_table(&mut doc, legacy_provider);
        }
    }
    if !preserve_official_http || active_provider.as_deref() != Some(RELAY_PROVIDER) {
        remove_provider_table(&mut doc, RELAY_PROVIDER);
    }
    strip_managed_aggregate_memory_models(&mut doc);
    let mut updated = normalize_optional_toml(doc);
    for key in [
        "OPENAI_API_KEY",
        "model_provider",
        "model_catalog_json",
        "model_context_window",
        "model_auto_compact_token_limit",
        "base_url",
        "experimental_bearer_token",
        "env_key",
        "requires_openai_auth",
    ] {
        if key == "model_provider" && preserve_official_http {
            continue;
        }
        updated = remove_root_key(&updated, key);
    }
    // 只用在中转站 provider 名下时才清 model；用户手写的官方模型名要保留。
    if !preserve_official_http
        && (active_provider.as_deref() == Some(RELAY_PROVIDER)
            || active_provider
                .as_deref()
                .is_some_and(|provider| LEGACY_RELAY_PROVIDERS.contains(&provider)))
    {
        updated = remove_root_key(&updated, "model");
    }
    updated = remove_managed_remote_control_openai_base_url(&updated)?;
    write_codex_live_atomic_with_settings(
        home,
        Some(&updated),
        auth_bytes.as_deref(),
        settings,
    )
}

fn pure_api_auth_json_removed(home: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    let auth_path = home.join("auth.json");
    if !auth_path.exists() {
        return Ok(None);
    }

    let existing = std::fs::read_to_string(&auth_path)?;
    let Ok(mut value) = serde_json::from_str::<Value>(&existing) else {
        return Ok(None);
    };
    let Some(object) = value.as_object_mut() else {
        return Ok(None);
    };
    if object.remove("OPENAI_API_KEY").is_none() {
        return Ok(None);
    }

    Ok(Some(serde_json::to_vec_pretty(&value)?))
}

pub fn backfill_relay_profile_from_home(
    home: &Path,
    profile: &mut RelayProfile,
) -> anyhow::Result<()> {
    let live_contents = read_optional_text(&home.join("config.toml"))?;
    let template_config = profile.config_contents.clone();
    profile.config_contents = strip_tool_written_model_from_config(home, profile, &live_contents);
    profile.config_contents = restore_profile_provider_name_for_backfill(
        &profile.config_contents,
        &template_config,
        profile,
    )?;
    profile.auth_contents = read_optional_text(&home.join("auth.json"))?;
    let live_config = profile.config_contents.clone();
    sync_context_limits_from_config(profile, &live_config);
    if profile.model.trim().is_empty() {
        if let Some(model) = root_key_string(&live_config, "model")
            .and_then(|model| sanitize_relay_model_name(&model))
        {
            profile.model = model;
        }
    }
    Ok(())
}

pub fn backfill_relay_profile_from_home_with_common(
    home: &Path,
    profile: &mut RelayProfile,
    common_config_contents: &mut String,
) -> anyhow::Result<()> {
    backfill_relay_profile_from_home_with_common_and_policy(
        home,
        profile,
        common_config_contents,
        RelayBackfillPolicy::PreserveIdentity,
    )
}

/// 自动回填不猜测外部工具与合法手工编辑的归属；身份改变须由用户显式采纳。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RelayBackfillPolicy {
    #[default]
    PreserveIdentity,
    AdoptLiveIdentity,
}

pub fn backfill_relay_profile_from_home_with_common_and_policy(
    home: &Path,
    profile: &mut RelayProfile,
    common_config_contents: &mut String,
    policy: RelayBackfillPolicy,
) -> anyhow::Result<()> {
    // Normalize before backfilling: the live config may carry a corrupted shape
    // (for example two [mcp_servers.node_repl] headers under one parent), and
    // copying it verbatim into the profile template would freeze that forever.
    let live_config =
        normalize_duplicate_toml_text(&read_optional_text(&home.join("config.toml"))?);
    let live_auth = read_optional_text(&home.join("auth.json"))?;
    let official_login = profile.relay_mode == RelayMode::Official && !profile.official_mix_api_key;
    let no_config_source =
        parse_toml_document(&live_config).is_ok_and(|doc| doc.as_table().is_empty());
    if no_config_source && (policy == RelayBackfillPolicy::PreserveIdentity || official_login) {
        // 新CODEX_HOME/空文件/仅注释不是归属漂移：没有来源就不覆盖已保存的快照。
        // 纯官方仍可以刷新明确的OAuth登录，但不能用空config抹掉专属设置。
        if official_login && auth_contents_looks_like_chatgpt_auth(&live_auth) {
            profile.auth_contents = remove_openai_api_key_from_auth_contents(&live_auth)?;
        }
        return Ok(());
    }
    if policy == RelayBackfillPolicy::PreserveIdentity {
        validate_backfill_endpoint_identity(profile, &live_config)?;
    } else if !(profile.relay_mode == RelayMode::Official && !profile.official_mix_api_key) {
        if profile.relay_mode == RelayMode::Aggregate {
            anyhow::bail!(
                "聚合供应商由成员配置定义，不能从实时代理配置采纳单一上游；请显式导入为普通 API 供应商。"
            );
        }
        let live_endpoint = provider_string_from_config(&live_config, "base_url");
        if !live_endpoint.as_deref().is_some_and(valid_relay_endpoint) {
            anyhow::bail!(
                "实时配置缺少有效的供应商 URL，已保留原快照；请显式导入完整的上游 http(s) URL 与凭据。"
            );
        }
        if recognized_managed_proxy_endpoint(profile, &live_config)
            || live_endpoint.as_deref().is_some_and(|endpoint| {
                crate::protocol_proxy::is_managed_protocol_proxy_base_url(endpoint)
                    || is_managed_codex_gateway_url(endpoint)
            })
        {
            anyhow::bail!(
                "实时配置指向本地托管代理，不能作为新的上游直接采纳。请导入真实上游的 URL 与凭据。"
            );
        }
    }
    // 所有解析/归属检查先在副本上完成；错误不得留下半份 URL/Key 快照。
    let mut next = profile.clone();
    backfill_profile_from_text(
        &mut next,
        common_config_contents,
        home,
        &live_config,
        &live_auth,
        policy,
    )?;
    if normalize_duplicate_toml_text(&read_optional_text(&home.join("config.toml"))?) != live_config
        || read_optional_text(&home.join("auth.json"))? != live_auth
    {
        anyhow::bail!("实时配置在回填过程中发生变化，已保留原快照；请等待其它配置编辑完成后重试。");
    }
    *profile = next;
    Ok(())
}

fn backfill_profile_from_text(
    profile: &mut RelayProfile,
    common_config_contents: &str,
    home: &Path,
    live_config: &str,
    live_auth: &str,
    policy: RelayBackfillPolicy,
) -> anyhow::Result<()> {
    let template_config = profile.config_contents.clone();
    let template_auth = profile.auth_contents.clone();
    let template_api_key = relay_profile_api_key(profile);
    let managed_proxy = recognized_managed_proxy_endpoint(profile, live_config);
    let mut template_base_url = relay_profile_base_url(profile);
    if managed_proxy
        && is_loopback_responses_endpoint(&template_base_url)
        && !profile.upstream_base_url.trim().is_empty()
        && !is_loopback_responses_endpoint(&profile.upstream_base_url)
    {
        template_base_url = profile.upstream_base_url.trim().to_string();
    }
    profile.config_contents = if profile.use_common_config {
        strip_common_config_from_config(&live_config, common_config_contents)?
    } else {
        ensure_trailing_newline(live_config.to_string())
    };
    profile.config_contents =
        restore_profile_provider_id_for_backfill(&profile.config_contents, &template_config)?;
    profile.config_contents = restore_profile_provider_name_for_backfill(
        &profile.config_contents,
        &template_config,
        profile,
    )?;
    profile.config_contents =
        strip_tool_written_model_from_config(home, profile, &profile.config_contents);
    if profile.protocol == RelayProtocol::Responses
        && managed_proxy
        && !template_base_url.trim().is_empty()
    {
        let mut doc = parse_toml_document(&profile.config_contents)?;
        let provider_id = active_or_default_provider_id(&doc);
        ensure_provider_table(&mut doc, &provider_id)?["base_url"] =
            toml_edit::value(template_base_url.trim());
        profile.config_contents =
            move_model_providers_before_profiles(&ensure_trailing_newline(doc.to_string()));
    }
    if policy == RelayBackfillPolicy::AdoptLiveIdentity
        && !(profile.relay_mode == RelayMode::Official && !profile.official_mix_api_key)
    {
        // 显式导入必须从同一套 live 配置取 endpoint 和凭据，不拼接旧 profile Key。
        profile.auth_contents = live_auth.to_string();
        profile.api_key.clear();
        // 任意自定义头都可能承载供应商鉴权，完整身份采纳不继承旧头（默认回填不动）。
        profile.custom_headers.clear();
        profile.base_url = provider_string_from_config(live_config, "base_url").unwrap_or_default();
        profile.upstream_base_url = profile.base_url.clone();
        // 已拒绝托管代理；现在采纳的是provider真实端点，旧Chat marker不能串入旧URL。
        profile.config_contents =
            remove_root_key(&profile.config_contents, CHAT_UPSTREAM_BASE_URL_KEY);
        let live_key = experimental_bearer_token_from_config(live_config)?
            .or_else(|| codex_auth_api_key(live_auth))
            .unwrap_or_default();
        if live_key.trim().is_empty() && !profile.uses_no_auth() {
            anyhow::bail!(
                "实时配置没有可采纳的供应商 API Key；已保留原快照，请显式导入完整 URL 与凭据。"
            );
        }
        profile.api_keys = vec![crate::settings::RelayApiKey {
            id: "live-import".into(), name: "导入".into(), api_key: live_key.clone(),
        }];
        profile.active_api_key_id = "live-import".into();
        restore_profile_credentials_after_backfill(profile, live_auth, &live_key, live_auth)?;
    } else {
        restore_profile_credentials_after_backfill(
            profile,
            &template_auth,
            &template_api_key,
            live_auth,
        )?;
    }
    sync_profile_mode_from_backfilled_live(profile);
    if profile.relay_mode == RelayMode::Official
        && !profile.official_mix_api_key
        && parse_toml_document(&profile.config_contents)
            .ok()
            .and_then(|doc| active_provider_id(&doc))
            .is_none_or(|provider| provider == "openai")
    {
        profile.config_contents = sanitize_official_profile_config(&profile.config_contents)?;
    }
    sync_context_limits_from_config(profile, &live_config);
    // 回填源用剥离工具写入 model 后的 config_contents：live_config 里的
    // `model =` 可能是 apply 写入的隐式默认/目标任务对齐值，固化进
    // profile.model 会挡住后续对齐（issue #2264）。
    if profile.model.trim().is_empty() {
        if let Some(model) = root_key_string(&profile.config_contents, "model")
            .and_then(|model| sanitize_relay_model_name(&model))
        {
            profile.model = model;
        }
    }
    Ok(())
}

fn normalize_relay_endpoint(value: &str) -> String {
    reqwest::Url::parse(value.trim())
        .map(|mut url| {
            let path = url.path().trim_end_matches('/').to_string();
            url.set_path(&path);
            url.to_string()
        })
        .unwrap_or_else(|_| value.trim().to_string())
}

fn is_loopback_responses_endpoint(endpoint: &str) -> bool {
    reqwest::Url::parse(endpoint).is_ok_and(|url| {
        url.scheme() == "http"
            && url.host_str() == Some("127.0.0.1")
            && url.port().is_some()
            && url.path().trim_end_matches('/') == "/v1"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

fn valid_relay_endpoint(endpoint: &str) -> bool {
    reqwest::Url::parse(endpoint.trim())
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
}

fn recognized_managed_proxy_endpoint(profile: &RelayProfile, config: &str) -> bool {
    let Some(live) = provider_string_from_config(config, "base_url") else {
        return false;
    };
    if !is_loopback_responses_endpoint(&live) {
        return false;
    }
    // 存量版本以固定的保留端口识别本工具代理；不能放宽成任意 localhost。
    if crate::protocol_proxy::is_managed_protocol_proxy_base_url(&live) {
        return true;
    }
    let proxy_mode = profile.requires_protocol_proxy_conversion()
        || profile.requires_local_forwarding()
        || profile.relay_mode == RelayMode::Aggregate;
    let saved_endpoint_matches = provider_string_from_config(&profile.config_contents, "base_url")
        .is_some_and(|saved| {
            is_loopback_responses_endpoint(&saved)
                && normalize_relay_endpoint(&saved) == normalize_relay_endpoint(&live)
        });
    let legacy_upstream_matches =
        root_key_string(config, CHAT_UPSTREAM_BASE_URL_KEY).is_some_and(|upstream| {
            normalize_relay_endpoint(&upstream)
                == normalize_relay_endpoint(&relay_profile_base_url(profile))
        });
    (proxy_mode && (saved_endpoint_matches || legacy_upstream_matches))
        || (saved_endpoint_matches && saved_proxy_endpoint_has_real_upstream(profile, &live))
}

pub(crate) fn is_managed_relay_transport(profile: &RelayProfile, url: &str) -> bool {
    (is_loopback_responses_endpoint(url.trim())
        && crate::protocol_proxy::is_managed_protocol_proxy_base_url(url))
        || (profile.id != crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
            && is_managed_codex_gateway_url(url))
}

fn managed_proxy_base_urls_for_profile(profile: &RelayProfile) -> Vec<String> {
    let mut known = crate::protocol_proxy::managed_protocol_proxy_base_urls();
    // 升级前已经迁移过的版本没有历史端口文件。只从既有归属校验确认的
    // transport 快照补回旧地址，不能单凭 root 上的任意回环地址认领它。
    if recognized_managed_proxy_endpoint(profile, &profile.config_contents)
        && let Some(saved) = provider_string_from_config(&profile.config_contents, "base_url")
    {
        known.push(saved);
    }
    known
}

fn saved_proxy_endpoint_has_real_upstream(profile: &RelayProfile, endpoint: &str) -> bool {
    // base_url 不随设置序列化。它有值时必须与存档上游一致，不能仅凭旧的
    // upstream_base_url 把用户新填的自建回环地址和 Key 改回旧站。
    is_loopback_responses_endpoint(endpoint)
        && valid_relay_endpoint(&profile.upstream_base_url)
        && !is_loopback_responses_endpoint(&profile.upstream_base_url)
        && !is_managed_codex_gateway_url(&profile.upstream_base_url)
        && (profile.base_url.trim().is_empty()
            || normalize_relay_endpoint(&profile.base_url)
                == normalize_relay_endpoint(&profile.upstream_base_url))
}

pub(crate) fn live_endpoint_matches_profile(profile: &RelayProfile, config: &str) -> bool {
    let Some(live) = provider_string_from_config(config, "base_url") else {
        return false;
    };
    normalize_relay_endpoint(&live) == normalize_relay_endpoint(&relay_profile_base_url(profile))
}

/// 自动切换前识别已经归属于其它已保存供应商的 endpoint；不依赖 Key 是否共享。
pub fn live_config_matches_other_profile_in_home(
    home: &Path,
    settings: &BackendSettings,
    previous_profile_id: &str,
) -> anyhow::Result<bool> {
    let live = normalize_duplicate_toml_text(&read_optional_text(&home.join("config.toml"))?);
    let live_doc = parse_toml_document(&live).map_err(|_| {
        anyhow::anyhow!(
            "实时 config.toml 无法解析，已停止归属判定并保留原文件；请检查 TOML 语法后重试。"
        )
    })?;
    if active_provider_id(&live_doc).is_none() {
        return Ok(false);
    }
    let Some(previous) = settings
        .relay_profiles
        .iter()
        .find(|profile| profile.id == previous_profile_id)
    else {
        return Ok(false);
    };
    // 共享本工具的本地端口不是供应商身份，不可误认成另一个聚合profile。
    if recognized_managed_proxy_endpoint(previous, &live) {
        return Ok(false);
    }
    if live_endpoint_matches_profile(previous, &live) {
        let auth = read_optional_text(&home.join("auth.json"))?;
        let live_key =
            experimental_bearer_token_from_config(&live)?.or_else(|| codex_auth_api_key(&auth));
        return Ok(live_key
            .filter(|key| !key.trim().is_empty())
            .is_some_and(|key| {
                key != relay_profile_api_key(previous)
                    && settings.relay_profiles.iter().any(|profile| {
                        profile.id != previous_profile_id
                            && live_endpoint_matches_profile(profile, &live)
                            && relay_profile_api_key(profile) == key
                    })
            }));
    }
    Ok(settings.relay_profiles.iter().any(|profile| {
        profile.id != previous_profile_id && live_endpoint_matches_profile(profile, &live)
    }))
}

/// 回填时发现实时配置的 endpoint 与供应商快照对不上：分不清是外部工具接管还是
/// 用户手工改的，自动回填只能停下（#2666）。单独成类型，切换流程据此让用户
/// 显式选择「导入为新供应商」或「放弃实时改动」，而不是只给一句报错。
#[derive(Debug)]
pub struct LiveEndpointChanged;

impl std::fmt::Display for LiveEndpointChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "实时供应商 endpoint 已改变，无法区分外部接管与手工编辑，已停止回填并保留原配置。请先将实时 config.toml / auth.json 显式导入为新供应商，或在编辑器明确保存新的 URL 与 Key 后再切换。",
        )
    }
}

impl std::error::Error for LiveEndpointChanged {}

/// 回填时实时配置里找不到有效的供应商 endpoint（`model_provider` 段缺 `base_url`、
/// 指向不存在的段等）。和 [`LiveEndpointChanged`] 一样分不清实时文件归谁，自动回填只能停下；
/// 但这份实时配置不该卡死后续切换（#2819、#3222：接入网关时报错里的是接入前的供应商，
/// 删改目标供应商都绕不过去）。切换流程按同一类冲突处理，由用户/调用方显式放弃或导入。
#[derive(Debug)]
pub struct LiveEndpointMissing;

impl std::fmt::Display for LiveEndpointMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "实时配置缺少有效的供应商 endpoint，已停止回填并保留原快照。请先显式导入完整上游 URL 与凭据，或确认当前登录模式后重试。",
        )
    }
}

impl std::error::Error for LiveEndpointMissing {}

/// 回填因实时 endpoint 与供应商快照对不上而停下（改成了别的地址，或干脆缺失）。
/// 这类错误不改动任何文件，切换流程可以让用户选择「导入为新供应商」或「放弃实时改动」。
pub fn is_live_endpoint_conflict(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.is::<LiveEndpointChanged>() || cause.is::<LiveEndpointMissing>())
}

fn validate_backfill_endpoint_identity(profile: &RelayProfile, config: &str) -> anyhow::Result<()> {
    if profile.relay_mode == RelayMode::Official && !profile.official_mix_api_key {
        return Ok(());
    }
    // 尚未保存过供应商配置的旧/新 profile 保留首次采集兼容性。
    if profile.config_contents.trim().is_empty()
        && profile.upstream_base_url.trim().is_empty()
        && profile.api_key.trim().is_empty()
        && relay_profile_api_key(profile).trim().is_empty()
        && profile.custom_headers.is_empty()
        && (profile.base_url.trim().is_empty()
            || profile.base_url.trim() == RelayProfile::default().base_url.trim())
    {
        return Ok(());
    }
    if !provider_string_from_config(config, "base_url")
        .as_deref()
        .is_some_and(valid_relay_endpoint)
    {
        // TOML 本身坏了是语法问题，要用户先修，不能当成可放弃的归属冲突。
        if parse_toml_document(config).is_err() {
            anyhow::bail!("实时 config.toml 无法解析，已停止回填并保留原快照；请检查 TOML 语法后重试。");
        }
        return Err(LiveEndpointMissing.into());
    }
    if recognized_managed_proxy_endpoint(profile, config)
        || live_endpoint_matches_profile(profile, config)
    {
        return Ok(());
    }
    Err(LiveEndpointChanged.into())
}

/// 纯官方快照保留非认证设置，去掉第三方路由/认证和托管目录指针。
pub fn sanitize_official_profile_config(contents: &str) -> anyhow::Result<String> {
    let normalized = normalize_duplicate_toml_text(contents);
    let mut doc = parse_toml_document(&normalized)
        .map_err(|_| anyhow::anyhow!("纯官方配置快照 TOML 无法解析，已拒绝覆盖原配置。"))?;
    sanitize_official_profile_table(doc.as_table_mut());
    strip_managed_aggregate_memory_models(&mut doc);
    Ok(normalize_optional_toml(doc))
}

fn sanitize_official_profile_table(table: &mut dyn TableLike) {
    let third_party_model = table
        .get("model_provider")
        .and_then(Item::as_str)
        .is_some_and(|provider| provider != "openai");
    if third_party_model {
        table.remove("model");
    }
    let credentials: Vec<String> = table
        .iter()
        .map(|(key, _)| key.to_string())
        .filter(|key| is_provider_credential_root_key(key))
        .collect();
    for key in credentials {
        table.remove(&key);
    }
    for key in [
        "model_provider",
        "model_providers",
        "model_catalog_json",
        "base_url",
        "openai_base_url",
        "chatgpt_base_url",
        "env_key",
        "requires_openai_auth",
        "OPENAI_API_KEY",
        CHAT_UPSTREAM_BASE_URL_KEY,
    ] {
        table.remove(key);
    }
    if let Some(profiles) = table.get_mut("profiles").and_then(Item::as_table_like_mut) {
        for (_, profile) in profiles.iter_mut() {
            if let Some(profile) = profile.as_table_like_mut() {
                sanitize_official_profile_table(profile);
            }
        }
    }
}

fn apply_official_profile_to_home_with_settings(
    home: &Path,
    profile: &RelayProfile,
    common_config: &str,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<RelayApplyResult> {
    let _official_guard = reentrant_official_native_auth_write_guard(home)?;
    let _config_guard = native_auth_write_guard(home)?;
    normalize_relay_profile_for_storage_with_settings(&mut profile.clone(), settings)?;
    let auth = (!profile.auth_contents.trim().is_empty()).then_some(profile.auth_contents.as_str());
    let has_explicit_model_settings = [
        &profile.model,
        &profile.model_list,
        &profile.model_windows,
        &profile.model_metadata,
        &profile.model_auto_compact,
        &profile.context_window,
        &profile.auto_compact_limit,
    ]
    .iter()
    .any(|value| !value.trim().is_empty());
    if profile.config_contents.trim().is_empty()
        && (!profile.use_common_config || common_config.trim().is_empty())
        && !has_explicit_model_settings
    {
        // 旧版本没有独立快照时沿用仅清路由的行为，不凭空清掉现有非认证设置。
        return clear_relay_config_to_home_with_auth_and_settings(home, auth, settings);
    }
    let snapshot = if profile.config_contents.trim().is_empty() {
        read_optional_text(&home.join("config.toml"))?
    } else {
        profile.config_contents.clone()
    };
    let mut config = sanitize_official_profile_config(&snapshot)?;
    if root_key_string(&config, "model").is_none()
        && let Some(model) = sanitize_relay_model_name(&profile.model)
    {
        let mut doc = parse_toml_document(&config)?;
        doc["model"] = toml_edit::value(model);
        config = normalize_optional_toml(doc);
    }
    let common = if profile.use_common_config {
        prepare_common_config_for_apply(common_config)?
    } else {
        String::new()
    };
    let config = merge_common_config_into_config(&config, &common)?;
    let config = preserve_unmanaged_live_context_entries(home, &config, common_config)?;
    let config = sanitize_official_profile_config(&config)?;
    let config = apply_context_limits_to_config(
        &config,
        &profile.context_window,
        &profile.auto_compact_limit,
    )?;
    with_model_catalog_rollback(|changes| {
        // 旧API目录指针已移除；仍按本官方profile明确声明的窗口/元数据重新生成。
        let config = if uses_native_official_catalog(profile) {
            config
        } else {
            apply_model_catalog_to_config_with_live_policy_and_settings(
                home, profile, &config, false, settings, changes,
            )?
        };
        let auth = official_profile_auth_for_switch(home, &profile.auth_contents)?;
        // 空配置是官方默认模式的合法状态，不能经过API入口的非空断言。
        write_codex_live_atomic_with_settings(
            home,
            Some(&config),
            Some(auth.as_bytes()),
            settings,
        )
    })
}

pub fn extract_common_config_from_config(config_text: &str) -> anyhow::Result<String> {
    let mut doc = parse_toml_document(config_text)?;
    remove_provider_specific_common_keys(doc.as_table_mut());
    Ok(normalize_optional_toml(doc))
}

pub fn sanitize_common_config_contents(common_config: &str) -> String {
    match parse_toml_document(common_config) {
        Ok(mut doc) => {
            remove_provider_specific_common_keys(doc.as_table_mut());
            normalize_optional_toml(doc)
        }
        Err(_) => sanitize_common_config_text_fallback(common_config),
    }
}

pub fn strip_common_config_from_config(
    config_text: &str,
    common_config_contents: &str,
) -> anyhow::Result<String> {
    let trimmed = common_config_contents.trim();
    if trimmed.is_empty() {
        return Ok(normalize_duplicate_toml_text(config_text));
    }

    match (
        parse_toml_document(config_text),
        parse_toml_document(trimmed),
    ) {
        (Ok(mut target_doc), Ok(mut source_doc)) => {
            if let Some((target, source)) = common_skill_arrays(&mut target_doc, &mut source_doc) {
                let managed: Vec<_> = skill_config_entries_of(source)
                    .iter()
                    .filter_map(toml_item_to_json)
                    .collect();
                let mut entries = skill_config_entries_of(target);
                entries.retain(|entry| {
                    toml_item_to_json(entry).is_none_or(|value| !managed.contains(&value))
                });
                write_skill_config_entries(target, entries);
                source.remove(SKILLS_CONFIG_KEY);
            }
            remove_toml_table_like(target_doc.as_table_mut(), source_doc.as_table());
            Ok(normalize_optional_toml(target_doc))
        }
        _ => Ok(strip_common_config_text_fallback(config_text, trimmed)),
    }
}

pub fn merge_common_config_into_config(
    config_text: &str,
    common_config_contents: &str,
) -> anyhow::Result<String> {
    let sanitized_common = sanitize_common_config_contents(common_config_contents);
    let trimmed = sanitized_common.trim();
    if trimmed.is_empty() {
        return Ok(ensure_trailing_newline(config_text.to_string()));
    }

    let mut target_doc = parse_toml_document(config_text)?;
    let profile_goals_override = target_doc
        .get("features")
        .and_then(Item::as_table_like)
        .and_then(|features| features.get("goals"))
        .and_then(Item::as_bool);
    let mut source_doc = parse_toml_document(trimmed)?;
    if let Some((target, source)) = common_skill_arrays(&mut target_doc, &mut source_doc) {
        merge_managed_skill_config(target, source);
        source.remove(SKILLS_CONFIG_KEY);
    }
    // 合并前先给 profile 侧已有的 mcp_servers 条目留一份备份（#2147）。
    let profile_mcp_servers = target_doc
        .get("mcp_servers")
        .and_then(Item::as_table_like)
        .map(|servers| {
            servers
                .iter()
                .map(|(id, item)| (id.to_string(), item.clone()))
                .collect::<HashMap<_, _>>()
        })
        .unwrap_or_default();
    merge_toml_table_like(target_doc.as_table_mut(), source_doc.as_table());
    if let Some(enabled) = profile_goals_override {
        table_mut_or_insert(&mut target_doc, "features")?["goals"] = toml_edit::value(enabled);
    }
    // 合并后校验 MCP 条目完整性并做一次修复回填（#2147）。
    repair_merged_mcp_servers(&mut target_doc, &profile_mcp_servers);
    Ok(normalize_optional_toml(target_doc))
}

/// 一条 `[mcp_servers.<id>]` 是否是一份 codex 能接受的传输配置。
///
/// codex 的 `RawMcpServerConfig` 由 `command` / `url` 是否存在推断传输方式：
/// 两者都没有（例如只剩一个 `enabled_tools`，或被合并覆盖成空表）时它会报
/// `invalid transport`，并且**不是跳过这一条，而是拒载整份 config.toml**。
/// 用户表现为「编辑通用配置后 MCP 连接配置丢失」，实际是整份配置都没加载
/// （#2147 / #1997 / #2123 同源）。
fn mcp_server_entry_has_transport(table: &dyn TableLike) -> bool {
    // 和 Codex 的判断一致：只看有没有 command / url 字符串，空串 Codex 也能加载（只是起不来那一个），
    // 不能当成残缺条目删掉。
    ["command", "url"]
        .iter()
        .any(|key| table.get(key).and_then(Item::as_str).is_some())
}

/// 落盘前的 MCP 完整性校验（#2147）。
///
/// 通用配置与 profile 配置是两份独立 TOML，表合并本身按语义递归、正常不丢键；
/// 但通用配置里可能存在历史脚本/手改留下的残缺条目（例如只写 `enabled_tools`
/// 的 `[mcp_servers.codex_app]`），它会作为新表整条并入，让 config.toml 多出一条
/// 永远加载不起来的 MCP 条目。这里做两件事：
///
/// 1. **回填**：残缺条目若在 profile 侧本来有完整定义，就用备份把它补回来——
///    这是「合并把已有连接配置弄丢」的直接修复。补的方式是**只补缺键**，不是整条
///    替换：通用配置新写的键（例如 `.env` 子表）必须留下；
/// 2. **丢弃**：回填后仍无 `command` / `url` 的条目，唯一后果是让整份配置拒载，
///    因此直接移除并记诊断日志，把故障范围从「什么都用不了」收缩到「少一个本来
///    就无法工作的条目」。
fn repair_merged_mcp_servers(doc: &mut DocumentMut, profile_servers: &HashMap<String, Item>) {
    let Some(servers) = doc.get_mut("mcp_servers").and_then(Item::as_table_like_mut) else {
        return;
    };
    let ids: Vec<String> = servers.iter().map(|(id, _)| id.to_string()).collect();
    let mut dropped: Vec<String> = Vec::new();
    let mut restored: Vec<String> = Vec::new();
    for id in ids {
        let is_valid = servers
            .get(id.as_str())
            .and_then(Item::as_table_like)
            .is_some_and(mcp_server_entry_has_transport);
        if is_valid {
            continue;
        }
        // 残缺条目：优先用 profile 侧的同名完整定义补缺（不覆盖合并进来的新键）。
        if let Some(backup) = profile_servers.get(&id)
            && backup
                .as_table_like()
                .is_some_and(mcp_server_entry_has_transport)
            && let Some(existing) = servers.get_mut(id.as_str())
        {
            fill_missing_toml_item(existing, backup);
            if existing
                .as_table_like()
                .is_some_and(mcp_server_entry_has_transport)
            {
                restored.push(id);
                continue;
            }
        }
        servers.remove(id.as_str());
        dropped.push(id);
    }
    if servers.is_empty() {
        doc.as_table_mut().remove("mcp_servers");
    }
    if dropped.is_empty() && restored.is_empty() {
        return;
    }
    // 丢弃/回填是替用户改配置，留一条诊断记录方便排障时回溯。
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "relay_config.mcp_server_entries_repaired",
        serde_json::json!({
            "restored": restored,
            "dropped": dropped,
            "reason": "mcp server entry lacked both `command` and `url`; codex rejects the whole config.toml with `invalid transport`",
        }),
    );
}

pub fn list_context_entries_from_common_config(
    common_config: &str,
) -> anyhow::Result<CodexContextEntries> {
    let normalized = normalize_duplicate_toml_text(common_config);
    let doc = parse_toml_document(&normalized)?;
    Ok(CodexContextEntries {
        mcp_servers: list_context_entries_for_table(&doc, "mcp_servers"),
        skills: list_context_entries_for_table(&doc, "skills"),
        plugins: list_context_entries_for_table(&doc, "plugins"),
    })
}

/// MCP 开关优先直接修改公共配置的原表，保留表头、注释和子表。
/// 只有 live 文件中独有的条目，才需要用该条目的原表体补入公共配置。
pub fn set_mcp_enabled_in_common_config(
    common_config: &str,
    id: &str,
    live_body: &str,
    enabled: bool,
) -> anyhow::Result<String> {
    let normalized = normalize_duplicate_toml_text(common_config);
    let mut doc = parse_toml_document(&normalized)?;
    if let Some(entry) = doc
        .get_mut("mcp_servers")
        .and_then(|servers| servers.get_mut(id))
    {
        let server = entry
            .as_table_like_mut()
            .context("MCP 条目必须是 TOML 表")?;
        crate::mcp_config::validate_codex_transport(server)?;
        crate::mcp_config::set_server_enabled(server, enabled)?;
        return Ok(normalize_optional_toml(doc));
    }
    anyhow::ensure!(
        !crate::agent_mcp::is_sse(live_body)?,
        "Codex 无法无损写入 SSE 服务"
    );
    let body = crate::mcp_config::set_mcp_body_enabled(live_body, enabled)?;
    upsert_context_entry_in_common_config(common_config, "mcp", id, &body)
}

/// 只改目标文档里这一个插件的根开关。条目仅存在于另一份配置时才复制它的原表，
/// 避免从前端展示用的表体重建 TOML，丢失子表、注释或多行字符串。
pub fn set_plugin_enabled_in_common_config(
    config: &str,
    id: &str,
    fallback_config: &str,
    enabled: bool,
) -> anyhow::Result<String> {
    anyhow::ensure!(!id.trim().is_empty(), "插件配置键不能为空");
    let mut doc = parse_toml_document(&normalize_duplicate_toml_text(config))?;
    if !doc.contains_key("plugins") {
        doc["plugins"] = toml_edit::table();
    }
    let plugins = doc["plugins"]
        .as_table_like_mut()
        .context("plugins 必须是 TOML 表")?;
    if !plugins.contains_key(id) {
        let fallback = parse_toml_document(&normalize_duplicate_toml_text(fallback_config))?;
        let original = fallback
            .get("plugins")
            .and_then(|table| table.get(id))
            .context("插件配置已变化，请刷新插件列表重试")?;
        plugins.insert(id, original.clone());
    }
    let plugin = plugins
        .get_mut(id)
        .and_then(Item::as_table_like_mut)
        .context("插件条目必须是 TOML 表")?;
    crate::mcp_config::set_server_enabled(plugin, enabled)
        .map_err(|_| anyhow::anyhow!("插件启停字段必须是布尔值"))?;
    Ok(normalize_optional_toml(doc))
}

/// 新建时检查原始键，包含内联表、停用项以及无法在列表里展示的损坏条目。
pub fn ensure_context_entry_absent(config: &str, kind: &str, id: &str) -> anyhow::Result<()> {
    let name = context_table_name(kind)?;
    let doc = parse_toml_document(&normalize_duplicate_toml_text(config))?;
    if let Some(item) = doc.get(name) {
        let table = item.as_table_like().with_context(|| format!("{name} 必须是 TOML 表"))?;
        anyhow::ensure!(
            !table.contains_key(id.trim()),
            "Codex 已有同名条目，请刷新列表后编辑。"
        );
    }
    Ok(())
}

pub fn upsert_context_entry_in_common_config(
    common_config: &str,
    kind: &str,
    id: &str,
    toml_body: &str,
) -> anyhow::Result<String> {
    let id = id.trim();
    if id.is_empty() {
        anyhow::bail!("上下文 id 不能为空");
    }
    let table_name = context_table_name(kind)?;
    let body_doc = parse_toml_document(toml_body)?;
    // #2887：残缺 mcp 条目（没有 command/url）写进去会让 Codex 拒载整份 config.toml。
    if table_name == "mcp_servers" {
        crate::mcp_config::validate_codex_transport(body_doc.as_table())?;
    }
    let normalized = normalize_duplicate_toml_text(common_config);
    let mut doc = parse_toml_document(&normalized)?;
    if !doc.as_table().contains_key(table_name) {
        doc[table_name] = toml_edit::table();
    }
    let entries = doc[table_name]
        .as_table_like_mut()
        .with_context(|| format!("{table_name} 必须是 TOML 表"))?;
    entries.insert(id, Item::Table(body_doc.as_table().clone()));
    Ok(normalize_optional_toml(doc))
}

pub fn delete_context_entry_from_common_config(
    common_config: &str,
    kind: &str,
    id: &str,
) -> anyhow::Result<String> {
    let table_name = context_table_name(kind)?;
    let normalized = normalize_duplicate_toml_text(common_config);
    let mut doc = parse_toml_document(&normalized)?;
    if let Some(table) = doc.get_mut(table_name).and_then(Item::as_table_like_mut) {
        table.remove(id.trim());
        if table.is_empty() {
            doc.as_table_mut().remove(table_name);
        }
    }
    Ok(normalize_optional_toml(doc))
}

/// 用户点了删除：从设置里彻底去掉这一条——公共配置，以及各供应商自己存的配置。
/// 切走供应商时会把 live config.toml 存进供应商配置，只删公共配置的话，切回来又会带回这一条。
pub fn delete_context_entry_from_settings(
    settings: &mut BackendSettings,
    kind: &str,
    id: &str,
) -> anyhow::Result<()> {
    let table_name = context_table_name(kind)?;
    settings.relay_context_config_contents =
        delete_context_entry_from_common_config(&settings.relay_context_config_contents, kind, id)?;
    for profile in &mut settings.relay_profiles {
        // 没有这一条的配置（包括解析不了的）原样保留，不顺手改写格式。
        let has_entry = parse_toml_document(&normalize_duplicate_toml_text(&profile.config_contents))
            .is_ok_and(|doc| {
                doc.get(table_name)
                    .and_then(Item::as_table_like)
                    .is_some_and(|table| table.contains_key(id.trim()))
            });
        if has_entry {
            profile.config_contents =
                delete_context_entry_from_common_config(&profile.config_contents, kind, id)?;
        }
    }
    Ok(())
}

/// `[[skills.config]]` 是 codex 现在的技能启停写法：一个数组，每项按 `path`（或 `name`）
/// 标识一个技能。它和 `[mcp_servers.<id>]` / `[plugins.<id>]` 这种「按 id 分表」的结构不同，
/// 不能把整个 `config` 当成一个 id 覆盖，否则用户自己写进去的条目会被模板里的几条顶掉（#3115）。
const SKILLS_CONFIG_KEY: &str = "config";

// 通用合并器按整项覆盖内联数组。两边都有 Skill 规则时须先按条目处理，
// 回填供应商快照时也要能剥离写法不同、内容相同的公共条目。
fn common_skill_arrays<'a>(
    target: &'a mut DocumentMut,
    source: &'a mut DocumentMut,
) -> Option<(&'a mut dyn TableLike, &'a mut dyn TableLike)> {
    fn skills_with_array(doc: &mut DocumentMut) -> Option<&mut dyn TableLike> {
        let skills = doc.get_mut("skills")?.as_table_like_mut()?;
        let config = skills.get(SKILLS_CONFIG_KEY)?;
        (config.is_array() || config.is_array_of_tables()).then_some(skills)
    }
    let target = skills_with_array(target)?;
    let source = skills_with_array(source)?;
    // 两边都是表数组时，沿用通用合并器的追加与剥离语义。
    if target.get(SKILLS_CONFIG_KEY)?.is_array() || source.get(SKILLS_CONFIG_KEY)?.is_array() {
        Some((target, source))
    } else {
        None
    }
}

// 与 NativeSkillConfig 的匹配条件一致：同时指定 path 和 name 时，两者都必须匹配。
fn skill_config_entry_key(entry: &Item) -> Option<(Option<&str>, Option<&str>)> {
    let entry = entry.as_table_like()?;
    let path = entry.get("path").and_then(Item::as_str).filter(|value| !value.is_empty());
    let name = entry.get("name").and_then(Item::as_str).map(str::trim).filter(|value| !value.is_empty());
    (path.is_some() || name.is_some()).then_some((path, name))
}

// 手写 config = [{…}] 和 [[skills.config]] 的规则语义相同。
// 保留原始 Item，让没有可识别键的值也能随未托管的规则一起写回。
fn skill_config_entries_of(table: &dyn TableLike) -> Vec<Item> {
    match table.get(SKILLS_CONFIG_KEY) {
        Some(Item::ArrayOfTables(entries)) => entries.iter().cloned().map(Item::Table).collect(),
        Some(Item::Value(toml_edit::Value::Array(entries))) => {
            entries.iter().cloned().map(Item::Value).collect()
        }
        _ => Vec::new(),
    }
}

fn write_skill_config_entries(table: &mut dyn TableLike, entries: Vec<Item>) {
    if entries.is_empty() {
        table.remove(SKILLS_CONFIG_KEY);
        return;
    }
    let existing = table.get(SKILLS_CONFIG_KEY);
    let as_tables = match existing {
        Some(item) => item.is_array_of_tables() && entries.iter().all(Item::is_table_like),
        None => entries.iter().all(Item::is_table),
    };
    if as_tables {
        let mut array = toml_edit::ArrayOfTables::new();
        for entry in entries {
            array.push(entry.into_table().expect("Skill 规则已确认为表"));
        }
        table.insert(SKILLS_CONFIG_KEY, Item::ArrayOfTables(array));
    } else {
        let mut array = existing.and_then(Item::as_array).cloned().unwrap_or_default();
        array.clear();
        for entry in entries {
            array.push_formatted(entry.into_value().expect("Skill 规则来自数组"));
        }
        table.insert(SKILLS_CONFIG_KEY, toml_edit::value(array));
    }
}

/// 模板（managed）里的技能条目按 `path` / `name` 覆盖同名的 live 条目，其余 live 条目原样保留。
fn merge_managed_skill_config(target: &mut dyn TableLike, managed: &dyn TableLike) {
    let managed_entries = skill_config_entries_of(managed);
    if managed_entries.is_empty() {
        return;
    }
    let mut target_entries = skill_config_entries_of(target);
    for managed_entry in managed_entries {
        if let Some(key) = skill_config_entry_key(&managed_entry) {
            if let Some(index) = target_entries.iter().rposition(|entry| skill_config_entry_key(entry) == Some(key)) {
                target_entries[index] = managed_entry;
                continue;
            }
        } else if toml_item_to_json(&managed_entry).is_some_and(|value| {
            target_entries.iter().any(|item| toml_item_to_json(item).as_ref() == Some(&value))
        }) {
            continue;
        }
        target_entries.push(managed_entry);
    }
    write_skill_config_entries(target, target_entries);
}

/// 删掉模板里出现过的技能条目（同样按 `path` / `name` 匹配），其余保留。
fn remove_managed_skill_config(target: &mut dyn TableLike, managed: &dyn TableLike) {
    let managed_entries = skill_config_entries_of(managed);
    let managed_keys: HashSet<_> = managed_entries
        .iter()
        .filter_map(skill_config_entry_key)
        .collect();
    if managed_keys.is_empty() {
        return;
    }
    let mut entries = skill_config_entries_of(target);
    let original_len = entries.len();
    entries.retain(|entry| {
        skill_config_entry_key(entry).is_none_or(|key| !managed_keys.contains(&key))
    });
    if entries.len() != original_len {
        write_skill_config_entries(target, entries);
    }
}

/// 把 live 里模板没有的技能条目补回目标（同一个技能以模板为准）。
fn preserve_unmanaged_skill_config(target: &mut dyn TableLike, live: &dyn TableLike) {
    let mut live_entries = skill_config_entries_of(live);
    if live_entries.is_empty() {
        return;
    }
    let mut target_entries = skill_config_entries_of(target);
    let existing: HashSet<_> =
        target_entries.iter().filter_map(skill_config_entry_key).collect();
    live_entries.retain(|entry| {
        skill_config_entry_key(entry).is_none_or(|key| !existing.contains(&key))
    });
    target_entries.append(&mut live_entries);
    write_skill_config_entries(target, target_entries);
}

/// 剥掉通用配置里供应商各自持有的键，丢掉历史遗留的 `[skills.<id>]` 死表，
/// 再丢掉标记为 `enabled = false` 的上下文条目，得到本次切换真正要合并进
/// config.toml 的那份通用配置。
///
/// 条目启停以条目自身的 `enabled` 为唯一依据——旧版还存在一份「按供应商勾选」的
/// selection，两套机制重叠，空的 selection 会把 live config 里的 MCP 全清空，已移除。
pub fn prepare_common_config_for_apply(common_config: &str) -> anyhow::Result<String> {
    let sanitized_common =
        strip_legacy_skill_tables(&sanitize_common_config_contents(common_config));
    let mut filtered = parse_toml_document(&sanitized_common)?;
    remove_disabled_context_tables(filtered.as_table_mut());
    Ok(normalize_optional_toml(filtered))
}

/// 调用方先持有 settings 写锁，在同一实时配置锁下完成读取、合并和发布。
/// 此处只修改并备份 config.toml。读取失败或合成结果非法时保留原文件。
pub fn update_live_context_config(
    path: &Path,
    transform: impl FnOnce(&str) -> anyhow::Result<String>,
) -> anyhow::Result<CodexContextEntries> {
    let home = path.parent().context("缺少 Codex 配置目录")?;
    let _guard = native_auth_write_guard(home)?;
    let before =
        read_optional_bytes(path).with_context(|| format!("读取 {} 失败", path.display()))?;
    let current = std::str::from_utf8(before.as_deref().unwrap_or_default())
        .with_context(|| format!("{} 不是有效的 UTF-8 文件", path.display()))?;
    let updated = transform(current)?;
    parse_toml_document(&updated).context("同步结果不是合法 TOML，已拒绝写入 live config.toml")?;
    let entries = list_context_entries_from_common_config(&updated)?;
    if updated == current || (before.is_none() && updated.trim().is_empty()) {
        return Ok(entries);
    }
    create_live_backup(home, before.as_deref(), None).context("备份 live 配置失败")?;
    anyhow::ensure!(
        read_optional_bytes(path)? == before,
        "实时配置在写入前已变更，请刷新后重试"
    );
    crate::settings::atomic_write_secret(path, updated.as_bytes())
        .context("写入 live config.toml 失败")?;
    Ok(entries)
}

pub fn sync_live_config_context_entries(
    live_config: &str,
    context_config: &str,
) -> anyhow::Result<String> {
    let normalized_live = normalize_duplicate_toml_text(live_config);
    let normalized_context = normalize_duplicate_toml_text(context_config);
    let mut live_doc = parse_toml_document(&normalized_live)?;
    if normalized_context.trim().is_empty() {
        return Ok(normalize_optional_toml(live_doc));
    }
    let mut managed_doc = parse_toml_document(&normalized_context)?;
    // #2887：managed 侧 mcp 条目被前端压扁成残缺（没有 command/url）时，
    // live 里同 id 的完整条目不能被它覆盖或删掉，否则整条 MCP 丢失甚至被
    // repair_merged_mcp_servers 清掉。这样的 id 直接从 managed 侧拿掉，
    // 后面的 remove/merge 自然不会碰 live 原条目。
    let kept_live = drop_incomplete_managed_mcp_entries(live_doc.as_table(), managed_doc.as_table_mut());
    if !kept_live.is_empty() {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "relay_config.mcp_context_entry_kept_live",
            serde_json::json!({ "ids": kept_live }),
        );
    }
    remove_managed_context_entries(live_doc.as_table_mut(), managed_doc.as_table());
    let mut context_doc = managed_doc;
    remove_disabled_context_tables(context_doc.as_table_mut());
    merge_managed_context_tables(live_doc.as_table_mut(), context_doc.as_table());
    Ok(normalize_optional_toml(live_doc))
}

/// 从 managed 文档里摘掉残缺 mcp 条目：它没有 transport 而 live 里同 id
/// 的条目有 transport 时，managed 版本整条丢弃（live 原样保留）。
/// 返回被保留的 id 列表，供诊断日志记录。
fn drop_incomplete_managed_mcp_entries(
    live: &toml_edit::Table,
    managed: &mut toml_edit::Table,
) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    let Some(live_servers) = live.get("mcp_servers").and_then(Item::as_table_like) else {
        return kept;
    };
    let Some(managed_servers) = managed.get_mut("mcp_servers").and_then(Item::as_table_like_mut)
    else {
        return kept;
    };
    let incomplete: Vec<String> = managed_servers
        .iter()
        .filter(|(_, item)| !item.as_table_like().is_some_and(mcp_server_entry_has_transport))
        .filter(|(id, _)| {
            live_servers
                .get(id)
                .and_then(Item::as_table_like)
                .is_some_and(mcp_server_entry_has_transport)
        })
        .map(|(id, _)| id.to_string())
        .collect();
    for id in incomplete {
        managed_servers.remove(id.as_str());
        kept.push(id);
    }
    kept
}

fn preserve_unmanaged_live_context_entries(
    home: &Path,
    config_text: &str,
    managed_context_config: &str,
) -> anyhow::Result<String> {
    let live_config = read_optional_text(&home.join("config.toml"))?;
    if live_config.trim().is_empty() {
        return Ok(ensure_trailing_newline(config_text.to_string()));
    }
    let mut target_doc = parse_toml_document(config_text)?;
    // live config.toml 已被上游/人工改坏时，切换供应商不应整次失败（#2478/#2500）：
    // 无法从坏文件里捞用户托管条目，就直接按新配置写出；原文件已在 write_codex_live_atomic
    // 的 create_live_backup 中备份，可手工恢复。
    let Ok(live_doc) = parse_toml_document(&live_config) else {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "relay_config.live_config_unparsable",
            serde_json::json!({ "home": home.to_string_lossy() }),
        );
        return Ok(ensure_trailing_newline(config_text.to_string()));
    };
    let managed_doc =
        parse_toml_document(&sanitize_common_config_contents(managed_context_config))?;
    preserve_unmanaged_context_tables(
        target_doc.as_table_mut(),
        live_doc.as_table(),
        managed_doc.as_table(),
    );
    Ok(normalize_optional_toml(target_doc))
}

fn merge_managed_context_tables(target: &mut toml_edit::Table, managed: &toml_edit::Table) {
    for table_name in ["mcp_servers", "skills", "plugins"] {
        merge_managed_context_table(target, managed, table_name);
    }
}

fn merge_managed_context_table(
    target: &mut toml_edit::Table,
    managed: &toml_edit::Table,
    table_name: &str,
) {
    let Some(managed_item) = managed.get(table_name) else {
        return;
    };
    let Some(managed_table) = managed_item.as_table_like() else {
        return;
    };
    if target.get(table_name).is_none() {
        target[table_name] = toml_edit::table();
    }
    let Some(target_table) = target.get_mut(table_name).and_then(Item::as_table_like_mut) else {
        target[table_name] = managed_item.clone();
        return;
    };
    if table_name == "skills" {
        merge_managed_skill_config(target_table, managed_table);
    }
    for (id, item) in managed_table.iter() {
        if table_name == "skills" && id == SKILLS_CONFIG_KEY {
            continue;
        }
        target_table.insert(id, item.clone());
    }
}

fn remove_managed_context_entries(target: &mut toml_edit::Table, managed: &toml_edit::Table) {
    for table_name in ["mcp_servers", "skills", "plugins"] {
        remove_managed_context_entry_table(target, managed, table_name);
    }
}

fn remove_managed_context_entry_table(
    target: &mut toml_edit::Table,
    managed: &toml_edit::Table,
    table_name: &str,
) {
    let Some(managed_item) = managed.get(table_name) else {
        return;
    };
    let Some(managed_table) = managed_item.as_table_like() else {
        return;
    };
    let Some(target_table) = target.get_mut(table_name).and_then(Item::as_table_like_mut) else {
        return;
    };
    if table_name == "skills" {
        remove_managed_skill_config(target_table, managed_table);
    }
    for (id, _) in managed_table.iter() {
        if table_name == "skills" && id == SKILLS_CONFIG_KEY {
            continue;
        }
        target_table.remove(id);
    }
}

fn preserve_unmanaged_context_tables(
    target: &mut toml_edit::Table,
    live: &toml_edit::Table,
    managed: &toml_edit::Table,
) {
    for table_name in ["mcp_servers", "skills", "plugins"] {
        preserve_unmanaged_context_table(target, live, managed, table_name);
    }
}

fn preserve_unmanaged_context_table(
    target: &mut toml_edit::Table,
    live: &toml_edit::Table,
    managed: &toml_edit::Table,
    table_name: &str,
) {
    let Some(live_item) = live.get(table_name) else {
        return;
    };
    let Some(live_table) = live_item.as_table_like() else {
        return;
    };
    if target.get(table_name).is_none() {
        target[table_name] = toml_edit::table();
    }
    let Some(target_table) = target.get_mut(table_name).and_then(Item::as_table_like_mut) else {
        return;
    };
    if table_name == "skills" {
        preserve_unmanaged_skill_config(target_table, live_table);
    }
    let managed_ids = managed
        .get(table_name)
        .and_then(Item::as_table_like)
        .map(|table| {
            table
                .iter()
                .map(|(id, _)| id.to_string())
                .collect::<HashSet<_>>()
        })
        .unwrap_or_default();
    for (id, item) in live_table.iter() {
        if table_name == "skills" && id == SKILLS_CONFIG_KEY {
            continue;
        }
        if !managed_ids.contains(id) && target_table.get(id).is_none() {
            target_table.insert(id, item.clone());
        }
    }
}

/// 以目标（模板）为准、不被 live 同 id 旧副本覆盖的 `[mcp_servers.<id>]`：
/// Codex 桌面版自己的 `codex_app`（端口随实例生成），以及 Codex++ 托管的 MCP 条目
/// （协作 / dsh 插件 / 拓展创作 / 电脑控制，各自的 `ManagedMcp.server_id`）——
/// 这些条目由生成方按当前实例补全，live 里的旧端口 / 旧路径是过期值（#3016）。
const CODEX_PLUS_OWNED_MCP_SERVER_IDS: &[&str] = &[
    "codex_app",
    crate::agent_collaboration::integration::SERVER_ID,
    crate::dsh_plugins::SERVER_ID,
    crate::extension_creator::SERVER_ID,
    crate::extension_creator::LEGACY_SERVER_ID,
    crate::computer_use::SERVER_ID,
    crate::computer_use::BROWSER_SERVER_ID,
    crate::computer_use::CODEX_SERVER_ID,
];

/// 停用的托管条目不写进 live。只对 MCP（以及遗留的 `[skills.<id>]`）这样做：
/// 插件不能删——Codex 把「config.toml 里没有 `[plugins."<id>"]`」当成「未安装」，
/// 停用必须写成 `enabled = false`；删掉后内置插件（`*@openai-bundled`）会被 Codex
/// 当作启用重新装回，界面上的停用、编辑成 `enabled = false` 也就都白做了（#3115）。
fn remove_disabled_context_tables(table: &mut toml_edit::Table) {
    for table_name in ["mcp_servers", "skills"] {
        let Some(item) = table.get_mut(table_name) else {
            continue;
        };
        let Some(context_table) = item.as_table_like_mut() else {
            continue;
        };
        let disabled_ids: Vec<String> = context_table
            .iter()
            .filter_map(|(id, item)| {
                let enabled = item.as_table_like().map(context_entry_enabled).unwrap_or(true);
                (!enabled).then_some(id.to_string())
            })
            .collect();
        for id in disabled_ids {
            context_table.remove(&id);
        }
    }
}

fn write_codex_live_atomic(
    home: &Path,
    config_text: Option<&str>,
    auth_bytes: Option<&[u8]>,
) -> anyhow::Result<RelayApplyResult> {
    write_codex_live_atomic_with_settings(home, config_text, auth_bytes, None)
}

fn write_codex_live_atomic_with_settings(
    home: &Path,
    config_text: Option<&str>,
    auth_bytes: Option<&[u8]>,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<RelayApplyResult> {
    let result = write_codex_live_atomic_with_writer_and_settings(
        home,
        config_text,
        auth_bytes,
        settings,
        crate::settings::atomic_write_secret,
    )?;
    if config_text.is_some() {
        // 「工作位置：WSL」同步开着时把新配置带到 WSL 侧（#3235）；后台线程做，非 Windows 不动。
        crate::wsl_sync::sync_after_codex_write(home);
    }
    Ok(result)
}

#[cfg(test)]
fn write_codex_live_atomic_with(
    home: &Path,
    config_text: Option<&str>,
    auth_bytes: Option<&[u8]>,
    write: impl FnMut(&Path, &[u8]) -> anyhow::Result<()>,
) -> anyhow::Result<RelayApplyResult> {
    write_codex_live_atomic_with_writer_and_settings(home, config_text, auth_bytes, None, write)
}

fn write_codex_live_atomic_with_writer_and_settings(
    home: &Path,
    config_text: Option<&str>,
    auth_bytes: Option<&[u8]>,
    settings: Option<&BackendSettings>,
    mut write: impl FnMut(&Path, &[u8]) -> anyhow::Result<()>,
) -> anyhow::Result<RelayApplyResult> {
    let _official_guard = reentrant_official_native_auth_write_guard(home)?;
    let _config_guard = native_auth_write_guard(home)?;
    let config_path = home.join("config.toml");
    let auth_path = home.join("auth.json");
    let old_auth = read_optional_bytes(&auth_path)?;
    let old_config = read_optional_bytes(&config_path)?;
    let is_default_home = crate::native_auth::is_default_home(home);
    let loaded_settings;
    let default_settings = if is_default_home {
        match settings {
            Some(settings) => Some(settings),
            None => {
                loaded_settings = SettingsStore::default().load()?;
                Some(&loaded_settings)
            }
        }
    } else {
        None
    };
    let chatgpt_compat_active = default_settings
        .is_some_and(|settings| settings.chatgpt_compat_enabled)
        && crate::chatgpt_compat_apply::written();
    #[cfg(windows)]
    let normalized_config_text = config_text.map(normalize_config_text_for_write);
    #[cfg(windows)]
    let config_text = normalized_config_text.as_deref();

    let mut released_gate = None;
    let config_text = match config_text {
        Some(config_text) => {
            let config_text = prepare_live_app_settings(home, config_text, &mut released_gate)?;
            let config_text = preserve_live_marketplace_configs(home, &config_text)?;
            let mut doc = parse_toml_document(&config_text)?;
            repair_flattened_hook_array_tables(&mut doc);
            let live = read_optional_text(&config_path)?;
            let had_managed = parse_toml_document(&live)
                .is_ok_and(|live| live.get("model_providers").and_then(|providers| providers.get(MANAGED_SESSION_PROVIDER)).is_some());
            sync_managed_session_provider(&mut doc, had_managed);
            repair_flattened_hook_array_tables(&mut doc);
            let rendered = ensure_trailing_newline(doc.to_string());
            let projected = match default_settings {
                Some(settings) => crate::native_auth::project_native_auth_config_for_settings(
                    home, &rendered, settings,
                )?,
                None => rendered,
            };
            let projected = if chatgpt_compat_active {
                crate::chatgpt_compat_apply::project_config_contents(home, &projected)?
            } else {
                projected
            };
            Some(ensure_trailing_newline(projected))
        }
        None => None,
    };
    let config_text = config_text.as_deref();

    let allow_local_login = config_text.map_or_else(
        || crate::chatgpt_compat_apply::uses_custom_provider(home).unwrap_or(false),
        crate::chatgpt_compat_apply::config_supports_local_login,
    );
    let apply_native_selection = default_settings
        .is_some_and(|settings| settings.native_auth_selection.is_some());
    let auth_bytes = auth_bytes.or_else(|| {
        apply_native_selection.then(|| old_auth.as_deref().unwrap_or(b"{}"))
    });
    let projected_auth = auth_bytes.zip(default_settings)
        .map(|(bytes, settings)| {
            let proposed = std::str::from_utf8(bytes).context("auth.json 不是有效 UTF-8")?;
            crate::native_auth::project_native_auth_with_local_login(
                home,
                proposed,
                allow_local_login,
                settings,
            )
        })
        .transpose()?;
    let auth_bytes = projected_auth.as_deref().map(str::as_bytes).or(auth_bytes);

    if let Some(config_text) = config_text {
        validate_toml_config(config_text, &config_path)?;
    }
    if let Some(auth_bytes) = auth_bytes {
        validate_auth_json(auth_bytes, &auth_path)?;
    }

    let auth_changed = auth_bytes.is_some_and(|bytes| old_auth.as_deref() != Some(bytes));
    let config_changed =
        config_text.is_some_and(|text| old_config.as_deref() != Some(text.as_bytes()));
    if !auth_changed && !config_changed && released_gate.is_none() {
        return Ok(RelayApplyResult::from_live(home, None, Vec::new()));
    }
    let backup_path = create_live_backup(home, old_config.as_deref(), old_auth.as_deref())?;
    let mut changes = Vec::new();

    if auth_changed && let Some(auth_bytes) = auth_bytes {
        if read_optional_bytes(&auth_path)? != old_auth {
            anyhow::bail!("原生登录已被其他进程更新，已停止覆盖，请重试");
        }
        if let Err(error) = write(&auth_path, auth_bytes) {
            return Err(error.context("写入 auth.json 失败"));
        }
        changes.push(RelayFileChange {
            path: _config_guard.key.join("auth.json"),
            written: Some(auth_bytes.to_vec()),
            before: old_auth,
        });
    }

    if config_changed && let Some(config_text) = config_text {
        let result = (|| {
            if read_optional_bytes(&config_path)? != old_config {
                anyhow::bail!("config.toml 已被其他进程更新，已停止覆盖，请重试");
            }
            write(&config_path, config_text.as_bytes())
        })();
        if let Err(error) = result {
            if let Some(auth) = changes.first()
                && let Err(restore_error) = auth.restore()
            {
                return Err(error.context(format!("写入 config.toml 失败；恢复 auth.json 也失败：{restore_error}")));
            }
            // atomic_write leaves the previous config intact on failure. Never overwrite
            // another process's config or newer OAuth generation with a stale backup.
            return Err(error.context("写入 config.toml 失败"));
        }
        changes.push(RelayFileChange {
            path: _config_guard.key.join("config.toml"),
            before: old_config,
            written: Some(config_text.as_bytes().to_vec()),
        });
    }

    let mut result = RelayApplyResult::from_live(home, backup_path, changes);
    let commit = (|| -> anyhow::Result<()> {
        if auth_changed && let Some((settings, auth)) = default_settings.zip(projected_auth.as_deref()) {
            result.projection = crate::native_auth::commit_live_projection(
                home, crate::native_auth::selection_account_ref(settings), auth,
            )?;
        }
        if let Some(change) = released_gate {
            anyhow::ensure!(
                read_optional_bytes(&change.path)? == change.before,
                "multi_agent_v2 原值存档已更新，请重试"
            );
            std::fs::remove_file(&change.path).context("清理 multi_agent_v2 原值存档失败")?;
            result.changes.push(change);
        }
        Ok(())
    })();
    if let Err(error) = commit {
        if let Err(restore_error) = result.rollback_live() {
            return Err(error.context(format!("应用配置失败，回滚实时文件失败：{restore_error}")));
        }
        return Err(error);
    }
    Ok(result)
}

/// 目录与闸门存档可能先于实时配置写入。内部失败就地恢复，外部校验或重启失败
/// 则和配置一起按写入的确切字节回滚，避免覆盖此后其他写入者的修改。
fn with_model_catalog_rollback(
    operation: impl FnOnce(&mut Vec<RelayFileChange>) -> anyhow::Result<RelayApplyResult>,
) -> anyhow::Result<RelayApplyResult> {
    let mut changes = Vec::new();
    match operation(&mut changes) {
        Ok(mut result) => {
            changes.append(&mut result.changes);
            result.changes = changes;
            Ok(result)
        }
        Err(error) => {
            let mut failures = Vec::new();
            for change in changes.iter().rev() {
                if let Err(restore_error) = change.restore() {
                    failures.push(format!("{}：{restore_error}", change.path.display()));
                }
            }
            if !failures.is_empty() {
                return Err(error.context(format!("恢复模型目录失败：{}", failures.join("；"))));
            }
            Err(error)
        }
    }
}

fn write_catalog_file(
    changes: &mut Vec<RelayFileChange>,
    path: &Path,
    contents: &[u8],
) -> anyhow::Result<()> {
    let path = std::path::absolute(path)?;
    let before = read_optional_bytes(&path)?;
    if before.as_deref() == Some(contents) {
        return Ok(());
    }
    crate::settings::atomic_write(&path, contents)?;
    changes.push(RelayFileChange {
        path,
        before,
        written: Some(contents.to_vec()),
    });
    Ok(())
}

fn preserve_live_marketplace_configs(home: &Path, config_text: &str) -> anyhow::Result<String> {
    let live_config = read_optional_text(&home.join("config.toml"))?;
    let mut target = parse_toml_document(config_text)?;
    remove_legacy_official_marketplace_overrides(home, &mut target);
    if live_config.trim().is_empty() {
        return Ok(ensure_trailing_newline(target.to_string()));
    }

    // live 文件损坏时不能让整次切换失败（#2478/#2500）：跳过补回，按新配置写出；
    // 原文件在 write_codex_live_atomic 里已备份。
    let Ok(live) = parse_toml_document(&normalize_duplicate_toml_text(&live_config)) else {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "relay_config.live_config_unparsable",
            serde_json::json!({ "home": home.to_string_lossy(), "step": "marketplaces" }),
        );
        return Ok(ensure_trailing_newline(target.to_string()));
    };
    let Some(live_marketplaces) = live.get("marketplaces").and_then(Item::as_table_like) else {
        return Ok(ensure_trailing_newline(target.to_string()));
    };
    if live_marketplaces.is_empty() {
        return Ok(ensure_trailing_newline(target.to_string()));
    }

    if target.get("marketplaces").is_none() {
        target["marketplaces"] = toml_edit::table();
    }
    if target
        .get("marketplaces")
        .and_then(Item::as_table_like)
        .is_none()
    {
        target["marketplaces"] = toml_edit::table();
    }
    let Some(target_marketplaces) = target
        .get_mut("marketplaces")
        .and_then(Item::as_table_like_mut)
    else {
        return Ok(ensure_trailing_newline(target.to_string()));
    };

    for (name, marketplace) in live_marketplaces.iter() {
        if target_marketplaces.get(name).is_none() {
            target_marketplaces.insert(name, marketplace.clone());
        }
    }

    remove_legacy_official_marketplace_overrides(home, &mut target);
    Ok(ensure_trailing_newline(target.to_string()))
}

/// 旧版把官方目录注册成同名自定义市场，会使原生安装状态被保留名策略过滤。
/// 只清理由本工具历史使用的目录，保留插件启用项与用户自己的市场。
fn remove_legacy_official_marketplace_overrides(home: &Path, doc: &mut DocumentMut) -> bool {
    let Some(markets) = doc.get_mut("marketplaces").and_then(Item::as_table_like_mut) else {
        return false;
    };
    let legacy_root = home.join(".tmp").join("plugins");
    let legacy_root = legacy_root.to_string_lossy().replace('\\', "/");
    let legacy_root = legacy_root.trim_start_matches("//?/");
    let mut changed = false;
    for name in ["openai-curated", "openai-api-curated"] {
        let managed = markets
            .get(name)
            .and_then(Item::as_table_like)
            .is_some_and(|market| {
                let source = market.get("source").and_then(Item::as_str).unwrap_or_default();
                let source = source.replace('\\', "/");
                market.get("source_type").and_then(Item::as_str) == Some("local")
                    && source.trim_start_matches("//?/") == legacy_root
            });
        if managed {
            markets.remove(name);
            changed = true;
        }
    }
    changed
}

pub fn cleanup_legacy_official_marketplace_overrides_in_home(home: &Path) -> anyhow::Result<bool> {
    let config_path = home.join("config.toml");
    if !config_path.exists() {
        return Ok(false);
    }
    let _guard = native_auth_write_guard(home)?;
    let text = read_optional_text(&config_path)?;
    let mut doc = parse_toml_document(&text)
        .map_err(|_| anyhow::anyhow!("Codex 配置格式错误，未修复历史插件市场注册"))?;
    if !remove_legacy_official_marketplace_overrides(home, &mut doc) {
        return Ok(false);
    }
    if read_optional_text(&config_path)? != text {
        anyhow::bail!("Codex 配置已被其他窗口更新，请刷新插件列表重试");
    }
    crate::settings::atomic_write_secret(
        &config_path,
        ensure_trailing_newline(doc.to_string()).as_bytes(),
    )?;
    Ok(true)
}

fn active_provider_id(doc: &DocumentMut) -> Option<String> {
    doc.get("model_provider")
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .map(ToString::to_string)
}

fn active_or_default_provider_id(doc: &DocumentMut) -> String {
    active_provider_id(doc)
        .filter(|provider| {
            is_custom_provider_id(provider) && !LEGACY_RELAY_PROVIDERS.contains(&provider.as_str())
        })
        .unwrap_or_else(|| RELAY_PROVIDER.to_string())
}

fn is_custom_provider_id(provider: &str) -> bool {
    !provider.is_empty() && !RESERVED_MODEL_PROVIDER_IDS.contains(&provider)
}

fn provider_table_exists(doc: &DocumentMut, provider_id: &str) -> bool {
    doc.get("model_providers")
        .and_then(Item::as_table)
        .and_then(|table| table.get(provider_id))
        .is_some()
}

pub(crate) fn parse_toml_document(contents: &str) -> anyhow::Result<DocumentMut> {
    let contents = contents.trim_start_matches('\u{feff}');
    if contents.trim().is_empty() {
        Ok(DocumentMut::new())
    } else {
        // 解析错误不带原文（那一行可能是 Key），只报行列。
        contents.parse::<DocumentMut>().map_err(|error| {
            crate::gateway::restore::toml_syntax_error("config.toml", contents, error.span())
        })
    }
}

fn remove_provider_specific_common_keys(table: &mut dyn TableLike) {
    for key in PROVIDER_SPECIFIC_COMMON_ROOT_KEYS {
        table.remove(key);
    }
    let sensitive_keys: Vec<String> = table
        .iter()
        .map(|(key, _)| key.to_string())
        .filter(|key| is_provider_credential_root_key(key))
        .collect();
    for key in sensitive_keys {
        table.remove(&key);
    }
    table.remove("model_providers");
}

pub(crate) fn is_provider_specific_common_root_key(key: &str) -> bool {
    let key = key.trim().trim_matches(['\"', '\'']);
    PROVIDER_SPECIFIC_COMMON_ROOT_KEYS.contains(&key) || is_provider_credential_root_key(key)
}

fn is_provider_credential_root_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    matches!(
        key.as_str(),
        "api_key" | "access_token" | "bearer_token" | "experimental_bearer_token"
    ) || key.ends_with("_api_key")
        || key.ends_with("_access_token")
        || key.ends_with("_bearer_token")
}

fn sanitize_common_config_text_fallback(common_config: &str) -> String {
    let mut kept = Vec::new();
    let mut in_root = true;
    let mut skipping_model_providers = false;

    for line in common_config.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_root = false;
            skipping_model_providers =
                trimmed == "[model_providers]" || trimmed.starts_with("[model_providers.");
            if skipping_model_providers {
                continue;
            }
        } else if skipping_model_providers {
            continue;
        }

        if in_root {
            if let Some((key, _)) = trimmed.split_once('=') {
                if is_provider_specific_common_root_key(key) {
                    continue;
                }
            }
        }

        kept.push(line);
    }

    normalize_text_toml(kept.join("\n"))
}

fn normalize_text_toml(contents: String) -> String {
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        ensure_trailing_newline(trimmed.to_string())
    }
}

pub fn strip_legacy_skill_tables(contents: &str) -> String {
    let Ok(mut doc) = parse_toml_document(contents) else {
        return contents.to_string();
    };
    let Some(skills) = doc.as_table_mut().get_mut("skills") else {
        return contents.to_string();
    };
    let Some(table) = skills.as_table_like_mut() else {
        return contents.to_string();
    };
    let legacy_ids: Vec<String> = table
        .iter()
        .filter(|(_, item)| item.is_table_like())
        .map(|(id, _)| id.to_string())
        .collect();
    for id in legacy_ids {
        table.remove(&id);
    }
    if table.is_empty() {
        doc.as_table_mut().remove("skills");
    }
    normalize_optional_toml(doc)
}

pub fn normalize_config_text(contents: &str) -> String {
    normalize_duplicate_toml_text(contents)
}

/// 多开预检和原地修改允许合并旧版重复表，但不能丢弃无法解析的行或回显凭据。
pub fn parse_isolated_instance_config(contents: &str) -> anyhow::Result<DocumentMut> {
    parse_toml_document(contents).or_else(|error| merge_duplicate_toml_blocks(contents).ok_or(error))
}

/// 模板里可能包含完整的 TOML 示例。只移动解析树中真实的上下文表，
/// 不把多行字符串、数组续行或注释当成分界线。
pub fn split_context_config_sections(config: &str) -> (String, String) {
    let mut common = match parse_toml_document(config) {
        Ok(doc) => doc,
        Err(_) => match merge_duplicate_toml_blocks(config) {
            Some(doc) => doc,
            None => return (config.to_string(), String::new()),
        },
    };
    let mut context = DocumentMut::new();
    for name in ["mcp_servers", "skills", "plugins"] {
        let has_entries = common.get(name).and_then(Item::as_table_like)
            .is_some_and(|table| table.iter().any(|(_, item)| item.is_table_like()));
        if has_entries && let Some(table) = common.as_table_mut().remove(name) {
            context.as_table_mut().insert(name, table);
        }
    }
    (
        normalize_text_toml(common.to_string()),
        normalize_text_toml(context.to_string()),
    )
}

/// 把可能含重复表头/重复根键的文本，折叠成一份合法、去重的 TOML。
///
/// 历史实现是逐行文本去重：按表头整行字符串匹配，撞见第二次出现的 `[header]`
/// 就把该表体整段丢弃。这在语义上是错的——`[mcp_servers.node_repl]`（带正确的
/// `.env` 子表）和其后一个裸的 `[mcp_servers]`（空表头，来自历史脚本/手改残留）
/// 是两个不同的表头字符串，行级去重完全看不到它们其实是同一棵 TOML 树上的父子
/// 关系；反过来，若两次出现的是同一个表头但各自只写了部分字段，行级去重会把后一
/// 份连同它独有的字段整段丢弃，而不是把两份合并。真实故障（Codex `config.toml`
/// 反复复现 `invalid transport`）就是这条路径把裸 env 变量和 `.env` 子表的残留
/// 一起原样保留进了最终文件。
///
/// 改成按顶层表头切块 + 用已有的 `merge_toml_table_like` 做语义合并：每块单独
/// 解析成 `DocumentMut`（块内容本身必须是合法 TOML），后出现的块合并进先出现的
/// 同名表（标量后写覆盖前写，子表递归合并、不清空），根键重复时也是后写覆盖。
/// 任何一块解析失败就说明输入本身已经坏到不是逐块可解析的程度，退回历史的逐行
/// 丢弃策略，不让这次修复反而让原本能跑的输入报错。
fn normalize_duplicate_toml_text(contents: &str) -> String {
    // 合法配置无需分块。按行推测重复表头会破坏字符串内的同名示例。
    if let Ok(doc) = parse_toml_document(contents) {
        return normalize_optional_toml(doc);
    }
    match merge_duplicate_toml_blocks(contents) {
        Some(merged) => normalize_optional_toml(merged),
        None => normalize_duplicate_toml_text_line_fallback(contents),
    }
}

/// 按不带前导空白的 `[table]` / `[[array_table]]` 行、以及根级重复键，切成若干
/// 独立可解析的 TOML 片段，再逐块 parse 后语义合并。
///
/// 只按表头切块不够：`model = "a"\nmodel = "b"\n` 两行根键都落在同一个块里，
/// 直接喂给 `DocumentMut::parse` 会因为 TOML 语法本身不允许根级重复键而整体
/// 解析失败。所以还要在「当前块的根级部分已经出现过这个 key」时，先切出一个
/// 新块，让后一次赋值单独成块参与合并（合并语义是后写覆盖前写）。
fn merge_duplicate_toml_blocks(contents: &str) -> Option<DocumentMut> {
    let mut blocks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_in_root = true;
    let mut current_root_keys: HashSet<String> = HashSet::new();
    // 当前块的表头路径。父表头与它的真子表必须留在同一块里一起解析：子表
    // 如果单独成块，toml_edit 会把父级数组表隐式降级成普通表，合并阶段整棵
    // 数组表被覆盖，外层表头随之不再打印。
    let mut current_header_path: Option<String> = None;
    // 当前块内已声明过的标准表（非数组表）路径。同一个块里重复声明同一个
    // 标准表会让整块 TOML 解析失败，随后整体退回逐行去重、丢掉后出现的字段。
    let mut current_declared_headers: HashSet<String> = HashSet::new();

    for line in contents.lines() {
        let trimmed = line.trim();
        let is_new_table_header = trimmed.starts_with('[') && trimmed.ends_with(']');

        if is_new_table_header {
            let header_path = toml_header_path_of_line(trimmed);
            let is_strict_child = match (current_header_path.as_deref(), header_path) {
                (Some(parent), Some(child)) => is_strict_toml_child_path(parent, child),
                _ => false,
            };
            let is_array_table = trimmed.starts_with("[[");
            // 同一块里重复声明同一个标准表会让整块解析失败（真实故障：两个
            // [mcp_servers.node_repl] 各写一部分键），随后整体退回逐行去重，
            // 把后出现的那段字段整段丢掉。数组表允许重复声明，不参与判定。
            let is_repeated_standard_table = match header_path {
                Some(path) if !is_array_table => current_declared_headers.contains(path),
                _ => false,
            };

            if !is_strict_child || is_repeated_standard_table {
                if !current.trim().is_empty() {
                    blocks.push(std::mem::take(&mut current));
                }
                current_in_root = false;
                current_root_keys.clear();
                current_declared_headers.clear();
                current_header_path = header_path.map(str::to_string);
            }
            if let Some(path) = header_path {
                if !is_array_table {
                    current_declared_headers.insert(path.to_string());
                }
            }
        } else if current_in_root && !trimmed.is_empty() && !trimmed.starts_with('#') {
            if let Some((key, _)) = trimmed.split_once('=') {
                let key = key.trim().to_string();
                if !key.is_empty() && !current_root_keys.insert(key) {
                    // 同一个根键在当前块里再次出现：先把当前块切出去，
                    // 让这一行作为新块的第一行，参与合并时以「后写」身份覆盖前值。
                    if !current.trim().is_empty() {
                        blocks.push(std::mem::take(&mut current));
                    }
                    current_root_keys.clear();
                }
            }
        }

        current.push_str(line);
        current.push('\n');
    }
    if !current.trim().is_empty() {
        blocks.push(current);
    }

    let mut merged = DocumentMut::new();
    for block in blocks {
        if let Ok(block_doc) = block.parse::<DocumentMut>() {
            merge_recovered_block(merged.as_table_mut(), block_doc.as_table());
            continue;
        }
        // 单块解析失败时只降级这一块（块内逐行去重后再试），而不是让整体退回
        // 全局逐行去重，避免一处坏块把其它块里已经解析好的字段一起丢掉。
        let repaired = dedupe_duplicate_headers_within_block(&block);
        let block_doc: DocumentMut = repaired.parse().ok()?;
        merge_recovered_block(merged.as_table_mut(), block_doc.as_table());
    }
    // 各块独立解析，位置都从 1 开始。统一位置后按树序输出，避免子表排到父表之前。
    struct TreeOrder;
    impl toml_edit::visit_mut::VisitMut for TreeOrder {
        fn visit_table_mut(&mut self, table: &mut toml_edit::Table) {
            table.set_position(0);
            toml_edit::visit_mut::visit_table_mut(self, table);
        }
    }
    toml_edit::visit_mut::VisitMut::visit_document_mut(&mut TreeOrder, &mut merged);
    Some(merged)
}

// #4045: 父数组表和子表之间可能夹着其他表。单独解析子块会生成隐式父表，
// 它指向前面最近一条数组元素，不能像独立配置那样覆盖整个数组。
fn merge_recovered_block(target: &mut toml_edit::Table, block: &toml_edit::Table) {
    for (key, item) in block.iter() {
        let Some(existing) = target.get_mut(key) else {
            target.insert(key, item.clone());
            continue;
        };
        if let Some(child) = item.as_table().filter(|table| table.is_implicit()) {
            let parent = match existing {
                Item::ArrayOfTables(groups) => groups.iter_mut().last(),
                Item::Table(table) => Some(table),
                _ => None,
            };
            if let Some(parent) = parent {
                merge_recovered_block(parent, child);
                continue;
            }
        }
        merge_toml_item(existing, item);
    }
}

/// 单块级别的降级：在这一个块内部按整行表头字符串去重，保留首次出现的表头
/// 及其表体，丢弃重复表头与它后面的表体。只在整块解析失败时对该块使用，
/// 不改变其它块已经解析好的结果。
fn dedupe_duplicate_headers_within_block(block: &str) -> String {
    let mut seen_headers = HashSet::new();
    let mut kept = Vec::new();
    let mut skipping_duplicate_table = false;
    for line in block.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            skipping_duplicate_table = !seen_headers.insert(trimmed.to_string());
            if skipping_duplicate_table {
                continue;
            }
            kept.push(line);
            continue;
        }
        if skipping_duplicate_table {
            continue;
        }
        kept.push(line);
    }
    kept.join("\n")
}

/// 取出表头行括号里的路径；不是表头行时返回 None。
fn toml_header_path_of_line(trimmed: &str) -> Option<&str> {
    let inner = if let Some(rest) = trimmed.strip_prefix("[[") {
        rest.strip_suffix("]]")?
    } else if let Some(rest) = trimmed.strip_prefix('[') {
        rest.strip_suffix(']')?
    } else {
        return None;
    };
    let path = inner.trim();
    if path.is_empty() { None } else { Some(path) }
}

/// 子表路径判定必须按点分段多出一级，而不是字符串前缀。
fn is_strict_toml_child_path(parent: &str, child: &str) -> bool {
    match child.strip_prefix(parent) {
        Some(rest) => rest.strip_prefix('.').is_some_and(|tail| !tail.is_empty()),
        None => false,
    }
}

/// 逐块合并失败时的保底路径：原历史实现，逐行文本去重（丢弃后出现的重复表头/
/// 根键），保证至少不比修复前更差。
fn normalize_duplicate_toml_text_line_fallback(contents: &str) -> String {
    let mut seen_root_keys = HashSet::new();
    let mut seen_headers = HashSet::new();
    let mut kept = Vec::new();
    let mut skipping_duplicate_table = false;
    let mut in_root = true;

    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_root = false;
            skipping_duplicate_table = !seen_headers.insert(trimmed.to_string());
            if skipping_duplicate_table {
                continue;
            }
            kept.push(line);
            continue;
        }

        if skipping_duplicate_table {
            continue;
        }

        if in_root && !trimmed.is_empty() && !trimmed.starts_with('#') {
            if let Some((key, _)) = trimmed.split_once('=') {
                let key = key.trim();
                if !key.is_empty() && !key.contains('.') && !seen_root_keys.insert(key.to_string())
                {
                    continue;
                }
            }
        }

        kept.push(line);
    }

    normalize_text_toml(kept.join("\n"))
}

fn strip_common_config_text_fallback(config_text: &str, common_config: &str) -> String {
    let normalized = normalize_duplicate_toml_text(config_text);
    let anchors = common_config_anchors(common_config);
    if anchors.root_keys.is_empty() && anchors.table_headers.is_empty() {
        return normalized;
    }

    let mut kept = Vec::new();
    let mut skipping_table = false;

    for line in normalized.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            skipping_table = anchors.table_headers.contains(trimmed);
            if skipping_table {
                continue;
            }
            kept.push(line);
            continue;
        }

        if skipping_table {
            continue;
        }

        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            if let Some((key, _)) = trimmed.split_once('=') {
                if anchors.root_keys.contains(key.trim()) {
                    continue;
                }
            }
        }

        kept.push(line);
    }

    normalize_text_toml(kept.join("\n"))
}

struct CommonConfigAnchors {
    root_keys: HashSet<String>,
    table_headers: HashSet<String>,
}

fn common_config_anchors(common_config: &str) -> CommonConfigAnchors {
    let mut root_keys = HashSet::new();
    let mut table_headers = HashSet::new();
    let mut in_root = true;

    for line in common_config.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_root = false;
            table_headers.insert(trimmed.to_string());
            continue;
        }

        if in_root && !trimmed.is_empty() && !trimmed.starts_with('#') {
            if let Some((key, _)) = trimmed.split_once('=') {
                let key = key.trim();
                if !key.is_empty() {
                    root_keys.insert(key.to_string());
                }
            }
        }
    }

    CommonConfigAnchors {
        root_keys,
        table_headers,
    }
}

fn validate_toml_config(config_text: &str, path: &Path) -> anyhow::Result<()> {
    let config_text = config_text.trim_start_matches('\u{feff}');
    if config_text.trim().is_empty() {
        return Ok(());
    }
    let config = config_text
        .parse::<toml::Table>()
        .with_context(|| format!("{} 不是有效 TOML", path.display()))?;
    // #4045: 孤立的 [[hooks.Event.hooks]] 仍是合法 TOML，但 Codex 要求事件为数组。
    if let Some(hooks) = config.get("hooks").and_then(toml::Value::as_table) {
        for &event in crate::user_scripts::EXTENSION_HOOK_EVENTS {
            if hooks.get(event).and_then(toml::Value::as_table)
                .is_some_and(|table| table.contains_key("hooks"))
            {
                anyhow::bail!("{} 中 hooks.{event} 必须是数组，请检查 [[hooks.{event}]] 表头", path.display());
            }
        }
    }
    Ok(())
}

fn normalize_config_text_for_write(config_text: &str) -> String {
    config_text.trim_start_matches('\u{feff}').to_string()
}

/// 修复旧写入链路把 `[[hooks.Event]]` 压成 `[hooks.Event]` 的形状。
///
/// TOML 允许直接声明 `[[hooks.Event.hooks]]`，这会把缺失的父级隐式建成普通表。
/// Codex 的 hooks schema 要求事件本身是数组表，所以落盘前把这种可识别的残形
/// 包回一个数组表。`hooks.state` 是普通表，保持原样。
pub(crate) fn repair_flattened_hook_array_tables(doc: &mut DocumentMut) -> bool {
    let Some(hooks) = doc.get_mut("hooks").and_then(Item::as_table_mut) else {
        return false;
    };
    let mut changed = false;
    for (key, item) in hooks.iter_mut() {
        let event = key.get();
        let Item::Table(table) = item else { continue };
        if event == "state" {
            continue;
        }
        let Some(actions) = table.get("hooks").filter(|a| a.is_array_of_tables() || a.is_array()) else {
            continue;
        };
        if table.is_implicit() {
            // 不为不完整的孤立动作猜测分组，留给写入前校验拒绝。
            if table.len() != 1 || !crate::extension_hooks::can_restore_hook_actions(actions, event) {
                continue;
            }
            if let Some(position) = actions.as_array_of_tables()
                .and_then(|a| a.get(0))
                .and_then(toml_edit::Table::position)
            {
                table.set_position(position);
            }
            table.set_implicit(false);
        }
        let mut groups = toml_edit::ArrayOfTables::new();
        groups.push(std::mem::take(table));
        *item = Item::ArrayOfTables(groups);
        changed = true;
    }
    changed
}

/// 用 live 的键补齐 target 里缺的键，不覆盖 target 已有的值。
fn fill_missing_toml_item(target: &mut Item, source: &Item) {
    if let Some(source_table) = source.as_table_like() {
        if let Some(target_table) = target.as_table_like_mut() {
            for (key, source_item) in source_table.iter() {
                match target_table.get_mut(key) {
                    Some(target_item) => fill_missing_toml_item(target_item, source_item),
                    None => {
                        target_table.insert(key, source_item.clone());
                    }
                }
            }
        }
    }
}

/// 递归合并 TOML 节点，以 `source`（当前 live 配置）的值覆盖 `target`（模板旧副本）里的同名键，
/// 同时保留 `target` 中存在而 `source` 未出现的额外表键。
fn merge_live_over_target_toml_item(target: &mut Item, source: &Item) {
    if let (Some(source_table), Some(target_table)) =
        (source.as_table_like(), target.as_table_like_mut())
    {
        for (key, source_item) in source_table.iter() {
            match target_table.get_mut(key) {
                Some(target_item) => merge_live_over_target_toml_item(target_item, source_item),
                None => {
                    target_table.insert(key, source_item.clone());
                }
            }
        }
    } else {
        *target = source.clone();
    }
}

/// Codex 自身安装管理的 MCP 条目 id（#2583）。
///
/// 这些条目由 Codex 桌面端 / 内置插件按当前安装写入 config.toml，command、args、
/// env 里带版本号或内容哈希目录（`WindowsApps\OpenAI.Codex_<ver>`、
/// `runtimes\cua_node\<hash>`、`bin\<hash>\codex.exe`），Codex 更新后旧目录会被删掉。
const CODEX_MANAGED_MCP_SERVER_IDS: &[&str] = &["node_repl", "cua_repl"];

/// 路径是否落在 Codex 自身维护的安装目录里（随版本/哈希变化的那几处）。
fn is_codex_managed_install_path(value: &str) -> bool {
    let normalized = value.replace('\\', "/").to_ascii_lowercase();
    // 桌面版在 %LOCALAPPDATA%\OpenAI\Codex 下维护的运行时与 CLI：runtimes\<名>\<哈希>、bin\<哈希>。
    if normalized.contains("/openai/codex/runtimes/") || normalized.contains("/openai/codex/bin/") {
        return true;
    }
    // Store 包目录：WindowsApps\OpenAI.Codex_<版本>_x64__<publisher>\...，包名识别复用 app_paths。
    let segments: Vec<&str> = normalized.split('/').collect();
    segments.windows(2).any(|pair| {
        pair[0] == "windowsapps" && crate::app_paths::is_supported_windows_app_package_name(pair[1])
    })
}

/// `notify` 是否是 Codex 写入的那份（任一参数指向 Codex 安装目录）。
fn notify_points_to_codex_install(item: &Item) -> bool {
    item.as_array().is_some_and(|array| {
        array
            .iter()
            .filter_map(|value| value.as_str())
            .any(is_codex_managed_install_path)
    })
}

/// Windows 绝对路径：盘符 + 分隔符，或 UNC。
fn windows_is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || path.starts_with(r"\\")
}

// 仅处理没有禁用、工具白名单、审批等额外策略的 Windows 托管启动项。
fn is_managed_windows_mcp_transport(entry: &dyn toml_edit::TableLike) -> bool {
    entry.get("command").and_then(Item::as_str)
        .is_some_and(|path| windows_is_absolute(path) && is_codex_managed_install_path(path))
        && entry.iter().all(|(key, _)| matches!(key, "command" | "args" | "cwd" | "env" | "env_vars"))
}

/// Windows 桌面管道随启动变化。即使程序还在，也不能把快照里的管道写回去盖住插件。
/// 只处理托管的启动参数，带禁用、工具限制或审批设置等额外字段的条目保留（#3742）。
fn discard_snapshot_cua_pipe(doc: &mut DocumentMut) {
    let Some(servers) = doc.get_mut("mcp_servers").and_then(Item::as_table_like_mut) else {
        return;
    };
    let Some(entry) = servers.get("cua_repl").and_then(Item::as_table_like) else {
        return;
    };
    let has_pipe = entry
        .get("env")
        .and_then(Item::as_table_like)
        .and_then(|env| env.get("SKY_CUA_NATIVE_PIPE_DIRECTORY"))
        .and_then(Item::as_str)
        .is_some_and(|pipe| !pipe.trim().is_empty());
    if has_pipe && is_managed_windows_mcp_transport(entry) {
        servers.remove("cua_repl");
    }
}

/// Codex 托管的条目以 live 为准（#2583）。
///
/// 快照（例如首次导入的「系统默认」）、模板与通用配置里的同名条目只是当时的副本，
/// Codex 更新换了目录后仍指向已删除的路径；按「模板优先、live 补缺」的通用规则，
/// 每次启动重写 config.toml 都会把旧路径写回，node_repl / cua_repl 报 os error 3。
/// 这里只把 Codex 托管的 MCP 条目整条换成 live 版本；`notify` 仅在 live 或模板那份
/// 指向 Codex 安装目录时才跟随 live。用户自己添加的 MCP 条目与 notify 维持原有优先级。
fn prefer_live_codex_managed_entries(target_doc: &mut DocumentMut, live_doc: &DocumentMut) {
    if let Some(live_servers) = live_doc.get("mcp_servers").and_then(Item::as_table_like) {
        for id in CODEX_MANAGED_MCP_SERVER_IDS {
            let Some(live_item) = live_servers.get(id) else {
                continue;
            };
            // live 里这条本身残缺时不拿它覆盖，交给后面的补缺修复处理。
            if !live_item
                .as_table_like()
                .is_some_and(mcp_server_entry_has_transport)
            {
                continue;
            }
            if target_doc
                .get("mcp_servers")
                .and_then(Item::as_table_like)
                .is_none()
            {
                target_doc["mcp_servers"] = toml_edit::table();
            }
            if let Some(target_servers) = target_doc["mcp_servers"].as_table_like_mut() {
                target_servers.insert(id, live_item.clone());
            }
        }
    }
    if let Some(live_notify) = live_doc.get("notify") {
        let codex_managed = notify_points_to_codex_install(live_notify)
            || target_doc
                .get("notify")
                .is_some_and(notify_points_to_codex_install);
        if codex_managed {
            target_doc["notify"] = live_notify.clone();
        }
    }
}

/// 参数里需要检查存在性的位置：Codex 运行时 / 安装目录与插件缓存目录（#2583）。
///
/// 其余参数（脚本名、相对路径、用户自己的目录）不判断，避免误删。
fn is_codex_runtime_or_plugin_cache_path(value: &str) -> bool {
    if is_codex_managed_install_path(value) {
        return true;
    }
    let normalized = value.replace('\\', "/").to_ascii_lowercase();
    // 插件缓存：~/.codex/plugins/cache/<marketplace>/<插件>/<版本>/...
    normalized.contains("/plugins/cache/")
        // macOS 桌面版把 cua_node 等运行时放在 app bundle 的 Resources 下，换包后路径会变。
        || normalized.contains(".app/contents/resources/")
}

/// 把参数文本还原成本地路径文本：支持 `--flag=<值>` 与 `file://` URI（含 `file:///C:/...`）。
/// 带百分号编码的 URI 不做解码，直接跳过，宁可不删也不误删。
fn mcp_arg_local_path_text(arg: &str) -> Option<String> {
    let value = arg.trim();
    let value = match value.strip_prefix("--").and_then(|rest| rest.split_once('=')) {
        Some((_, rest)) => rest,
        None => value,
    };
    let Some(rest) = value.strip_prefix("file://") else {
        return Some(value.to_string());
    };
    if rest.contains('%') {
        return None;
    }
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let bytes = rest.as_bytes();
    // file:///C:/... → C:/...
    if bytes.len() >= 4
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes[3] == b'/' || bytes[3] == b'\\')
    {
        return Some(rest[1..].to_string());
    }
    rest.starts_with('/').then(|| rest.to_string())
}

/// 判断一条 Codex 托管的 MCP 条目是否已经失效，返回原因（不含路径）。
///
/// - `command` 是绝对路径且文件不存在 → 失效；`npx` / `node` 这类非绝对路径不判断。
/// - `args` 里位于 Codex 运行时目录 / 插件缓存目录下的绝对路径不存在 → 失效。
///
/// 绝对路径与存在性判断由调用方注入：宿主上用 `Path`，单元测试里可模拟 Windows。
fn codex_managed_mcp_entry_stale_reason(
    entry: &dyn toml_edit::TableLike,
    path_is_absolute: &dyn Fn(&str) -> bool,
    path_exists: &dyn Fn(&str) -> bool,
) -> Option<&'static str> {
    if let Some(command) = entry.get("command").and_then(Item::as_str) {
        let command = command.trim();
        if !command.is_empty() && path_is_absolute(command) && !path_exists(command) {
            return Some("command_missing");
        }
    }
    // #3742：桌面升级后启动命令可能仍存在，但 env 中的 Node 或 worker 已换哈希目录。
    // 仅判断确实不存在的本机托管可执行文件，不尝试打开、探测或复用桌面通信管道。
    if is_managed_windows_mcp_transport(entry)
        && let Some(env) = entry.get("env").and_then(Item::as_table_like)
        && ["NODE_REPL_NODE_PATH", "CUA_REPL_NODE_REPL_PATH"].iter().any(|key| {
            env.get(key).and_then(Item::as_str).is_some_and(|path| {
                windows_is_absolute(path) && path_is_absolute(path)
                    && is_codex_managed_install_path(path) && !path_exists(path)
            })
        })
    {
        return Some("runtime_env_path_missing");
    }
    let args = entry.get("args").and_then(Item::as_array)?;
    let missing_arg = args
        .iter()
        .filter_map(|value| value.as_str())
        .filter_map(mcp_arg_local_path_text)
        .any(|path| {
            is_codex_runtime_or_plugin_cache_path(&path)
                && path_is_absolute(&path)
                && !path_exists(&path)
        });
    missing_arg.then_some("arg_path_missing")
}

/// 宿主路径是否存在：只有确认不存在才算不存在，权限等错误一律按存在处理（不删）。
/// Windows 上盘符、反斜杠与大小写由系统 API 自己处理。
fn host_path_exists(path: &str) -> bool {
    !matches!(Path::new(path).try_exists(), Ok(false))
}

/// 去掉已失效的 node_repl / cua_repl（#2583）。
///
/// 新版 Codex 的 cua_repl 改由 unified-computer-use 插件的 `.mcp.json` 提供，不再写进
/// config.toml；config.toml 里残留的旧条目不会再被 Codex 更新，而 config 里的同名条目
/// 优先级高于插件定义（codex-rs `McpServerCatalog`：Config 档压过 Plugin 档），会一直
/// 盖住插件、导致 MCP 启动失败。这里在写盘前把指向已删除程序的旧条目整条（含 env 等
/// 子表）去掉。只处理这两个 Codex 自己写入的条目名，用户自己添加的 MCP 条目一律不动。
fn remove_stale_codex_managed_mcp_servers(doc: &mut DocumentMut) {
    // 宿主原生的绝对路径判断：Windows 认 `C:\` / `C:/` / UNC，其他平台认 `/` 开头。
    // 另一平台风格的路径不当作绝对路径，不判断、不删除。
    remove_stale_codex_managed_mcp_servers_with(
        doc,
        &|path| Path::new(path).is_absolute(),
        &host_path_exists,
    );
}

fn remove_stale_codex_managed_mcp_servers_with(
    doc: &mut DocumentMut,
    path_is_absolute: &dyn Fn(&str) -> bool,
    path_exists: &dyn Fn(&str) -> bool,
) {
    let Some(servers) = doc.get_mut("mcp_servers").and_then(Item::as_table_like_mut) else {
        return;
    };
    let mut removed: Vec<serde_json::Value> = Vec::new();
    for id in CODEX_MANAGED_MCP_SERVER_IDS {
        let reason = servers
            .get(id)
            .and_then(Item::as_table_like)
            .and_then(|entry| {
                codex_managed_mcp_entry_stale_reason(entry, path_is_absolute, path_exists)
            });
        if let Some(reason) = reason {
            servers.remove(id);
            removed.push(serde_json::json!({ "id": id, "reason": reason }));
        }
    }
    if removed.is_empty() {
        return;
    }
    if servers.is_empty() {
        doc.as_table_mut().remove("mcp_servers");
    }
    // 替用户删了配置，留一条诊断方便回溯；只记条目名与原因，不记路径。
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "relay_config.stale_codex_mcp_servers_removed",
        serde_json::json!({
            "removed": removed,
            "detail": "codex-managed mcp server pointed to a deleted program; removed so the bundled plugin definition takes effect",
        }),
    );
}

/// mcp_servers 的形状权威在 live。模板里可能留着被压平的残形（启动键缺失、
/// env 键混进父表），这里在写盘前用 live 补齐缺键，并把与 env 子表重复的父表键移除。
fn repair_mcp_servers_from_live(target_doc: &mut DocumentMut, live_doc: &DocumentMut) {
    let Some(live_servers) = live_doc.get("mcp_servers").and_then(Item::as_table_like) else {
        return;
    };
    if target_doc
        .get("mcp_servers")
        .and_then(Item::as_table_like)
        .is_none()
    {
        target_doc["mcp_servers"] = toml_edit::table();
    }
    let Some(target_servers) = target_doc["mcp_servers"].as_table_like_mut() else {
        return;
    };
    for (id, live_item) in live_servers.iter() {
        match target_servers.get_mut(id) {
            Some(existing) => fill_missing_toml_item(existing, live_item),
            None => {
                target_servers.insert(id, live_item.clone());
            }
        }
    }
    let ids: Vec<String> = target_servers
        .iter()
        .map(|(id, _)| id.to_string())
        .collect();
    for id in ids {
        let Some(table) = target_servers
            .get_mut(id.as_str())
            .and_then(Item::as_table_like_mut)
        else {
            continue;
        };
        let env_keys: Vec<String> = table
            .get("env")
            .and_then(Item::as_table_like)
            .map(|env| env.iter().map(|(key, _)| key.to_string()).collect())
            .unwrap_or_default();
        for key in env_keys {
            if key != "env" {
                table.remove(key.as_str());
            }
        }
    }
}

/// 供集成测试直接验证 live 设置保留逻辑。
#[doc(hidden)]
pub fn preserve_live_app_settings_for_test(home: &Path, config_text: &str) -> anyhow::Result<String> {
    preserve_live_app_settings(home, config_text)
}

fn preserve_live_app_settings(home: &Path, config_text: &str) -> anyhow::Result<String> {
    prepare_live_app_settings(home, config_text, &mut None)
}

fn prepare_live_app_settings(
    home: &Path,
    config_text: &str,
    released_gate: &mut Option<RelayFileChange>,
) -> anyhow::Result<String> {
    let normalized = normalize_config_text_for_write(config_text);
    let mut target_doc = parse_toml_document(&normalized)?;
    repair_flattened_hook_array_tables(&mut target_doc);
    remove_unsupported_approval_policies(&mut target_doc);
    let live_text = read_optional_text(&home.join("config.toml"))?;
    if live_text.trim().is_empty() {
        discard_snapshot_cua_pipe(&mut target_doc);
        repair_merged_mcp_servers(&mut target_doc, &HashMap::new());
        remove_stale_codex_managed_mcp_servers(&mut target_doc);
        return Ok(normalize_optional_toml(target_doc));
    }
    let Ok(live_doc) = parse_toml_document(&live_text) else {
        repair_merged_mcp_servers(&mut target_doc, &HashMap::new());
        remove_stale_codex_managed_mcp_servers(&mut target_doc);
        return Ok(normalize_optional_toml(target_doc));
    };
    if let Some(live_desktop) = live_doc.get("desktop").cloned() {
        if !live_desktop.is_none() {
            // 工作树偏好是数组表，通用合并会逐条追加：模板快照与 live 各有 N 条时每次应用都变成 2N（#4028）。
            let worktrees = merged_worktree_preferences(target_doc.get("desktop"), &live_desktop);
            merge_toml_item(&mut target_doc["desktop"], &live_desktop);
            if let Some(worktrees) = worktrees {
                target_doc["desktop"][WORKTREE_PREFERENCES_KEY] = Item::ArrayOfTables(worktrees);
            }
        }
    }
    // Windows 沙盒实现及终端偏好属于本机设置，切换模板时保留，避免重启后重新要求设置或丢失 WSL 偏好（#3457）。
    for key in [
        "sandbox_mode",
        "approval_policy",
        "sandbox_workspace_write",
        "windows",
        "integratedTerminalShell",
        "open-in-target-preferences",
    ] {
        if let Some(live_value) = live_doc.get(key).cloned() {
            merge_toml_item(&mut target_doc[key], &live_value);
        }
    }
    // MCP server 条目由用户/Codex 桌面端直接管理：模板与通用配置里已有的
    // 条目优先，live 里多出来的条目原样补回，避免每次重写后 server 逐个
    // 消失（#2263）。整体合并会覆盖通用配置的新值，所以只补缺。
    // 同一个 server 在模板里可能是被压平的残形，这时只补整条不够，
    // 还要用 live 补齐条目内缺失的键，并清掉混进父表的 env 键。
    // 例外：Codex 自身托管的条目（node_repl / cua_repl）与 notify 带版本化路径，
    // 以 live 为准，避免旧快照把已删除的目录写回（#2583）。
    if live_doc.get("mcp_servers").and_then(|servers| servers.get("cua_repl")).is_none() {
        discard_snapshot_cua_pipe(&mut target_doc);
    }
    prefer_live_codex_managed_entries(&mut target_doc, &live_doc);
    repair_mcp_servers_from_live(&mut target_doc, &live_doc);
    // 写盘前兜底：用 live 补过仍缺 command / url 的条目（模板减出来的残表，或 live 里本来就坏的），
    // Codex 会以 invalid transport 拒绝整份 config.toml、桌面版起不来，这里去掉并记诊断（#2765）。
    repair_merged_mcp_servers(&mut target_doc, &HashMap::new());
    // 取完 live 之后再兜底：node_repl / cua_repl 指向的程序已被 Codex 更新删掉时整条去掉，
    // 让插件自己 .mcp.json 里的同名定义生效（config.toml 同名条目优先级高于插件，#2583）。
    // 放在 live 合并之后，快照 / 模板里的同名旧条目也就不会再被写回。
    remove_stale_codex_managed_mcp_servers(&mut target_doc);
    // Preserve user-managed feature flags such as multi_agent_v2 and memories.
    // #2683：补回前先记下目标是否自己声明了 multi_agent_v2（v1 闸门写入或模板自带），
    // 补回之后据此决定要不要还原 v1 压下的闸门。
    let target_declares_multi_agent_v2 = target_doc
        .get("features")
        .and_then(Item::as_table_like)
        .is_some_and(|features| features.get("multi_agent_v2").is_some());
    preserve_missing_table_keys(&mut target_doc, &live_doc, "features");
    *released_gate = restore_multi_agent_v2_gate(
        home, &mut target_doc, &live_doc, target_declares_multi_agent_v2,
    )?;
    // 同上：`[plugins."<id>"]` 由用户与 Codex 桌面端管理，模板里没有时从 live 补回。
    // 这条是兜底——正常切换路径已经在 preserve_unmanaged_live_context_entries 补过，
    // 但 apply_relay_files_to_home / apply_relay_config_file_to_home 等入口不经过那一步，
    // 模板缺 plugins 段时会把用户的插件表整段丢掉（#890 / #597 / #609）。
    preserve_missing_table_keys(&mut target_doc, &live_doc, "plugins");
    // `[memories]`（记忆的提取/整合模型等）同样是用户在 Codex 里的本机设置，
    // 切换供应商或重启时不能被模板冲掉（#2021）；但聚合记忆成员写入的托管 slug
    //（`cpx-memory/extract` / `cpx-memory/consolidation`）只由当前聚合管理，不从 live 回抄（#3539）。
    preserve_live_memories(&mut target_doc, &live_doc);
    // `[permissions.<名字>]` 权限档由用户自己维护，模板和通用配置都不管理它（#3016）。
    // 切入的供应商快照里没有这张表、或只有通用配置里的旧副本时，不能丢档、也不能用旧副本盖过用户在 live 里改过的值。
    preserve_missing_permission_profiles(&mut target_doc, &live_doc);
    // hooks 的定义部分（除 state 外的键）同样由用户/桌面端管理，模板里没有时
    // 从 live 补回，否则切换供应商会把定义整段丢掉，只剩 hooks.state。
    preserve_live_hook_definitions(&mut target_doc, &live_doc);
    remove_unsupported_approval_policies(&mut target_doc);
    preserve_live_hook_state(&mut target_doc, &live_doc);
    repair_flattened_hook_array_tables(&mut target_doc);
    let context_usage_configured = target_doc
        .get("desktop")
        .and_then(Item::as_table)
        .and_then(|desktop| desktop.get("show-context-window-usage"))
        .is_some();
    if !context_usage_configured {
        if target_doc.get("desktop").is_none() {
            target_doc["desktop"] = toml_edit::table();
        }
        if let Some(desktop) = target_doc["desktop"].as_table_mut() {
            desktop["show-context-window-usage"] = toml_edit::value(true);
        }
    }
    Ok(normalize_optional_toml(target_doc))
}

fn preserve_missing_table_keys(
    target_doc: &mut DocumentMut,
    live_doc: &DocumentMut,
    table_name: &str,
) {
    let Some(live_table) = live_doc.get(table_name).and_then(Item::as_table_like) else {
        return;
    };
    if target_doc.get(table_name).and_then(Item::as_table_like).is_none() {
        target_doc[table_name] = toml_edit::table();
    }
    let target_table = target_doc[table_name]
        .as_table_like_mut()
        .expect("table was initialized above");
    for (key, value) in live_table.iter() {
        if target_table.get(key).is_none() {
            target_table.insert(key, value.clone());
        }
    }
}

/// 保留 live `[memories]` 里用户自己写的配置，但不回抄聚合记忆成员写入的托管 slug（#3539）。
fn preserve_live_memories(target_doc: &mut DocumentMut, live_doc: &DocumentMut) {
    let Some(live_table) = live_doc.get("memories").and_then(Item::as_table_like) else {
        return;
    };
    let entries: Vec<(&str, &Item)> = live_table
        .iter()
        .filter(|(key, value)| {
            !(matches!(*key, "extract_model" | "consolidation_model")
                && value
                    .as_str()
                    .is_some_and(crate::aggregate_catalog::is_aggregate_memory_model))
        })
        .collect();
    if entries.is_empty() {
        return;
    }
    if target_doc.get("memories").and_then(Item::as_table_like).is_none() {
        target_doc["memories"] = toml_edit::table();
    }
    let target_table = target_doc["memories"]
        .as_table_like_mut()
        .expect("memories table was initialized above");
    for (key, value) in entries {
        if target_table.get(key).is_none() {
            target_table.insert(key, value.clone());
        }
    }
}

/// 移除 `[memories]` 中由聚合记忆成员托管的 `cpx-memory/*` 键值；用户手写的其他键保留。
fn strip_managed_aggregate_memory_models(doc: &mut DocumentMut) {
    let should_remove_table = if let Some(memories) =
        doc.get_mut("memories").and_then(Item::as_table_like_mut)
    {
        for key in ["extract_model", "consolidation_model"] {
            if memories
                .get(key)
                .and_then(Item::as_str)
                .is_some_and(crate::aggregate_catalog::is_aggregate_memory_model)
            {
                memories.remove(key);
            }
        }
        memories.is_empty()
    } else {
        false
    };
    if should_remove_table {
        doc.as_table_mut().remove("memories");
    }
}

/// 从配置文本里读出由全局聚合托管的记忆阶段开关（#3718）。
fn gateway_managed_memory_stages(config_text: &str) -> (bool, bool) {
    let Ok(doc) = parse_toml_document(config_text) else {
        return (false, false);
    };
    let Some(memories) = doc.get("memories").and_then(Item::as_table_like) else {
        return (false, false);
    };
    let has_extract = memories
        .get("extract_model")
        .and_then(Item::as_str)
        .is_some_and(|value| value.trim() == crate::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL);
    let has_consolidation = memories
        .get("consolidation_model")
        .and_then(Item::as_str)
        .is_some_and(|value| {
            value.trim() == crate::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL
        });
    (has_extract, has_consolidation)
}

/// 应用聚合供应商或全局聚合托管配置时同步 `[memories]`（#3539 / #3718）：
/// - 全局聚合（`codex-plus-gateway`）按 profile 快照中声明的托管阶段分别写入
///   `cpx-memory/extract` / `cpx-memory/consolidation`，未托管阶段仅清理残留 `cpx-memory/*`，
///   不覆盖用户手写配置；
/// - 直连聚合供应商配置了「记忆成员」时写入两项托管 slug；
/// - 其余情况只清理托管 slug，不动用户手写的 `[memories]` 配置。
pub(crate) fn apply_aggregate_memory_models_to_config_text_with_settings(
    profile: &RelayProfile,
    config_text: &str,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<String> {
    let mut doc = parse_toml_document(config_text)?;
    if profile.id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID {
        let (manage_extract, manage_consolidation) =
            gateway_managed_memory_stages(&profile.config_contents);
        if manage_extract || manage_consolidation {
            if doc.get("memories").and_then(Item::as_table_like).is_none() {
                doc["memories"] = toml_edit::table();
            }
            let should_remove_table = if let Some(memories) =
                doc.get_mut("memories").and_then(Item::as_table_like_mut)
            {
                for (key, managed, slug) in [
                    (
                        "extract_model",
                        manage_extract,
                        crate::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL,
                    ),
                    (
                        "consolidation_model",
                        manage_consolidation,
                        crate::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL,
                    ),
                ] {
                    if managed {
                        memories.insert(key, toml_edit::value(slug));
                    } else if memories
                        .get(key)
                        .and_then(Item::as_str)
                        .is_some_and(crate::aggregate_catalog::is_aggregate_memory_model)
                    {
                        memories.remove(key);
                    }
                }
                memories.is_empty()
            } else {
                false
            };
            if should_remove_table {
                doc.as_table_mut().remove("memories");
            }
        } else {
            strip_managed_aggregate_memory_models(&mut doc);
        }
        return Ok(normalize_optional_toml(doc));
    }
    let has_memory_member = if profile.relay_mode == RelayMode::Aggregate {
        let loaded;
        let resolved = match settings {
            Some(settings) => Some(settings),
            None => {
                loaded = SettingsStore::default().load().ok();
                loaded.as_ref()
            }
        };
        resolved
            .and_then(|settings| {
                settings
                    .aggregate_relay_profiles
                    .iter()
                    .find(|aggregate| aggregate.id == profile.id)
            })
            .is_some_and(|aggregate| !aggregate.memory_relay_id.trim().is_empty())
    } else {
        false
    };
    if has_memory_member {
        if doc.get("memories").and_then(Item::as_table_like).is_none() {
            doc["memories"] = toml_edit::table();
        }
        if let Some(memories) = doc.get_mut("memories").and_then(Item::as_table_like_mut) {
            memories.insert(
                "extract_model",
                toml_edit::value(crate::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL),
            );
            memories.insert(
                "consolidation_model",
                toml_edit::value(crate::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL),
            );
        }
    } else {
        strip_managed_aggregate_memory_models(&mut doc);
    }
    Ok(normalize_optional_toml(doc))
}

fn preserve_missing_permission_profiles(target_doc: &mut DocumentMut, live_doc: &DocumentMut) {
    let Some(live_profiles) = live_doc.get("permissions").filter(|item| item.is_table_like()) else {
        return;
    };
    if target_doc.get("permissions").and_then(Item::as_table_like).is_none() {
        // 只有 `[permissions.<名字>]` 子表，不单独写一行空的 `[permissions]`。
        let mut profiles = toml_edit::Table::new();
        profiles.set_implicit(true);
        target_doc["permissions"] = Item::Table(profiles);
    }
    merge_live_over_target_toml_item(&mut target_doc["permissions"], live_profiles);
}

/// 多开实例（#3144）：`[windows]`（Windows 沙箱实现 elevated / unelevated 等）以主实例
/// **当前** live config 为准。
///
/// 供应商 profile 的 `config_contents` 是回填时整份 live config 的快照，会连带当时的
/// `[windows]` 一起存下来。主实例切换时 live 优先（[`preserve_live_app_settings`]），这份
/// 旧值从不生效；但多开实例的 codex-home 第一次写入时没有 live，快照里的旧值（例如主实例
/// 早已改成 unelevated、快照里还是 elevated）就原样落进实例，之后又被当成实例自己的
/// live 一直保留。结果同一台机器上主实例与多开实例的沙箱实现不一致。
///
/// 规则：
/// - 主实例有 `[windows]`：整段沿用主实例的（只改多开实例，不碰主实例）；
/// - 主实例没有：保留多开实例写入前自己的 `[windows]`（`instance_live_before` 是写入
///   前读到的实例 config.toml 文本，没有就传空串）；
/// - 两边都没有：去掉写入时从 profile 快照带进来的 `[windows]`，交给 Codex 自己决定。
///
/// 返回是否改写了实例的 config.toml。
pub fn align_isolated_instance_windows_settings(
    instance_home: &Path,
    main_home: &Path,
    instance_live_before: &str,
) -> anyhow::Result<bool> {
    fn windows_table(text: &str) -> Option<Item> {
        let doc = parse_toml_document(&normalize_duplicate_toml_text(text)).ok()?;
        doc.get("windows")
            .filter(|item| item.is_table_like())
            .cloned()
    }
    let main_live = read_optional_text(&main_home.join("config.toml")).unwrap_or_default();
    let desired = windows_table(&main_live).or_else(|| windows_table(instance_live_before));
    let config_path = instance_home.join("config.toml");
    if desired.is_none() && !config_path.exists() {
        return Ok(false);
    }
    let _guard = native_auth_write_guard(instance_home)?;
    let current = read_optional_text(&config_path)?;
    let mut doc = parse_toml_document(&current)?;
    let changed = match desired {
        Some(windows) => {
            let same = doc
                .get("windows")
                .is_some_and(|existing| existing.to_string() == windows.to_string());
            if !same {
                doc["windows"] = windows;
            }
            !same
        }
        None => doc.as_table_mut().remove("windows").is_some(),
    };
    if changed {
        crate::settings::atomic_write_secret(&config_path, normalize_optional_toml(doc).as_bytes())?;
    }
    Ok(changed)
}

/// Normal-user launches cannot complete the elevated native Windows sandbox
/// setup. Downgrade only that case; an elevated process keeps the user's mode.
pub fn ensure_windows_sandbox_usable_for_current_user(home: &Path) -> anyhow::Result<bool> {
    ensure_windows_sandbox_usable_with(home, windows_process_is_elevated())
}

fn ensure_windows_sandbox_usable_with(home: &Path, process_elevated: bool) -> anyhow::Result<bool> {
    if process_elevated {
        return Ok(false);
    }
    // elevated 只在「首次初始化」时需要管理员权限；初始化完成后普通进程也能用。
    // 过去不看初始化状态一律降级，已经完成初始化的用户每次经 Codex++ 启动都被改回
    // unelevated，反而触发 `CreateProcessSecurityEnvironment failed`（#2615）。
    if windows_elevated_sandbox_setup_present(home) {
        return Ok(false);
    }
    let config_path = home.join("config.toml");
    if !config_path.exists() {
        return Ok(false);
    }
    let _guard = native_auth_write_guard(home)?;
    let existing = match std::fs::read_to_string(&config_path) {
        Ok(existing) => existing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let mut doc = parse_toml_document(&existing)?;
    let Some(windows) = doc.get_mut("windows").and_then(Item::as_table_mut) else {
        return Ok(false);
    };
    let elevated = windows
        .get("sandbox")
        .and_then(Item::as_str)
        .is_some_and(|value| value.eq_ignore_ascii_case("elevated"));
    if !elevated {
        return Ok(false);
    }
    windows["sandbox"] = toml_edit::value("unelevated");
    crate::settings::atomic_write_secret(&config_path, normalize_optional_toml(doc).as_bytes())?;
    // 这是替用户改写了他的配置，留一条诊断记录，方便排障时回溯。
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "launcher.windows_sandbox_downgraded",
        serde_json::json!({
            "home": home.to_string_lossy(),
            "from": "elevated",
            "to": "unelevated",
            "reason": "current process is not elevated; native sandbox setup would report updateRequired",
        }),
    );
    Ok(true)
}

/// Codex 的 Windows 沙箱初始化产物是否齐全：`.sandbox/setup_marker.json` 与
/// `.sandbox-secrets/sandbox_users.json` 都存在、都带 `version` 且两者一致
/// （与 Codex `sandbox_setup_is_complete` 的判据一致）。不写死 Codex 的
/// SETUP_VERSION：版本升级后由 Codex 自己提示重新初始化，这里不替用户改配置。
fn windows_elevated_sandbox_setup_present(home: &Path) -> bool {
    let version = |path: PathBuf| -> Option<u64> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str::<Value>(&text).ok()?.get("version")?.as_u64()
    };
    match (
        version(home.join(".sandbox").join("setup_marker.json")),
        version(home.join(".sandbox-secrets").join("sandbox_users.json")),
    ) {
        (Some(marker), Some(users)) => marker == users,
        _ => false,
    }
}

#[cfg(windows)]
fn windows_process_is_elevated() -> bool {
    use windows::Win32::UI::Shell::IsUserAnAdmin;

    unsafe { IsUserAnAdmin().as_bool() }
}

#[cfg(not(windows))]
fn windows_process_is_elevated() -> bool {
    true
}

/// hooks 的定义部分（UserPromptSubmit / Stop / SessionEnd 等数组表）属于
/// 用户/桌面端管理的本机设置。模板里没有时从 live 补回，只补缺、不覆盖，
/// 避免切换供应商后 hooks 定义整段消失、只剩 hooks.state。
fn preserve_live_hook_definitions(target_doc: &mut DocumentMut, live_doc: &DocumentMut) {
    let Some(live_hooks) = live_doc.get("hooks").and_then(Item::as_table_like) else {
        return;
    };
    if target_doc.get("hooks").and_then(Item::as_table_like).is_none() {
        target_doc["hooks"] = toml_edit::table();
    }
    let Some(target_hooks) = target_doc["hooks"].as_table_like_mut() else {
        return;
    };
    for (key, value) in live_hooks.iter() {
        if key == "state" {
            continue;
        }
        // 保留 [[hooks.Event]] 和内联数组，不能只复制子表，也不要搬运普通标量。
        if !value.is_table_like() && !value.is_array_of_tables() && !value.is_array() {
            continue;
        }
        if target_hooks.get(key).is_none() {
            target_hooks.insert(key, value.clone());
        }
    }
}

fn preserve_live_hook_state(target_doc: &mut DocumentMut, live_doc: &DocumentMut) {
    let live_state = live_doc
        .get("hooks")
        .and_then(Item::as_table_like)
        .and_then(|hooks| hooks.get("state"))
        .cloned();

    if let Some(live_state) = live_state {
        if target_doc
            .get("hooks")
            .and_then(Item::as_table_like)
            .is_none()
        {
            target_doc["hooks"] = toml_edit::table();
        }
        let hooks = target_doc["hooks"]
            .as_table_like_mut()
            .expect("hooks was initialized as a table");
        hooks.insert("state", live_state);
    } else if let Some(hooks) = target_doc
        .get_mut("hooks")
        .and_then(Item::as_table_like_mut)
    {
        hooks.remove("state");
    }

    let remove_empty_hooks = target_doc
        .get("hooks")
        .and_then(Item::as_table_like)
        .is_some_and(|hooks| hooks.is_empty());
    if remove_empty_hooks {
        target_doc.as_table_mut().remove("hooks");
    }
}

fn remove_unsupported_approval_policies(doc: &mut DocumentMut) -> bool {
    let mut changed = false;
    if doc.get("approval_policy").and_then(Item::as_str) == Some("untrusted") {
        doc.as_table_mut().remove("approval_policy");
        changed = true;
    }
    if let Some(profiles) = doc.get_mut("profiles").and_then(Item::as_table_mut) {
        for (_, profile) in profiles.iter_mut() {
            let Some(profile) = profile.as_table_mut() else {
                continue;
            };
            if profile.get("approval_policy").and_then(Item::as_str) == Some("untrusted") {
                profile.remove("approval_policy");
                changed = true;
            }
        }
    }
    changed
}

pub fn cleanup_unsupported_approval_policies_in_home(home: &Path) -> anyhow::Result<bool> {
    let config_path = home.join("config.toml");
    if !config_path.exists() {
        return Ok(false);
    }
    let _guard = native_auth_write_guard(home)?;
    let existing = match std::fs::read_to_string(&config_path) {
        Ok(existing) => existing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let mut doc = parse_toml_document(&existing)?;
    if !remove_unsupported_approval_policies(&mut doc) {
        return Ok(false);
    }
    crate::settings::atomic_write_secret(&config_path, normalize_optional_toml(doc).as_bytes())?;
    Ok(true)
}

fn validate_auth_json(auth_bytes: &[u8], path: &Path) -> anyhow::Result<()> {
    if auth_bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(());
    }
    serde_json::from_slice::<Value>(auth_bytes)
        .with_context(|| format!("{} 不是有效 JSON", path.display()))?;
    Ok(())
}

fn parse_optional_positive_u64(value: &str, label: &str) -> anyhow::Result<Option<u64>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    // 用户常从文档或别处复制带千分位的数字（`1,050,000`）。此前会直接
    // `InvalidDigit` 判整次保存失败，而语义上它就是个合法的 1050000，
    // 静默接受比让整份配置保存不了更合理（issue #2590）。
    let digits: String = trimmed
        .chars()
        .filter(|character| !matches!(character, ',' | '_' | '\u{FF0C}' | '\u{3000}'))
        .collect();
    let digits = digits.trim();
    let parsed = digits
        .parse::<u64>()
        .with_context(|| format!("{label}必须是正整数"))?;
    if parsed == 0 {
        anyhow::bail!("{label}必须大于 0");
    }
    Ok(Some(parsed))
}

fn apply_context_limits_to_config(
    config_text: &str,
    context_window: &str,
    auto_compact_limit: &str,
) -> anyhow::Result<String> {
    let mut doc = parse_toml_document(config_text)?;
    if let Some(value) = parse_optional_positive_u64(context_window, "上下文大小")? {
        doc["model_context_window"] = toml_edit::value(value as i64);
    }
    if let Some(value) = parse_optional_positive_u64(auto_compact_limit, "压缩上下文大小")? {
        doc["model_auto_compact_token_limit"] = toml_edit::value(value as i64);
    }
    Ok(normalize_optional_toml(doc))
}

/// 外部 `model_catalog_json` 路径的 v1 闸门联动（#2683）：用户手写/live 外部目录时
/// 目录内容由那份文件负责，Codex++ 不改写；但显式选 v1 的闸门压下动作不能省——
/// 否则 `[features] multi_agent_v2` 开着会单向覆盖一切目录声明（含用户外部目录里的
/// v1），且冲突提示里「重新保存让 Codex++ 自动压闸」的建议会永远落空。
///
/// 压下值只在当前供应商生效期间有意义：首次压下前把 live 里的原值存档，切走的
/// 那次写入由 [`restore_multi_agent_v2_gate`] 还原，否则 features 补回逻辑会把
/// 压下的 false 一直带给后面的供应商，用户原来的开启状态就丢了。
fn gate_multi_agent_v2_for_v1(
    home: &Path,
    doc: &mut DocumentMut,
    changes: &mut Vec<RelayFileChange>,
) -> anyhow::Result<()> {
    let stash = read_multi_agent_gate_stash(home)?;
    // live 只在两种形态下需要读：首次压闸存原值，或模板没写而 live 是子表写法
    // （子表要整表带进新配置再压 enabled，见下）。其余情况跳过这次读取。
    let live_gate_item = live_multi_agent_v2_item(home);
    // 首次压闸读 live 原值：此时 config.toml 还是切换前的状态。重新应用同一
    // 供应商时存档已在，不能把自己写进去的 false 当成原值覆盖掉。
    let original = if stash.is_none() {
        match &live_gate_item {
            Ok(item) => Some(item.as_ref().and_then(toml_item_to_json)),
            // live 读不出就没法存原值：只压闸、不建档（还原逻辑自然不触发），
            // 不把「读不出」误当成「原本不存在」而在切走时删掉用户的键。
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "relay_config.multi_agent_gate_stash_read_failed",
                    json!({ "message": error.to_string() }),
                );
                None
            }
        }
    } else {
        None
    };
    let live_sub_table = match &live_gate_item {
        Ok(Some(Item::Table(table))) => Some(Item::Table(table.clone())),
        Ok(Some(Item::Value(toml_edit::Value::InlineTable(table)))) => {
            Some(Item::Value(toml_edit::Value::InlineTable(table.clone())))
        }
        _ => None,
    };
    let features = doc
        .entry("features")
        .or_insert(Item::Table(Table::new()));
    if let Some(table) = features.as_table_like_mut() {
        if table.get("multi_agent_v2").is_none() {
            if let Some(live_sub_table) = live_sub_table.clone() {
                // 子表写法在 live 里而模板没写：整表带进来，features 补回之后
                // 表里除 enabled 之外的设置才不会丢（#2714 review）。
                table.insert("multi_agent_v2", live_sub_table);
            }
        }
        if table
            .get("multi_agent_v2")
            .and_then(Item::as_table_like)
            .is_some()
        {
            // 子表写法 `[features.multi_agent_v2]`：只压 enabled=false，表里其他
            // 设置原样保留，不能把整张子表替换成标量 false（#2714 review）。
            if let Some(sub_table) = table
                .get_mut("multi_agent_v2")
                .and_then(Item::as_table_like_mut)
            {
                sub_table.insert("enabled", toml_edit::value(false));
            }
        } else {
            table.insert("multi_agent_v2", toml_edit::value(false));
        }
    }
    if let Some(original) = original {
        // 存档里记下这次实际写入的形态，还原前用它确认 live 没被手动改过。
        let gated = doc
            .get("features")
            .and_then(Item::as_table_like)
            .and_then(|features| features.get("multi_agent_v2"))
            .and_then(toml_item_to_json)
            .unwrap_or(Value::Bool(false));
        write_catalog_file(
            changes,
            &multi_agent_gate_stash_path(home),
            &serde_json::to_vec_pretty(&MultiAgentGateStash { original, gated })?,
        ).context("保存 multi_agent_v2 原值失败，已停止切换")?;
    }
    Ok(())
}

/// v1 闸门的存档（#2714 review：压下前原值 + 写入形态，切走时还原）。
///
/// 放在 `<home>/model-catalogs/multi-agent-gate.json`，与每供应商的 catalog 同目录。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MultiAgentGateStash {
    /// 压下前 `[features] multi_agent_v2` 的原值；键原本不存在时为 None。
    original: Option<Value>,
    /// 压下时写进去的形态；还原前确认 live 仍是它，期间用户手动改过就尊重改动。
    gated: Value,
}

fn multi_agent_gate_stash_path(home: &Path) -> PathBuf {
    home.join("model-catalogs").join("multi-agent-gate.json")
}

fn read_multi_agent_gate_stash(home: &Path) -> anyhow::Result<Option<(MultiAgentGateStash, Vec<u8>)>> {
    let Some(bytes) = read_optional_bytes(&multi_agent_gate_stash_path(home))? else {
        return Ok(None);
    };
    let stash = serde_json::from_slice(&bytes).context("multi_agent_v2 原值存档损坏，已保留存档")?;
    Ok(Some((stash, bytes)))
}

/// 读 live config.toml 里 `[features] multi_agent_v2` 的当前值；键不存在（或 live
/// 文件本就不存在）时为 Ok(None)。live 存在但解析失败时返回 Err，调用方据此放弃
/// 建档，而不是把「读不出」误当成「原本不存在」。
fn live_multi_agent_v2_item(home: &Path) -> anyhow::Result<Option<Item>> {
    let live_text = read_optional_text(&home.join("config.toml"))?;
    if live_text.trim().is_empty() {
        return Ok(None);
    }
    let live_doc = parse_toml_document(&live_text)?;
    Ok(live_doc
        .get("features")
        .and_then(Item::as_table_like)
        .and_then(|features| features.get("multi_agent_v2"))
        .cloned())
}

/// toml_edit 项 → JSON 值（只用来存档与比较，features 下只可能是标量与子表）。
/// toml_edit 的类型不实现 serde::Serialize，这里按形态手写转换。
fn toml_item_to_json(item: &Item) -> Option<Value> {
    match item {
        Item::None => None,
        Item::Value(value) => toml_value_to_json(value),
        Item::Table(table) => {
            let mut map = serde_json::Map::new();
            for (key, entry) in table.iter() {
                map.insert(key.to_string(), toml_item_to_json(entry)?);
            }
            Some(Value::Object(map))
        }
        Item::ArrayOfTables(tables) => Some(Value::Array(
            tables
                .iter()
                .map(|table| toml_item_to_json(&Item::Table(table.clone())))
                .collect::<Option<Vec<_>>>()?,
        )),
    }
}

fn toml_value_to_json(value: &toml_edit::Value) -> Option<Value> {
    match value {
        toml_edit::Value::String(text) => Some(Value::String(text.value().clone())),
        toml_edit::Value::Integer(number) => Some(json!(number.value())),
        toml_edit::Value::Float(number) => {
            serde_json::Number::from_f64(*number.value()).map(Value::Number)
        }
        toml_edit::Value::Boolean(flag) => Some(Value::Bool(*flag.value())),
        toml_edit::Value::Datetime(when) => Some(Value::String(when.value().to_string())),
        toml_edit::Value::Array(array) => Some(Value::Array(
            array
                .iter()
                .map(toml_value_to_json)
                .collect::<Option<Vec<_>>>()?,
        )),
        toml_edit::Value::InlineTable(table) => {
            let mut map = serde_json::Map::new();
            for (key, entry) in table.iter() {
                map.insert(key.to_string(), toml_value_to_json(entry)?);
            }
            Some(Value::Object(map))
        }
    }
}

/// JSON 值 → toml_edit 项（还原存档原值用；覆盖标量与标量表，其余形态放不下原位）。
fn json_value_to_toml_item(value: &Value) -> Option<Item> {
    match value {
        Value::Bool(boolean) => Some(toml_edit::value(*boolean)),
        Value::String(text) => Some(toml_edit::value(text.as_str())),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Some(toml_edit::value(integer))
            } else {
                number.as_f64().map(toml_edit::value)
            }
        }
        Value::Object(map) => {
            let mut table = Table::new();
            for (key, entry) in map {
                table.insert(key, json_value_to_toml_item(entry)?);
            }
            Some(Item::Table(table))
        }
        Value::Null | Value::Array(_) => None,
    }
}

/// 切走时还原 v1 闸门压下的 `[features] multi_agent_v2`（#2683 review）。
///
/// 在 `preserve_live_app_settings` 的 features 补回之后调用：补回会把压下的 false
/// 带进新配置，这里把它换成存档的原值。只在这次写入的配置自己没有声明该键、且
/// live 仍是我们写入的形态时才回写——闸门生效期间用户手动改过就尊重用户的改动，
/// 存档一并清掉。
fn restore_multi_agent_v2_gate(
    home: &Path,
    target_doc: &mut DocumentMut,
    live_doc: &DocumentMut,
    target_declares_gate_key: bool,
) -> anyhow::Result<Option<RelayFileChange>> {
    if target_declares_gate_key {
        // 这次写入自己带 multi_agent_v2（v1 闸门又压下、或模板自带值）：
        // 压下继续有效，存档留给真正切走的那次。
        return Ok(None);
    }
    let Some((stash, bytes)) = read_multi_agent_gate_stash(home)? else {
        return Ok(None);
    };
    // 这里只计算还原结果，等实时文件发布成功后再消费存档。
    let removal = RelayFileChange {
        path: multi_agent_gate_stash_path(&canonical_config_lock_key(home)),
        before: Some(bytes),
        written: None,
    };
    let live_value = live_doc
        .get("features")
        .and_then(Item::as_table_like)
        .and_then(|features| features.get("multi_agent_v2"))
        .and_then(toml_item_to_json);
    if live_value.as_ref() != Some(&stash.gated) {
        // 闸门期间 live 被改过（用户手动改、或上一家模板写过）：尊重现状，不回写。
        return Ok(Some(removal));
    }
    let features = target_doc
        .entry("features")
        .or_insert(Item::Table(Table::new()));
    if let Some(table) = features.as_table_like_mut() {
        match stash.original.as_ref().and_then(json_value_to_toml_item) {
            Some(original) => {
                table.insert("multi_agent_v2", original);
            }
            // 原本不存在（或形态无法还原）：把补回带进来的压下值整个拿掉。
            None => {
                table.remove("multi_agent_v2");
            }
        }
    }
    Ok(Some(removal))
}

/// 外部 `model_catalog_json` 与每模型配置冲突时的降级路径（issue #2203）。
///
/// 保留用户手写的外部指针不动，只往 config.toml 顶层写 `model_context_window` /
/// `model_auto_compact_token_limit` 作兜底。顶层键对全部模型生效，是「每模型窗口
/// 用不上」时的最优可用近似；而过去直接 bail 会让用户**完全切不了供应商**，
/// 代价远大于特性降级。
fn apply_external_catalog_fallback(
    config_text: &str,
    context_window: Option<u64>,
    auto_compact_limit: Option<u64>,
) -> String {
    let Ok(mut doc) = parse_toml_document(config_text) else {
        return config_text.to_string();
    };
    if let Some(value) = context_window {
        doc["model_context_window"] = toml_edit::value(value as i64);
    }
    if let Some(value) = auto_compact_limit {
        doc["model_auto_compact_token_limit"] = toml_edit::value(value as i64);
    }
    normalize_optional_toml(doc)
}

/// 顶层 `model_context_window` / `model_auto_compact_token_limit` 与托管目录里逐模型值的取舍（#3168）。
///
/// Codex 里这两个顶层键对所有模型生效，并且压过目录里每个模型自己的 `context_window` /
/// `auto_compact_token_limit`（真实 Codex 实测：目录写 1M、顶层 128000，显示「共 128k」）。
/// 顶层值可能来自通用配置，也可能来自供应商级「上下文大小」「压缩上下文大小」。
/// 只要有模型单独设了窗口（或压缩阈值），就把顶层值折进目录、作为其余模型的值，再从顶层去掉，
/// 逐模型设置才生效；没有逐模型设置时保持原样（顶层单值行为不变）。
struct TopLevelContextLimits {
    /// 有模型单独设了不同的窗口时为顶层窗口值（要折进目录并去掉顶层键）。
    window: Option<u64>,
    /// 有模型单独设了压缩阈值时为顶层压缩值（要折进目录并去掉顶层键）。
    compact: Option<u64>,
}

impl TopLevelContextLimits {
    fn for_entries(config_text: &str, entries: &[crate::model_suffix::ModelCatalogEntry]) -> Self {
        let read = |key: &str| {
            root_positive_int_string(config_text, key).and_then(|value| value.parse::<u64>().ok())
        };
        let top_window = read("model_context_window");
        let top_compact = read("model_auto_compact_token_limit");
        let window = top_window.filter(|top| {
            entries
                .iter()
                .any(|entry| entry.suffix_window.is_some_and(|window| window != *top))
        });
        let compact = top_compact
            .filter(|_| entries.iter().any(|entry| entry.auto_compact_percent.is_some()));
        Self { window, compact }
    }

    /// 没单独设窗口的模型用顶层窗口（与原先顶层对它们生效的结果一致）。
    fn fallback_window(&self) -> Option<u64> {
        self.window
    }

    /// 没单独设压缩阈值的模型写上顶层压缩值（原先顶层同样作用在它们身上）。
    fn fold_compact_limit_into_catalog(
        &self,
        catalog_json: &str,
        entries: &[crate::model_suffix::ModelCatalogEntry],
    ) -> anyhow::Result<String> {
        let Some(limit) = self.compact else {
            return Ok(catalog_json.to_string());
        };
        let mut catalog: Value = serde_json::from_str(catalog_json)?;
        let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut) else {
            return Ok(catalog_json.to_string());
        };
        for model in models.iter_mut() {
            let Some(slug) = model.get("slug").and_then(Value::as_str) else {
                continue;
            };
            let has_own_percent = entries.iter().any(|entry| {
                entry.slug.eq_ignore_ascii_case(slug) && entry.auto_compact_percent.is_some()
            });
            if !has_own_percent {
                model["auto_compact_token_limit"] = json!(limit);
            }
        }
        Ok(serde_json::to_string_pretty(&catalog)?)
    }

    fn remove_folded_keys(&self, doc: &mut DocumentMut) {
        if self.window.is_some() {
            doc.remove("model_context_window");
        }
        if self.compact.is_some() {
            doc.remove("model_auto_compact_token_limit");
        }
    }
}

#[cfg(test)]
fn apply_model_catalog_to_config(
    home: &Path,
    profile: &RelayProfile,
    config_text: &str,
) -> anyhow::Result<String> {
    apply_model_catalog_to_config_with_settings(home, profile, config_text, None, &mut Vec::new())
}

fn apply_model_catalog_to_config_with_settings(
    home: &Path,
    profile: &RelayProfile,
    config_text: &str,
    settings: Option<&BackendSettings>,
    changes: &mut Vec<RelayFileChange>,
) -> anyhow::Result<String> {
    apply_model_catalog_to_config_with_live_policy_and_settings(
        home,
        profile,
        config_text,
        true,
        settings,
        changes,
    )
}

fn wsl_catalog_paths_enabled(home: &Path, config: &str) -> bool {
    // 与最终写盘的 preserve_live_app_settings 保持相同优先级：桌面运行环境
    // 属于本机设置，不能让供应商快照里过期的 true/false 改变目录解析方式（#2591 / #3457）。
    let live_mode = read_optional_text(&home.join("config.toml"))
        .ok()
        .and_then(|text| crate::wsl_network::codex_config_wsl_mode(&text));
    if let Some(enabled) = live_mode {
        return enabled;
    }
    if crate::wsl_network::codex_global_state_uses_wsl(home) {
        return true;
    }
    crate::wsl_network::codex_config_wsl_mode(config).unwrap_or(false)
}

pub(crate) fn managed_catalog_pointer(home: &Path, relative: &str, config: &str) -> anyhow::Result<String> {
    if wsl_catalog_paths_enabled(home, config) {
        // WSL 的 app-server 不能读取 C:\\...；相对路径由共享 CODEX_HOME 解析。
        return Ok(relative.replace('\\', "/"));
    }
    Ok(std::path::absolute(home.join(relative))
        .context("解析受管模型 catalog 绝对路径失败")?.to_string_lossy().to_string())
}

/// 只接受当前 Codex 主目录内的普通文件。校验路径不等于确认它属于当前供应商。
fn local_catalog_relative(home: &Path, raw_path: &str) -> anyhow::Result<Option<PathBuf>> {
    let path = Path::new(raw_path);
    let absolute_home = std::path::absolute(home)?;
    let relative = if path.is_absolute() {
        let Ok(relative) = path.strip_prefix(&absolute_home) else { return Ok(None); };
        relative
    } else { path };
    // 旧产物只有 model-catalogs/<id>.json 两层。拒绝 ..、嵌套目录与其它前缀，
    // 不使用 apply 时用于识别旧管理器目录的宽松启发式。
    let mut components = relative
        .components()
        .filter(|component| *component != std::path::Component::CurDir);
    let Some(std::path::Component::Normal(root)) = components.next() else {
        return Ok(None);
    };
    let Some(std::path::Component::Normal(filename)) = components.next() else {
        return Ok(None);
    };
    if root != "model-catalogs"
        || Path::new(filename).extension() != Some(std::ffi::OsStr::new("json"))
        || components.next().is_some()
    {
        return Ok(None);
    }
    let catalog_dir = home.join(root);
    let catalog_path = catalog_dir.join(filename);
    // 软链或目录联接可能把看似受管的路径指到用户外部目录；保守地保持原状。
    for (candidate, expect_directory) in [(&catalog_dir, true), (&catalog_path, false)] {
        let metadata = match std::fs::symlink_metadata(candidate) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("检查受管模型 catalog 路径失败"),
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 { // FILE_ATTRIBUTE_REPARSE_POINT
                return Ok(None);
            }
        }
        if metadata.file_type().is_symlink()
            || (expect_directory && !metadata.is_dir())
            || (!expect_directory && !metadata.is_file())
        {
            return Ok(None);
        }
    }
    Ok(Some(Path::new(root).join(filename)))
}

#[derive(Debug, Serialize)]
pub struct CatalogReleasePreview {
    pub file: String,
    pub revision: String,
}

/// 停止接管后可单独注释掉当前供应商的受管目录指针。未提供预览版本时绝不写入。
/// 不接收前端给的路径、配置或供应商。保留原文件、用户指定的模型与所有其他字节。
pub fn release_managed_catalog_in_home(
    home: &Path,
    settings: &BackendSettings,
    expected_revision: Option<&str>,
) -> anyhow::Result<Option<CatalogReleasePreview>> {
    let id = settings.active_relay_id.as_str();
    if settings.relay_profiles_enabled
        || id.is_empty()
        || id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
        || !settings.relay_profiles.iter().any(|profile| profile.id == id)
    {
        return Ok(None);
    }
    let path = home.join("config.toml");
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_file() => return Ok(None),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => anyhow::bail!("无法检查 Codex 配置文件。"),
    }
    let contents = std::fs::read_to_string(&path)
        .map_err(|_| anyhow::anyhow!("无法读取 Codex 配置文件。"))?;
    let doc = toml_edit::ImDocument::parse(contents.as_str())
        .map_err(|_| anyhow::anyhow!("无法解析 Codex 配置，未修改模型目录。"))?;
    let key = "model_catalog_json";
    let Some(item) = doc.get(key) else { return Ok(None) };
    let Some(raw_path) = item.as_str() else { return Ok(None) };
    let Some(relative) = local_catalog_relative(home, raw_path)? else { return Ok(None) };
    let Some(file) = relative.file_name().and_then(|file| file.to_str()) else { return Ok(None) };
    let stem = sanitize_catalog_filename(id);
    let migrated = managed_catalog_digest(file, &stem);
    if file != format!("{stem}.json") && migrated.is_none() {
        return Ok(None);
    }
    let catalog = std::fs::read(home.join(&relative))
        .map_err(|_| anyhow::anyhow!("无法读取供应商模型目录。"))?;
    let digest = format!("{:x}", sha2::Sha256::digest(&catalog));
    if migrated.is_some_and(|saved| saved != digest)
        || !serde_json::from_slice::<Value>(&catalog).is_ok_and(|doc| doc["models"].is_array())
    {
        return Ok(None);
    }
    let Some(start) = doc.as_table().key(key).and_then(|key| key.span()).map(|span| span.start)
    else { return Ok(None) };
    let Some(end) = item.span().map(|span| span.end) else { return Ok(None) };
    // 只注释单行键，保留 CRLF、注释、顺序、用户的 model 和嵌套同名字段。
    if contents[start..end].contains(['\r', '\n']) {
        return Ok(None);
    }
    let revision = format!("{:x}", sha2::Sha256::new()
        .chain_update(id).chain_update([0]).chain_update(&contents).chain_update(digest).finalize());
    let preview = CatalogReleasePreview { file: file.to_string(), revision };
    if let Some(expected) = expected_revision {
        let _guard = native_auth_write_guard(home)?;
        anyhow::ensure!(
            expected == preview.revision
                && std::fs::read(&path).is_ok_and(|live| live == contents.as_bytes()),
            "配置或目录已变更，请重新预览。"
        );
        let mut next = contents.clone();
        next.insert_str(start, "# ");
        anyhow::ensure!(
            toml_edit::ImDocument::parse(next.as_str()).is_ok_and(|updated| !updated.contains_key(key)),
            "无法安全注释目录指针，未修改配置。"
        );
        crate::settings::atomic_write_secret(&path, next.as_bytes())
            .map_err(|_| anyhow::anyhow!("无法保存 Codex 配置文件。"))?;
    }
    Ok(Some(preview))
}

/// 只迁移当前 home 内的受管目录，不重放供应商配置或改写用户外部目录。
/// 原生 Windows 需要绝对路径（#2529），WSL 则保留共享 home 下的相对路径（#2591）。
/// 升级时另发一份无固定窗口上限的目录，让随后启动的进程支持上下文热更新。
pub fn migrate_managed_model_catalog_pointer_in_home(
    home: &Path,
    settings: &BackendSettings,
) -> anyhow::Result<bool> {
    if !settings.relay_profiles_enabled {
        return Ok(false);
    }
    let config_path = home.join("config.toml");
    let config_metadata = match std::fs::symlink_metadata(&config_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("读取 catalog 指针配置状态失败"),
    };
    // 原子写回会替换链接本身，用户自行链接的配置不属于这次窄迁移。
    if config_metadata.file_type().is_symlink() {
        return Ok(false);
    }
    let _guard = native_auth_write_guard(home)?;
    let contents = std::fs::read_to_string(&config_path).context("读取 catalog 指针配置失败")?;
    // 诊断不附带 TOML 原文，避免把用户配置中的凭据写进启动日志。
    let mut doc = parse_toml_document(&contents)
        .map_err(|_| anyhow::anyhow!("实时 config.toml 语法无效，未迁移模型 catalog 指针"))?;
    let Some(raw_path) = doc.get("model_catalog_json").and_then(Item::as_str) else {
        return Ok(false);
    };
    let Some(relative) = local_catalog_relative(home, raw_path)? else {
        return Ok(false);
    };
    let catalog_path = home.join(&relative);
    let filename = relative.file_name().expect("已验证两级相对路径");
    // 旧版可能只因导入的默认模型命中内置模板就生成了一份静态目录（#3734）。
    // 只解除当前纯官方账号自己的指针，保留文件、外部目录和显式覆写。
    let profile = settings.active_relay_profile();
    if uses_native_official_catalog(&profile)
        && active_provider_id(&doc).is_none()
        && filename == std::ffi::OsStr::new(&format!("{}.json", sanitize_catalog_filename(&profile.id)))
    {
        doc.remove("model_catalog_json");
        crate::settings::atomic_write_secret(&config_path, doc.to_string().as_bytes())
            .context("恢复官方模型目录失败")?;
        return Ok(true);
    }
    let catalog_text = std::fs::read_to_string(&catalog_path).context("读取待升级模型目录失败")?;
    let mut catalog: Value = serde_json::from_str(&catalog_text).context("解析待升级模型目录失败")?;
    let models = catalog.get_mut("models").and_then(Value::as_array_mut)
        .ok_or_else(|| anyhow::anyhow!("待升级模型目录缺少 models 数组"))?;
    let mut context_changed = false;
    for model in models {
        if model.get("max_context_window").is_some_and(Value::is_number) {
            model["max_context_window"] = Value::Null;
            context_changed = true;
        }
    }
    let relative = if context_changed {
        // 旧目录可能正被其他进程读取，也可能是聚合目录的不可变发布产物。
        let migrated_bytes = serde_json::to_vec_pretty(&catalog)?;
        let digest = format!("{:x}", sha2::Sha256::digest(&migrated_bytes));
        let migrated = Path::new("model-catalogs").join(format!(
            "{}-context-{}.json",
            catalog_path.file_stem().unwrap().to_string_lossy(),
            digest,
        ));
        let migrated_path = home.join(&migrated);
        match std::fs::read(&migrated_path) {
            Ok(existing) if existing == migrated_bytes => {}
            Ok(_) => anyhow::bail!("已存在的升级模型目录内容不匹配"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                crate::settings::atomic_write(&migrated_path, &migrated_bytes)
                    .context("发布升级后的模型目录失败")?;
            }
            Err(error) => return Err(error).context("读取升级后的模型目录失败"),
        }
        migrated
    } else {
        relative
    };
    let pointer = managed_catalog_pointer(home, &relative.to_string_lossy(), &contents)?;
    if raw_path == pointer { return Ok(false); }
    doc["model_catalog_json"] = toml_edit::value(pointer);
    crate::settings::atomic_write_secret(&config_path, doc.to_string().as_bytes())
        .context("更新升级后的模型目录指针失败")?;
    Ok(true)
}

/// 系统默认账号导入时会把当时选中的模型复制到 model_list。仅有模型名不代表
/// 要锁定官方目录，否则 Codex 无法再从当前登录账号获取新模型（#3734）。
pub(crate) fn uses_native_official_catalog(profile: &RelayProfile) -> bool {
    crate::official_login::is_official_login_profile(profile)
        && profile.model_insert_mode == crate::settings::RelayModelInsertMode::Patch
        && !profile.disable_tool_search
        && !profile.model_list.contains('[')
        && !profile.model.contains('[')
        && (profile.model_list.trim().is_empty()
            || (profile.context_window.trim().is_empty()
                && !matches!(profile.multi_agent.trim(), "v1" | "v2")))
        && [&profile.model_windows, &profile.model_auto_compact, &profile.model_metadata]
            .iter()
            .all(|field| matches!(field.trim(), "" | "{}"))
}

fn managed_catalog_digest<'a>(file: &'a str, stem: &str) -> Option<&'a str> {
    file.strip_prefix(&format!("{stem}-context-"))
        .and_then(|tail| tail.strip_suffix(".json"))
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// 首次生成仍使用原文件名。更新正在使用的目录时，沿用启动迁移的不可变版本路径，
/// 避免旧配置在校验、提交或回滚期间读到新草稿。
fn publish_managed_catalog(
    home: &Path,
    stem: &str,
    config: &str,
    catalog: &str,
    changes: &mut Vec<RelayFileChange>,
) -> anyhow::Result<String> {
    validate_managed_model_catalog(catalog)?;
    let live = read_optional_text(&home.join("config.toml"))?;
    let active = root_key_string(&live, "model_catalog_json")
        .map(|pointer| local_catalog_relative(home, &pointer))
        .transpose()?
        .flatten();
    let original = format!("model-catalogs/{stem}.json");
    let in_use = active.as_deref().is_some_and(|path| {
        path == Path::new(&original)
            || path.file_name().and_then(|name| name.to_str())
                .and_then(|file| managed_catalog_digest(file, stem)).is_some()
    });
    // 网关的多开实例引用主目录同一份固定文件，刷新时必须继续在原路径原子发布。
    let relative = if stem != crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
        && in_use
        && read_optional_bytes(&home.join(&original))?.as_deref() != Some(catalog.as_bytes())
    {
        let digest = format!("{:x}", sha2::Sha256::digest(catalog.as_bytes()));
        let version = format!("model-catalogs/{stem}-context-{digest}.json");
        if let Some(existing) = read_optional_bytes(&home.join(&version))? {
            anyhow::ensure!(existing == catalog.as_bytes(), "已存在的版本化模型目录内容不匹配");
        }
        version
    } else {
        original
    };
    let pointer = managed_catalog_pointer(home, &relative, config)?;
    write_catalog_file(changes, &home.join(relative), catalog.as_bytes())?;
    Ok(pointer)
}

fn apply_model_catalog_to_config_with_live_policy_and_settings(
    home: &Path,
    profile: &RelayProfile,
    config_text: &str,
    allow_live_external_catalog: bool,
    settings: Option<&BackendSettings>,
    changes: &mut Vec<RelayFileChange>,
) -> anyhow::Result<String> {
    let stem = sanitize_catalog_filename(&profile.id);
    let catalog_relative = format!("model-catalogs/{stem}.json");
    // 不用 canonicalize：它在 Windows 会引入 \\?\ 前缀；absolute 也能处理相对
    // CODEX_HOME，同时保持受管文件原来的位置和符号链接语义。
    let catalog_pointer = managed_catalog_pointer(home, &catalog_relative, config_text)?;
    let mut config_text = config_text.to_string();
    if let Some(catalog_json) =
        crate::aggregate_catalog::build_catalog_for_profile_with_settings(profile, settings)?
    {
        let pointer = publish_managed_catalog(home, &stem, &config_text, &catalog_json, changes)?;
        let mut doc = parse_toml_document(&config_text)?;
        // config.toml 没有 model 时补一个：优先取默认成员的模型（#2958）。
        // 目录按成员顺序输出，默认成员不一定排第一，直接取 first() 会落到别家的 cpx- 模型上。
        if root_key_string(&config_text, "model").is_none()
            && let Ok(catalog) = serde_json::from_str::<Value>(&catalog_json)
            && let Some(models) = catalog.get("models").and_then(Value::as_array)
            && let Some(default_model) = models
                .iter()
                .find(|model| model["codex_plus_default"].as_bool() == Some(true))
                .or_else(|| models.first())
                .and_then(|model| model.get("slug"))
                .and_then(Value::as_str)
        {
            doc["model"] = toml_edit::value(default_model);
        }
        doc["model_catalog_json"] = toml_edit::value(pointer);
        return Ok(normalize_optional_toml(doc));
    }
    let mut model_windows = parse_model_string_map(&profile.model_windows, "model_windows")?;
    validate_model_windows(&model_windows)?;
    let model_list = if profile.model_list.contains('[') {
        let (clean_list, migrated_windows) =
            crate::model_suffix::migrate_model_list_with_suffixes(&profile.model_list);
        for (slug, window) in migrated_windows {
            model_windows.entry(slug).or_insert(window);
        }
        clean_list
    } else {
        profile.model_list.clone()
    };
    let model_auto_compact =
        parse_model_string_map(&profile.model_auto_compact, "model_auto_compact")?;
    validate_model_auto_compact(&model_auto_compact)?;
    let model_metadata = parse_model_metadata_map(&profile.model_metadata)?;
    // 供应商级 Multi-Agent 显式选择（#2683）：只认 v1/v2，其余值一律按 Auto 落回现有行为。
    // 在所有 catalog 分支（含外部目录早退）之前计算：显式 v1 的闸门压下动作对
    // 外部目录路径同样生效，否则用户手写目录里的 v1 声明也会被 [features] 闸门
    // 单向覆盖。强制落盘只对「用户显式写了模型列表」的形态生效（见落盘判定处）。
    let provider_multi_agent = match profile.multi_agent.trim() {
        "v1" | "v2" if !model_list.trim().is_empty() => Some(profile.multi_agent.trim()),
        _ => None,
    };
    let entries = crate::model_suffix::collect_catalog_entries(
        &model_list,
        &model_windows,
        &model_auto_compact,
        &profile.model,
    );
    let entry_slugs: HashSet<String> = entries.iter().map(|entry| entry.slug.clone()).collect();
    let has_metadata_overrides = model_metadata_has_entries(&model_metadata, &entry_slugs);
    let has_per_model_overrides = has_metadata_overrides
        || entries
            .iter()
            .any(|entry| entry.suffix_window.is_some() || entry.auto_compact_percent.is_some());
    // Codex 侧 wire_api 恒为 Responses，真实上游协议仍以 profile 为准。
    // API 传输的外部目录副本和模型路由不能随会话身份改变。
    let managed_api_mode = matches!(
        profile.relay_mode,
        crate::settings::RelayMode::PureApi | crate::settings::RelayMode::MixedApi
    ) || (profile.relay_mode == crate::settings::RelayMode::Official
        && profile.official_mix_api_key);
    // 保留仅配置 custom provider、未同步模式字段的旧调用方及既有聚合策略。
    let standard_responses = profile.protocol == RelayProtocol::Responses
        && (managed_api_mode
            || active_provider_id(&parse_toml_document(&config_text)?)
                .is_some_and(|provider_id| is_custom_provider_id(&provider_id)));
    // Catalog capabilities must follow the effective config, not stale profile URLs.
    let official_deepseek_responses =
        uses_official_deepseek_responses_for_config(profile, &config_text);
    // Lite 线格式只有 ChatGPT 产品后端支持；官方登录态才可能走该通道，
    // 其余上游（公开 API / 中转）一律标准 Responses。判定基于生成后的
    // 有效 config 而非 profile 陈旧 URL，与 deepseek 判定同一模式。
    let official_login = profile.relay_mode == RelayMode::Official;
    let lite_supported = upstream_supports_responses_lite(
        effective_provider_base_url(&config_text).as_deref(),
        official_login,
    );
    let fallback = parse_optional_positive_u64(&profile.context_window, "上下文大小")?;
    // 外部 catalog 降级时的顶层兜底键（issue #2203）。顶层键对全部模型生效，
    // 是「每模型窗口用不上」时的最优可用近似。
    let auto_compact_fallback =
        parse_optional_positive_u64(&profile.auto_compact_limit, "压缩上下文大小")?;
    // 用户已手写 model_catalog_json 指针时保留，不覆盖（保 preserves_user_model_catalog_json 测试）。
    // Codex++ 管理的 catalog 必须随当前 profile 切换；否则前一个供应商的模型列表会残留。
    // 该固定文件名属于已知的其他管理器投影，不视为用户手写 catalog；
    // 切换到 Codex++ profile 时应接管，否则旧 catalog 会继续覆盖本 profile 的模型元数据。
    let existing = root_key_string(&config_text, "model_catalog_json");
    let own_catalog = existing.as_deref().is_some_and(|path| {
        path == catalog_relative || path == catalog_pointer
            || (is_codex_plus_managed_model_catalog(home, path)
                && Path::new(path).file_name().and_then(|name| name.to_str())
                    .and_then(|file| managed_catalog_digest(file, &stem)).is_some())
    });
    let own_catalog_exists = own_catalog
        && existing.as_deref().is_some_and(|path| !model_catalog_pointer_file_missing(home, path));
    if let Some(existing) = existing {
        if !own_catalog {
            if is_codex_plus_managed_model_catalog(home, &existing)
                || is_cc_switch_model_catalog(&existing)
            {
                config_text = remove_root_key(&config_text, "model_catalog_json");
            } else if model_catalog_pointer_has_unexpanded_variable(&existing)
                || model_catalog_pointer_file_missing(home, &existing)
            {
                // `%userprofile%\.codex\codex-models.json` 这类指针 codex 不展开变量，
                // 在任何机器上都读不到；「变量已展开但文件其实不存在」的形态（用户
                // 删了 catalog、换机器后路径失效、Windows 上写死别的用户目录）后果
                // 完全相同——留着会让 codex 拒绝加载整份 config.toml（#2123）。
                // 去掉它不会比现在更差——这份 catalog 反正从未生效过。后续流程会照
                // 常生成本 profile 的托管 catalog，每模型窗口得以生效，而不是整份
                // 配置拒载。
                config_text = remove_root_key(&config_text, "model_catalog_json");
            } else {
                if has_per_model_overrides {
                    // 用户手写了外部 catalog 且本 profile 配了每模型窗口/元数据。
                    // 过去直接 bail，代价是用户**完全切不了供应商**——远比「特性降级」严重。
                    // 改为保留外部指针、写顶层兜底键，并让调用方带 warning（issue #2203）。
                    return Ok(apply_external_catalog_fallback(
                        &config_text,
                        fallback,
                        auto_compact_fallback,
                    ));
                }
                if official_deepseek_responses {
                    return Ok(config_text.to_string());
                }
                if standard_responses
                    && let Some(catalog) = standard_responses_catalog_copy(
                        home,
                        &existing,
                        &entries,
                        fallback,
                        lite_supported || profile.trust_upstream_catalog_lite,
                    )?
                {
                    let mut doc = parse_toml_document(&config_text)?;
                    let pointer = publish_managed_catalog(home, &stem, &config_text, &catalog, changes)?;
                    doc["model_catalog_json"] = toml_edit::value(pointer);
                    if provider_multi_agent == Some("v1") {
                        gate_multi_agent_v2_for_v1(home, &mut doc, changes)?;
                    }
                    return Ok(normalize_optional_toml(doc));
                }
                if provider_multi_agent == Some("v1") {
                    // 外部目录原样保留，但 v1 的闸门联动不能省（#2683）。
                    let mut doc = parse_toml_document(&config_text)?;
                    gate_multi_agent_v2_for_v1(home, &mut doc, changes)?;
                    return Ok(normalize_optional_toml(doc));
                }
                return Ok(config_text);
            }
        }
    }
    if allow_live_external_catalog && !official_deepseek_responses
        && let Some(external_catalog) = live_external_model_catalog(home)
    {
        if has_per_model_overrides {
            // 同上一处：live 里已有外部指针且本 profile 配了每模型覆盖时，
            // 降级为「保留外部指针 + 顶层兜底键」，不再拒绝整次切换（issue #2203）。
            return Ok(apply_external_catalog_fallback(
                &config_text,
                fallback,
                auto_compact_fallback,
            ));
        }
        let mut doc = parse_toml_document(&config_text)?;
        if standard_responses
            && let Some(catalog) = standard_responses_catalog_copy(
                home,
                &external_catalog,
                &entries,
                fallback,
                lite_supported || profile.trust_upstream_catalog_lite,
            )?
        {
            let pointer = publish_managed_catalog(home, &stem, &config_text, &catalog, changes)?;
            doc["model_catalog_json"] = toml_edit::value(pointer);
        } else {
            doc["model_catalog_json"] = toml_edit::value(external_catalog);
        }
        // 外部目录（含 copy 副本）路径同样执行 v1 闸门联动（#2683）。
        if provider_multi_agent == Some("v1") {
            gate_multi_agent_v2_for_v1(home, &mut doc, changes)?;
        }
        return Ok(normalize_optional_toml(doc));
    }
    // Known bundled metadata entries need a catalog even without a user-supplied window.
    // 托管 Responses 传输走 model_routes 时需要 catalog，与会话身份无关；
    // 纯平铺 model_list 且无窗口/元数据的仍保持"不生成"契约（无后缀不落盘，见既有测试）。
    // 上游不认 tool_search 时必须落 catalog 关掉该能力，否则 Codex 照发、整单 400。
    // 已经存在的托管 catalog 必须随当前模型列表重建：否则用户在供应商渠道里
    // 增删/重命名模型后，Codex 重启读到的仍是旧 catalog，选择器不刷新
    // （#2081）。「从没生成过 catalog 的平铺 model_list」保持不凭空创建。
    // 仅限仍有多模型条目时刷新：模型列表收敛回单个无窗口模型时，平铺列表本身
    // 就够用，继续落 catalog 会架空「关闭每模型覆盖即删除指针」的既有契约
    // （见 tests/model_catalog_paths.rs）。
    // 只数模型列表本身：entries 还会把当前 profile.model 放在最前面，
    // 「列表 a + 默认模型 b」不能算成多模型。
    let listed_models = model_list
        .split(['\r', '\n', ','])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect::<HashSet<_>>()
        .len();
    let existing_managed_catalog = own_catalog_exists && listed_models > 1;
    // 供应商级 Multi-Agent 显式选择（#2683）：只认 v1/v2，其余值一律按 Auto 落回现有行为。
    // 提前到落盘判定之前计算：显式选择必须落 catalog，否则单模型无覆盖的
    // 「无后缀不落盘」契约会把声明静默吞掉，设置形同虚设。
    // 但强制落盘只对「用户显式写了模型列表」的形态生效：模型列表留空时 catalog
    // 只有 0~1 个条目，会替换 Codex 内置的官方模型列表（选择器变空）——Mixed API
    // （官方登录+API）走同一条链路且字段可见，必须沿用上面的空列表保护。
    if !should_write_managed_model_catalog(
        &entries,
        has_metadata_overrides,
        standard_responses,
        profile.has_model_routes(),
        official_deepseek_responses,
        // 只有用户显式写了模型列表时，供应商级窗口才落 catalog：模型列表留空
        // （典型是官方登录）时 catalog 里只剩 0~1 个模型，会替换 Codex 内置的
        // 官方模型列表，选择器变空；这种情况沿用顶层 model_context_window。
        fallback.is_some() && !model_list.trim().is_empty(),
    ) && provider_multi_agent.is_none()
        && !upstream_rejects_tool_search(profile)
        && !profile.strips_responses_image_detail()
        && !existing_managed_catalog
    {
        let mut doc = parse_toml_document(&config_text)?;
        if own_catalog {
            doc.remove("model_catalog_json");
        }
        return Ok(normalize_optional_toml(doc));
    }
    let top_level = TopLevelContextLimits::for_entries(&config_text, &entries);
    // Lite 线格式跟随上游能力：仅官方登录态 + ChatGPT 后端保留模板原值，
    // 公开 API / 第三方中转一律关闭（标准 Responses），不再以 provider id 近似判断。
    let catalog_json = crate::model_suffix::build_model_catalog_json_with_capabilities(
        &entries,
        fallback.or(top_level.fallback_window()),
        |slug| model_metadata_template(&model_metadata, slug),
        (!lite_supported).then_some(false),
        official_deepseek_responses,
        provider_multi_agent,
        profile.protocol == crate::settings::RelayProtocol::ChatCompletions,
    );
    let catalog_json = top_level.fold_compact_limit_into_catalog(&catalog_json, &entries)?;
    let catalog_json = apply_model_metadata_overrides(&catalog_json, &model_metadata)?;
    let catalog_json =
        crate::gateway::opencode::apply_hy4_catalog_json_metadata(profile, &catalog_json)?;
    let catalog_json = if upstream_rejects_tool_search(profile) {
        disable_search_tool_in_catalog(&catalog_json)?
    } else {
        catalog_json
    };
    let catalog_json = if profile.strips_responses_image_detail() {
        disable_image_detail_original_in_catalog(&catalog_json)?
    } else {
        catalog_json
    };
    let catalog_json = fill_required_catalog_fields_json(&catalog_json)?;
    let pointer = publish_managed_catalog(home, &stem, &config_text, &catalog_json, changes)?;
    let mut doc = parse_toml_document(&config_text)?;
    doc["model_catalog_json"] = toml_edit::value(pointer);
    top_level.remove_folded_keys(&mut doc);
    // #2683 / #3486：供应商级选 v1 时始终压闸；生成的模型目录（含聚合网关与每模型覆盖）里存在
    // 声明 multi_agent_version = "v1" 的条目时，若 live/当前配置启用了 `[features] multi_agent_v2`
    // （或已有压闸存档），同样压下 multi_agent_v2 = false——上游 schema 明言
    // 「An enabled features.multi_agent_v2 setting takes precedence」，未启用时则不污染 config.toml。
    if provider_multi_agent == Some("v1")
        || (catalog_declares_multi_agent_v1(&catalog_json)
            && multi_agent_v2_gate_needed_for_catalog(home, &doc))
    {
        gate_multi_agent_v2_for_v1(home, &mut doc, changes)?;
    }
    Ok(normalize_optional_toml(doc))
}

/// 生成的 model_catalog_json 里是否有任一模型条目显式声明了 `multi_agent_version = "v1"`（#3486）。
fn catalog_declares_multi_agent_v1(catalog_json: &str) -> bool {
    serde_json::from_str::<Value>(catalog_json)
        .ok()
        .and_then(|value| value.get("models")?.as_array().cloned())
        .is_some_and(|models| {
            models.iter().any(|model| {
                model
                    .get("multi_agent_version")
                    .and_then(Value::as_str)
                    .is_some_and(|version| version == "v1")
            })
        })
}

/// 目录含 v1 条目时，是否需要压下 `[features] multi_agent_v2`：仅当 live 或当前文档
/// 启用了 `multi_agent_v2`（布尔 true，或子表未显式 `enabled = false`），或已存在压闸存档。
fn multi_agent_v2_gate_needed_for_catalog(home: &Path, doc: &DocumentMut) -> bool {
    fn item_enables_v2(item: &Item) -> bool {
        if let Some(enabled) = item.as_bool() {
            return enabled;
        }
        if let Some(table) = item.as_table_like() {
            return table
                .get("enabled")
                .and_then(Item::as_bool)
                .unwrap_or(true);
        }
        false
    }
    if multi_agent_gate_stash_path(home).exists() {
        return true;
    }
    if doc
        .get("features")
        .and_then(Item::as_table_like)
        .and_then(|features| features.get("multi_agent_v2"))
        .is_some_and(item_enables_v2)
    {
        return true;
    }
    matches!(
        live_multi_agent_v2_item(home),
        Ok(Some(item)) if item_enables_v2(&item)
    )
}

/// 自定义请求头条数上限：防止设置文件被撑爆以及表单渲染卡顿。
const MAX_RELAY_CUSTOM_HEADERS: usize = 64;

/// 保存前规范化自定义请求头：去掉空行、压缩首尾空白、并做结构校验。
///
/// 校验规则统一在 `relay_headers` 里，测试连接 / 模型列表 / 协议代理三处共用。
fn normalize_relay_headers(
    headers: &mut Vec<crate::settings::RelayHeaderKeyValue>,
) -> anyhow::Result<()> {
    *headers = crate::relay_headers::normalized(headers);
    if headers.len() > MAX_RELAY_CUSTOM_HEADERS {
        anyhow::bail!("自定义请求头最多 {MAX_RELAY_CUSTOM_HEADERS} 条");
    }
    crate::relay_headers::validate(headers)
}

fn parse_model_string_map(
    value: &str,
    field_name: &str,
) -> anyhow::Result<HashMap<String, String>> {
    if value.trim().is_empty() {
        return Ok(HashMap::new());
    }
    let parsed: Value = serde_json::from_str(value)
        .map_err(|error| anyhow::anyhow!("{field_name} JSON 解析失败：{error}"))?;
    let object = parsed
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("{field_name} 必须是 JSON 对象"))?;
    object
        .iter()
        .map(|(key, value)| {
            let value = value
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("{field_name} 的模型 {key} 值必须是字符串"))?;
            Ok((key.clone(), value.to_string()))
        })
        .collect()
}

fn validate_model_windows(model_windows: &HashMap<String, String>) -> anyhow::Result<()> {
    for (slug, value) in model_windows {
        if crate::model_suffix::parse_window_token(value).is_none() {
            anyhow::bail!("model_windows 的模型 {slug} 窗口值无效：{value}");
        }
    }
    Ok(())
}

fn validate_model_auto_compact(model_auto_compact: &HashMap<String, String>) -> anyhow::Result<()> {
    for (slug, value) in model_auto_compact {
        if crate::model_suffix::parse_compact_percent(value).is_none() {
            anyhow::bail!("model_auto_compact 的模型 {slug} 百分比无效：{value}");
        }
    }
    Ok(())
}

pub(crate) fn parse_model_metadata_map(metadata_json: &str) -> anyhow::Result<serde_json::Map<String, Value>> {
    if metadata_json.trim().is_empty() {
        return Ok(serde_json::Map::new());
    }
    let value: Value = serde_json::from_str(metadata_json)
        .map_err(|error| anyhow::anyhow!("model_metadata JSON 解析失败：{error}"))?;
    let map = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("model_metadata 必须是 JSON 对象"))?;
    // 与前端 canonicalizeModelMetadataMap 完全对齐：key 统一剥 [1M] 后缀并做
    // ASCII 小写归一，同名变体（大小写/后缀差异）后写者胜。否则旧数据里
    // "DeepSeek-V4-Pro" 与 "deepseek-v4-pro[512K]" 会在前端显示与 Rust 生成
    // catalog 两侧各选一份覆盖（前端末位胜、这里首位胜），界面与生效值分叉。
    let mut canonical = serde_json::Map::new();
    for (slug, metadata) in map {
        if !metadata.is_object() {
            anyhow::bail!("model_metadata 的模型 {slug} 值必须是对象");
        }
        validate_catalog_model_fields(slug, metadata, false)?;
        if let Some(mode) = metadata.get("tool_mode").filter(|mode| !mode.is_null())
            && !matches!(mode.as_str(), Some("direct" | "code_mode_only"))
        {
            anyhow::bail!("model_metadata 的模型 {slug} 的 tool_mode 只支持 direct 或 code_mode_only");
        }
        let normalized = crate::model_suffix::parse_model_suffix(slug).0;
        if normalized.is_empty() {
            continue;
        }
        // 注入层接受两种拼写，但原生 app-server 和网关能力交集只读 snake_case。
        // 先在用户覆写内归一，再覆盖内置模板，避免能贴图却无法发送（#3723）。
        let mut metadata = metadata.clone();
        let fields = metadata.as_object_mut().expect("已验证模型元数据为对象");
        for (camel, snake) in [
            ("inputModalities", "input_modalities"),
            ("supportsImageDetailOriginal", "supports_image_detail_original"),
        ] {
            if let Some(value) = fields.remove(camel) {
                fields.entry(snake).or_insert(value);
            }
        }
        canonical.insert(normalized.to_ascii_lowercase(), metadata);
    }
    Ok(canonical)
}

fn model_metadata_has_entries(
    metadata: &serde_json::Map<String, Value>,
    entry_slugs: &HashSet<String>,
) -> bool {
    // metadata 的 key 已由 parse_model_metadata_map 归一化，entry slug 侧做
    // 同样归一后直接求交。
    let normalized_entry_slugs = entry_slugs
        .iter()
        .map(|slug| {
            crate::model_suffix::parse_model_suffix(slug)
                .0
                .to_ascii_lowercase()
        })
        .collect::<HashSet<_>>();
    metadata.keys().any(|slug| normalized_entry_slugs.contains(slug))
}

/// 网关逻辑名和传输别名都由元数据指定上游，不能把含斜杠的原生模型名当作路由拆分。
pub(crate) fn model_metadata_template(
    metadata: &serde_json::Map<String, Value>,
    slug: &str,
) -> Option<(Value, bool)> {
    let fields = model_metadata_override_for_slug(metadata, slug)?;
    if let Some(upstream) = fields.get("codex_plus_template_slug").and_then(Value::as_str) {
        return Some(crate::model_suffix::model_template_entry(upstream));
    }
    let upstream = fields.get("codex_plus_instructions_slug")?.as_str()?;
    Some(crate::model_suffix::routed_instructions_template(slug, upstream))
}

fn model_metadata_override_for_slug<'a>(
    override_map: &'a serde_json::Map<String, Value>,
    slug: &str,
) -> Option<&'a serde_json::Map<String, Value>> {
    // override_map 的 key 已由 parse_model_metadata_map 归一化（剥后缀 +
    // 小写、变体去重），查询 slug 做同样归一后直接命中。
    let normalized_slug = crate::model_suffix::parse_model_suffix(slug)
        .0
        .to_ascii_lowercase();
    override_map
        .get(&normalized_slug)
        .and_then(Value::as_object)
}

/// 判断当前 profile 是否需要由 CodexPlusPlus 托管写入 model catalog。
///
/// 该谓词只依赖已解析的 catalog 条目和 profile 能力事实，不读取磁盘，也不
/// 改变外部 catalog 的接管、冲突回滚及 per-profile 单值行为。
fn should_write_managed_model_catalog(
    entries: &[crate::model_suffix::ModelCatalogEntry],
    metadata_overrides: bool,
    standard_responses: bool,
    has_model_routes: bool,
    official_deepseek_responses: bool,
    has_profile_window: bool,
) -> bool {
    // profile 级窗口（`context_window`）也必须落 catalog：只配全局窗口、模型列表
    // 不带后缀时，过去不会生成 catalog，Codex 继续用内置默认窗口，用户看到的仍是
    // 272k（issue #2590）。有全局窗口时把每模型条目写成该窗口即可。
    metadata_overrides
        || has_profile_window
        || entries.iter().any(|entry| {
            entry.suffix_window.is_some()
                || entry.auto_compact_percent.is_some()
                || crate::model_suffix::requires_bundled_metadata_catalog(&entry.slug)
                || (official_deepseek_responses && entry.slug.starts_with("deepseek-v4-"))
        })
        || (standard_responses && has_model_routes)
}

#[cfg(test)]
mod managed_catalog_predicate_tests {
    use super::{
        apply_model_metadata_overrides, model_metadata_has_entries,
        model_metadata_override_for_slug, parse_model_metadata_map,
        should_write_managed_model_catalog,
    };
    use crate::model_suffix::ModelCatalogEntry;
    use serde_json::{Value, json};
    use std::collections::HashSet;

    #[test]
    fn tool_mode_overrides_separate_incompatible_history_and_keep_native_hash() {
        let catalog = json!({"models": [
            {"slug":"native","tool_mode":"code_mode_only","comp_hash":"native"},
            {"slug":"third","comp_hash":"plain"}
        ]});
        let mut profile = crate::settings::RelayProfile {
            model_metadata: json!({"native":{"tool_mode":"code_mode_only"},
                                   "third":{"tool_mode":"code_mode_only"}}).to_string(),
            ..Default::default()
        };
        let apply = |profile: &crate::settings::RelayProfile| {
            let map = parse_model_metadata_map(&profile.model_metadata).unwrap();
            let result = apply_model_metadata_overrides(&catalog.to_string(), &map).unwrap();
            serde_json::from_str::<Value>(&result).unwrap()
        };
        let response = apply(&profile);
        assert_eq!(response["models"][0]["comp_hash"], "native");
        assert_eq!(response["models"][1]["comp_hash"], "plain-code-mode");
        profile.model_metadata = json!({"native":{"tool_mode":"direct"}}).to_string();
        let direct = apply(&profile);
        assert_eq!(direct["models"][0]["comp_hash"], "native-direct");
        assert_eq!(direct["models"][1]["comp_hash"], "plain");
        assert!(parse_model_metadata_map(r#"{"a":{"tool_mode":"auto"}}"#).is_err());
    }

    #[test]
    fn prefixed_official_model_inherits_native_template_before_route_overrides() {
        let home = tempfile::tempdir().unwrap();
        let profile = crate::settings::RelayProfile {
            id: "prefix-test".into(),
            model: "gpt-6.3-astra".into(),
            model_list: "gpt-6.3-astra\nteam/gpt-6.3-astra".into(),
            model_metadata: json!({
                "gpt-6.3-astra": {"multi_agent_version": "v1"},
                "team/gpt-6.3-astra": {
                    "codex_plus_template_slug": "gpt-6.3-astra",
                    "multi_agent_version": "v2",
                    "display_name": "Team Astra"
                }
            }).to_string(),
            ..Default::default()
        };
        super::apply_model_catalog_to_config(home.path(), &profile, "").unwrap();
        let path = home.path().join("model-catalogs/prefix-test.json");
        let catalog: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let find = |slug: &str| catalog["models"].as_array().unwrap().iter()
            .find(|model| model["slug"] == slug).unwrap();
        let bare = find("gpt-6.3-astra");
        let pinned = find("team/gpt-6.3-astra");
        for key in ["base_instructions", "model_messages", "supports_parallel_tool_calls",
                    "supports_reasoning_effort_updates", "experimental_supported_tools",
                    "node_repl_auto_review_required", "tool_mode", "comp_hash"] {
            assert_eq!(pinned.get(key), bare.get(key), "{key}");
        }
        assert_eq!(bare["multi_agent_version"], "v1");
        assert_eq!(pinned["multi_agent_version"], "v2");
        assert_eq!(pinned["display_name"], "Team Astra");
        assert!(pinned.get("codex_plus_template_slug").is_none());
    }

    #[test]
    fn sparse_catalog_defaults_to_no_experimental_tools_and_preserves_declared_tools() {
        let mut catalog = json!({"models": [
            {"slug": "partial"},
            {"slug": "null", "experimental_supported_tools": null},
            {"slug": "declared", "experimental_supported_tools": ["fixture-tool"]}
        ]});
        super::fill_required_catalog_fields(&mut catalog);
        let models = &catalog["models"];
        assert_eq!(models[0]["experimental_supported_tools"], json!([]));
        assert_eq!(models[1]["experimental_supported_tools"], json!([]));
        assert_eq!(models[2]["experimental_supported_tools"], json!(["fixture-tool"]));
    }

    #[test]
    fn fast_metadata_modes_preserve_other_tiers_and_never_leak_the_private_marker() {
        #[derive(serde::Deserialize)]
        struct NativeModelServiceTier { id: String, name: String, description: String }
        let base = json!({"models":[{"slug":"grok-custom", "context_window":128000,
            "service_tiers":[{"id":"flex", "name":"Flex", "description":"Existing tier"}],
            "additional_speed_tiers":["slow"]}]}).to_string();
        for mode in ["supported", "unsupported", "inherit"] {
            let overrides = parse_model_metadata_map(&json!({"grok-custom":{"codex_plus_fast_support":mode}}).to_string()).unwrap();
            let generated: Value = serde_json::from_str(&apply_model_metadata_overrides(&base, &overrides).unwrap()).unwrap();
            let model = &generated["models"][0];
            let tiers: Vec<NativeModelServiceTier> = serde_json::from_value(model["service_tiers"].clone()).unwrap();
            assert_eq!(tiers[0].id, "flex");
            assert_eq!(tiers[0].name, "Flex");
            assert!(!tiers[0].description.is_empty());
            assert!(model.get("codex_plus_fast_support").is_none());
            assert_eq!(model["service_tiers"][0]["id"], "flex");
            assert_eq!(model["additional_speed_tiers"][0], "slow");
            let priority = model["service_tiers"].as_array().unwrap().iter().find(|tier| tier["id"] == "priority");
            assert_eq!(priority.is_some(), mode == "supported");
            if let Some(priority) = priority {
                for field in ["id", "name", "description"] { assert!(priority[field].is_string()); }
            }
        }
    }

    fn entry(slug: &str) -> ModelCatalogEntry {
        ModelCatalogEntry {
            slug: slug.to_string(),
            display_name: slug.to_string(),
            suffix_window: None,
            auto_compact_percent: None,
        }
    }

    #[test]
    fn predicate_keeps_plain_profile_without_routes_unmanaged() {
        assert!(!should_write_managed_model_catalog(
            &[entry("custom-model")],
            false,
            false,
            false,
            false,
            false,
        ));
    }

    #[test]
    fn predicate_writes_for_profile_level_window_without_suffixes() {
        // #2590：只配 profile 级 context_window、模型列表不带 [1M] 后缀时，
        // 也必须生成 catalog，否则 Codex 继续按内置 272k 窗口压缩。
        assert!(should_write_managed_model_catalog(
            &[entry("custom-model")],
            false,
            false,
            false,
            false,
            true,
        ));
    }

    #[test]
    fn predicate_writes_for_per_model_window_compact_or_metadata() {
        let mut window = entry("custom-model");
        window.suffix_window = Some(1_000_000);
        assert!(should_write_managed_model_catalog(
            &[window], false, false, false, false, false
        ));

        let mut compact = entry("custom-model");
        compact.auto_compact_percent = Some(80_000_000);
        assert!(should_write_managed_model_catalog(
            &[compact], false, false, false, false, false
        ));
        assert!(should_write_managed_model_catalog(
            &[entry("custom-model")],
            true,
            false,
            false,
            false,
            false,
        ));
    }

    #[test]
    fn predicate_writes_for_routes_or_official_deepseek() {
        assert!(should_write_managed_model_catalog(
            &[entry("custom-model")],
            false,
            true,
            true,
            false,
            false,
        ));
        assert!(should_write_managed_model_catalog(
            &[entry("deepseek-v4-pro")],
            false,
            false,
            false,
            true,
            false,
        ));
    }

    #[test]
    fn metadata_keys_match_catalog_slugs_case_insensitively_and_without_suffix() {
        // 生产链路里 has_entries 的入参恒来自 parse_model_metadata_map（key
        // 已归一），这里走同一管道构造。
        let metadata = parse_model_metadata_map(r#"{"DeepSeek-V4-Pro[1M]": {"description": "custom"}}"#).unwrap();
        let slugs = HashSet::from(["deepseek-v4-pro".to_string()]);
        assert!(model_metadata_has_entries(&metadata, &slugs));
    }

    #[test]
    fn metadata_map_normalizes_keys_with_last_write_wins() {
        // 同名变体（大小写/后缀）归一到同一 key，后写者胜——与前端
        // canonicalizeModelMetadataMap 一致，否则两侧各选一份覆盖。
        let metadata = parse_model_metadata_map(
            r#"{
                "DeepSeek-V4-Pro": {"description": "first"},
                "deepseek-v4-pro[512K]": {"description": "second"}
            }"#,
        )
        .unwrap();
        assert_eq!(metadata.len(), 1);
        assert_eq!(metadata["deepseek-v4-pro"]["description"], "second");

        // 覆盖查找同样按归一 key 命中：catalog 侧的 slug 带大小写变体也能查到。
        let override_map =
            parse_model_metadata_map(r#"{"GLM-5.3": {"display_name": "GLM"}}"#).unwrap();
        assert_eq!(
            model_metadata_override_for_slug(&override_map, "glm-5.3")
                .unwrap()["display_name"],
            "GLM"
        );
        assert_eq!(
            model_metadata_override_for_slug(&override_map, "GLM-5.3[1M]")
                .unwrap()["display_name"],
            "GLM"
        );
        assert!(model_metadata_override_for_slug(&override_map, "other").is_none());
    }

    #[test]
    fn metadata_overlay_uses_canonical_slug_and_preserves_managed_fields() {
        let metadata = parse_model_metadata_map(
            r#"{"DeepSeek-V4-Pro[1M]": {
                "description": "custom",
                "context_window": 1,
                "max_context_window": 1
            }}"#,
        )
        .unwrap();
        let catalog = json!({"models": [{
            "slug": "deepseek-v4-pro",
            "context_window": 272000,
            "max_context_window": 272000
        }]});
        let result = apply_model_metadata_overrides(&catalog.to_string(), &metadata).unwrap();
        let value: Value = serde_json::from_str(&result).unwrap();
        let model = &value["models"][0];
        assert_eq!(model["description"], "custom");
        assert_eq!(model["context_window"], 272000);
        assert_eq!(model["max_context_window"], 272000);
    }
}

pub(crate) fn apply_model_metadata_overrides(
    catalog_json: &str,
    override_map: &serde_json::Map<String, Value>,
) -> anyhow::Result<String> {
    if override_map.is_empty() {
        return Ok(catalog_json.to_string());
    }
    let mut catalog: Value = serde_json::from_str(catalog_json)
        .map_err(|error| anyhow::anyhow!("catalog JSON 解析失败：{error}"))?;
    let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut) else {
        return Ok(catalog_json.to_string());
    };
    for model in models {
        let Some(slug) = model.get("slug").and_then(Value::as_str) else {
            continue;
        };
        let Some(user_override) = model_metadata_override_for_slug(override_map, slug) else {
            continue;
        };
        let Some(model_object) = model.as_object_mut() else {
            continue;
        };
        let was_code_mode = model_object.get("tool_mode").and_then(Value::as_str) == Some("code_mode_only");
        for (key, value) in user_override {
            // 窗口与压缩阈值由 model_windows / model_auto_compact 生成（issue #2191）；
            // max_context_window 是 codex 运行时的 clamp 权威，绝不能被历史 metadata 残留值覆盖。
            if matches!(
                key.as_str(),
                "slug" | "context_window" | "max_context_window" | "auto_compact_token_limit"
                | "codex_plus_fast_support" | "codex_plus_template_slug" | "codex_plus_instructions_slug"
            ) {
                continue;
            }
            model_object.insert(key.clone(), value.clone());
        }
        // Code Mode 和普通工具历史不兼容，显式启用时保留原分组并隔开两种历史。
        let code_mode = model["tool_mode"].as_str() == Some("code_mode_only");
        if was_code_mode != code_mode && !user_override.contains_key("comp_hash") {
            let base = model["comp_hash"].as_str().unwrap_or("codex-plus");
            let mode = if code_mode { "code-mode" } else { "direct" };
            model["comp_hash"] = json!(format!("{base}-{mode}"));
        }
        if user_override.get("codex_plus_reasoning_parameters").and_then(Value::as_str) == Some("omit") {
            model["supported_reasoning_levels"] = json!([]);
            model["default_reasoning_level"] = Value::Null;
            model["supports_reasoning_summaries"] = json!(false);
        }
        if let Some(supported) = crate::model_suffix::model_fast_override(user_override) {
            crate::model_suffix::apply_model_fast_support(model, supported);
        }
    }
    Ok(serde_json::to_string_pretty(&catalog)?)
}

/// 补齐 Codex 解析目录时必填、但借来的模板里可能没有的字段。
///
/// `supports_reasoning_summaries` 在部分 Codex 版本里是必填布尔：缺了整份目录解析失败、
/// 回退默认配置，对话开不起来（#3342）。新版 Codex 的模型缓存里已经没有这个字段，
/// 从缓存借模板时就会缺；缺省按 Codex 新版自己的默认值 `false` 补上，已有的值不动。
pub(crate) fn fill_required_catalog_fields(catalog: &mut Value) {
    let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut) else {
        return;
    };
    for model in models {
        let Some(model) = model.as_object_mut() else {
            continue;
        };
        if !model.get("supports_reasoning_summaries").is_some_and(Value::is_boolean) {
            model.insert("supports_reasoning_summaries".to_string(), json!(false));
        }
        // 0.178 读取精简缓存与兼容层合成的目录时要求此数组；没有声明时不借用别的模型的工具。
        if !model.get("experimental_supported_tools").is_some_and(Value::is_array) {
            model.insert("experimental_supported_tools".to_string(), json!([]));
        }
    }
}

fn fill_required_catalog_fields_json(catalog_json: &str) -> anyhow::Result<String> {
    let mut catalog: Value = serde_json::from_str(catalog_json)
        .map_err(|error| anyhow::anyhow!("catalog JSON 解析失败：{error}"))?;
    let before = catalog.clone();
    fill_required_catalog_fields(&mut catalog);
    if catalog == before {
        return Ok(catalog_json.to_string());
    }
    Ok(serde_json::to_string_pretty(&catalog)?)
}

fn validate_catalog_model_fields(slug: &str, model: &Value, require_fields: bool) -> anyhow::Result<()> {
    for (field, valid) in [
        ("base_instructions", Value::is_string as fn(&Value) -> bool),
        ("supports_parallel_tool_calls", Value::is_boolean as fn(&Value) -> bool),
    ] {
        match model.get(field) {
            Some(value) if valid(value) => {},
            None if !require_fields => {},
            _ => anyhow::bail!("模型 {slug} 的 {field} 类型无效（期望 {}），原目录未修改", if field == "base_instructions" { "string" } else { "boolean" }),
        }
    }
    Ok(())
}

pub(crate) fn validate_managed_model_catalog(catalog: &str) -> anyhow::Result<()> {
    let catalog: Value = serde_json::from_str(catalog)?;
    let models = catalog.get("models").and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("受管模型目录缺少 models 数组"))?;
    for model in models {
        let slug = model.get("slug").and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("受管模型目录缺少模型 slug"))?;
        validate_catalog_model_fields(slug, model, true)?;
    }
    Ok(())
}

pub(crate) fn uses_official_deepseek_responses(profile: &RelayProfile) -> bool {
    if profile.protocol != RelayProtocol::Responses {
        return false;
    }
    let resolved_base_url = relay_profile_base_url(profile);
    [
        profile.base_url.as_str(),
        profile.upstream_base_url.as_str(),
        resolved_base_url.as_str(),
    ]
    .iter()
    .any(|base_url| deepseek_api_base_url(base_url))
}

/// Kimi 官方（Moonshot 开放平台 / Kimi For Coding）的 Responses 接口不认识 Codex 的
/// `tool_search` 工具类型，请求里带上就整单 400
/// （`tools.N: tool type "tool_search" is not supported`）。
/// 这类上游生成 catalog 时要关掉 `supports_search_tool`，Codex 才不会发该工具，
/// 改为直接列出 MCP 工具。Chat Completions 协议由代理把 tool_search 转成 function
/// 工具，不受影响，因此只判定 Responses。
pub(crate) fn upstream_rejects_tool_search(profile: &RelayProfile) -> bool {
    // 手动开关优先：非 Kimi 的中转也可能不认 tool_search（#2868）。
    if profile.disable_tool_search {
        return true;
    }
    if profile.protocol != RelayProtocol::Responses {
        return false;
    }
    let resolved_base_url = relay_profile_base_url(profile);
    [
        profile.base_url.as_str(),
        profile.upstream_base_url.as_str(),
        resolved_base_url.as_str(),
    ]
    .iter()
    .any(|base_url| kimi_official_base_url(base_url))
}

/// Kimi 官方（Moonshot 开放平台 / Kimi For Coding）的 Responses 接口只认
/// `reasoning.encrypted_content`，Codex 客户端私有的 `output.encrypted_content`
/// 会让整单 400（issue #3026）。官方 ChatGPT 路径不受影响。
pub(crate) fn upstream_is_kimi_official_responses(profile: &RelayProfile) -> bool {
    if profile.protocol != RelayProtocol::Responses {
        return false;
    }
    let resolved_base_url = relay_profile_base_url(profile);
    [
        profile.base_url.as_str(),
        profile.upstream_base_url.as_str(),
        resolved_base_url.as_str(),
    ]
    .iter()
    .any(|base_url| kimi_official_base_url(base_url))
}

fn kimi_official_base_url(base_url: &str) -> bool {
    let host = base_url
        .trim()
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    ["moonshot.cn", "moonshot.ai", "kimi.com"]
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

/// 把 catalog 里所有模型的 `supports_search_tool` 置为 false。
/// 须在 `apply_model_metadata_overrides` 之后调用：管理器「保存此模型」会把整份元数据
/// （含模板里的 `supports_search_tool: true`）存成覆盖，覆盖优先会让改任意一项就复发；
/// 上游本来就拒收该工具，允许打开没有意义。
pub(crate) fn disable_search_tool_in_catalog(catalog_json: &str) -> anyhow::Result<String> {
    let mut catalog: Value = serde_json::from_str(catalog_json)
        .map_err(|error| anyhow::anyhow!("catalog JSON 解析失败：{error}"))?;
    let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut) else {
        return Ok(catalog_json.to_string());
    };
    for model in models.iter_mut().filter(|model| model.is_object()) {
        model["supports_search_tool"] = json!(false);
    }
    Ok(serde_json::to_string_pretty(&catalog)?)
}

/// 把 catalog 里所有模型的 `supports_image_detail_original` 置为 false（#3878）。
/// 须在 `apply_model_metadata_overrides` 之后调用：供应商开启「移除 Responses 图片 detail 字段」
/// 表示该上游不接受 `detail: "original"`，目录侧同步关闭后 Codex 不会再按原图细节发送，
/// 已保存的整份元数据覆写也不能把它重新打开。
pub(crate) fn disable_image_detail_original_in_catalog(
    catalog_json: &str,
) -> anyhow::Result<String> {
    let mut catalog: Value = serde_json::from_str(catalog_json)
        .map_err(|error| anyhow::anyhow!("catalog JSON 解析失败：{error}"))?;
    let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut) else {
        return Ok(catalog_json.to_string());
    };
    for model in models.iter_mut().filter(|model| model.is_object()) {
        model["supports_image_detail_original"] = json!(false);
    }
    Ok(serde_json::to_string_pretty(&catalog)?)
}

fn deepseek_api_base_url(base_url: &str) -> bool {
    let host = base_url
        .trim()
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    host == "deepseek.com" || host.ends_with(".deepseek.com")
}

/// Responses Lite 线格式（X-OpenAI-Internal-Codex-Responses-Lite 头）只有
/// ChatGPT 产品后端实现；官方公开 API（api.openai.com）与第三方中转均只支持
/// 标准 Responses（判定锚点对齐 sub2api accountCodexToolCapabilities：
/// 认证模式 + 有效 base_url 主机名，而非 provider id）。
///
/// false 是安全默认：declared false 而上游其实支持，损失的只是 Lite 降级优化；
/// declared true 而上游不支持，是运行时不可预期的线格式错配。
/// URL 解析失败一律 false，不猜测。
fn upstream_supports_responses_lite(effective_base_url: Option<&str>, official_login: bool) -> bool {
    if !official_login {
        return false;
    }
    let Some(base_url) = effective_base_url else {
        return false;
    };
    let host = base_url
        .trim()
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    host == "chatgpt.com" || host.ends_with(".chatgpt.com")
}

/// 从生成后的有效 config 读取 active transport provider 的 base_url。
/// 注意会话身份（model_provider）可能是保留 id（openai），但 base_url 实际
/// 写在传输表 [model_providers.custom]；故用 active_or_default_provider_id
/// 定位，openai 身份回落 custom 表。仍查不到时回落顶层 base_url。
fn effective_provider_base_url(config_text: &str) -> Option<String> {
    let doc = parse_toml_document(config_text).ok()?;
    let provider_id = active_or_default_provider_id(&doc);
    if let Some(base_url) = doc
        .get("model_providers")
        .and_then(Item::as_table)
        .and_then(|providers| providers.get(&provider_id))
        .and_then(Item::as_table_like)
        .and_then(|provider| provider.get("base_url"))
        .and_then(Item::as_str)
    {
        return Some(base_url.to_string());
    }
    root_key_string(config_text, "base_url")
}

pub fn apply_deepseek_responses_compatibility(
    profile: &RelayProfile,
    config_text: &str,
) -> anyhow::Result<String> {
    if !uses_official_deepseek_responses_for_config(profile, config_text) {
        return Ok(config_text.to_string());
    }

    let mut doc = parse_toml_document(config_text)?;
    if doc.get("features").and_then(Item::as_table_like).is_none() {
        doc["features"] = toml_edit::table();
    }
    // DeepSeek Responses rejects Code Mode's custom `exec` tool. Unified Exec uses the
    // supported function tools `exec_command` and `write_stdin`, so preserve that setting.
    let features = doc
        .get_mut("features")
        .and_then(Item::as_table_like_mut)
        .expect("features table-like item was created above");
    features.insert("code_mode_only", toml_edit::value(false));
    if features
        .get("code_mode")
        .and_then(Item::as_table_like)
        .is_none()
    {
        features.insert("code_mode", toml_edit::table());
    }
    features
        .get_mut("code_mode")
        .and_then(Item::as_table_like_mut)
        .expect("code_mode table-like item was created above")
        .insert("enabled", toml_edit::value(false));
    Ok(normalize_optional_toml(doc))
}

fn uses_official_deepseek_responses_for_config(profile: &RelayProfile, config_text: &str) -> bool {
    if let Ok(doc) = parse_toml_document(config_text) {
        if let Some(provider_id) = active_provider_id(&doc) {
            if let Some(provider) = doc
                .get("model_providers")
                .and_then(Item::as_table)
                .and_then(|providers| providers.get(&provider_id))
                .and_then(Item::as_table_like)
            {
                let uses_responses = provider
                    .get("wire_api")
                    .and_then(Item::as_str)
                    .map(|wire_api| wire_api.trim().eq_ignore_ascii_case("responses"))
                    .unwrap_or(profile.protocol == RelayProtocol::Responses);
                if !uses_responses {
                    return false;
                }
                if let Some(base_url) = provider.get("base_url").and_then(Item::as_str) {
                    return deepseek_api_base_url(base_url);
                }
            }
        }

        if profile.protocol == RelayProtocol::Responses
            && let Some(base_url) = root_key_string(config_text, "base_url")
        {
            return deepseek_api_base_url(&base_url);
        }
    }

    uses_official_deepseek_responses(profile)
}

fn standard_responses_catalog_copy(
    home: &Path,
    source: &str,
    entries: &[crate::model_suffix::ModelCatalogEntry],
    fallback_window: Option<u64>,
    lite_supported: bool,
) -> anyhow::Result<Option<String>> {
    let source_path = {
        let path = Path::new(source);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            home.join(path)
        }
    };
    let Ok(contents) = std::fs::read_to_string(source_path) else {
        return Ok(None);
    };
    let Ok(mut catalog) = serde_json::from_str::<Value>(&contents) else {
        return Ok(None);
    };
    let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut) else {
        return Ok(None);
    };
    let mut changed = false;
    let configured_windows = entries
        .iter()
        .map(|entry| (entry.slug.clone(), entry.suffix_window.or(fallback_window)))
        .collect::<std::collections::BTreeMap<_, _>>();
    for model in models {
        // Lite 能力跟随上游：官方登录 + ChatGPT 后端保留原值，
        // 其余上游强制关闭（外部目录的 Lite 标记可能照抄官方目录，
        // 与实际上游能力无关，见 upstream_supports_responses_lite）。
        if !lite_supported
            && model.get("use_responses_lite").and_then(Value::as_bool) == Some(true)
        {
            model["use_responses_lite"] = Value::Bool(false);
            changed = true;
        }
        let Some(slug) = model.get("slug").and_then(Value::as_str) else {
            continue;
        };
        // 外部 catalog 的 slug 与本地行的写法/大小写可能不一致，走三级回退查表，
        // 否则配置好的窗口会在外部目录里整条失效、保留上游给的值。
        let Some(Some(window)) = crate::model_suffix::lookup_model_map(&configured_windows, slug)
        else {
            continue;
        };
        if model.get("context_window").and_then(Value::as_u64) != Some(*window) {
            model["context_window"] = json!(window);
            changed = true;
        }
        if model.get("max_context_window").and_then(Value::as_u64) != Some(*window) {
            model["max_context_window"] = json!(window);
            changed = true;
        }
    }
    let before_fill = catalog.clone();
    fill_required_catalog_fields(&mut catalog);
    changed |= catalog != before_fill;
    if !changed {
        return Ok(None);
    }
    Ok(Some(serde_json::to_string_pretty(&catalog)?))
}

fn live_external_model_catalog(home: &Path) -> Option<String> {
    let live_text = read_optional_text(&home.join("config.toml")).ok()?;
    let live = parse_toml_document(&live_text).ok()?;
    let path = live.get("model_catalog_json")?.as_str()?.trim();
    (!path.is_empty()
        && !is_codex_plus_managed_model_catalog(home, path)
        && !is_cc_switch_model_catalog(path)
        // 指向不存在的文件时会和显式指针一样让 codex 拒载整份配置（#2123）：
        // 这种「外部指针」没有任何可保留的价值，当作不存在，走正常的托管生成路径。
        && !model_catalog_pointer_file_missing(home, path))
    .then(|| path.to_string())
}

fn is_cc_switch_model_catalog(path: &str) -> bool {
    path.trim()
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case(CC_SWITCH_MODEL_CATALOG_FILENAME))
}

pub(crate) fn is_codex_plus_managed_model_catalog(home: &Path, path: &str) -> bool {
    let normalized = path.trim().replace('\\', "/");
    let relative = normalized.trim_start_matches("./");
    if relative.to_ascii_lowercase().starts_with("model-catalogs/") {
        return true;
    }
    let normalized_lower = normalized.to_ascii_lowercase();
    if normalized_lower.contains("/model-catalogs/")
        || normalized_lower.ends_with("/model-catalogs")
    {
        return true;
    }
    let managed_root = home
        .join("model-catalogs")
        .to_string_lossy()
        .replace('\\', "/");
    let managed_root = managed_root.trim_end_matches('/');
    normalized.eq_ignore_ascii_case(managed_root)
        || normalized
            .get(..managed_root.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(managed_root))
            && normalized
                .as_bytes()
                .get(managed_root.len())
                .is_some_and(|byte| *byte == b'/')
}

pub(crate) fn sanitize_catalog_filename(id: &str) -> String {
    id.chars()
        .map(|char| {
            if char.is_ascii_alphanumeric() || char == '-' || char == '_' {
                char
            } else {
                '-'
            }
        })
        .collect()
}

/// 这条 `model_catalog_json` 指针是否**在任何平台、任何机器上都打不开**。
///
/// codex 核心对读不到的 catalog 不是降级处理，而是直接拒绝加载**整份** config.toml
/// （`os error 3`），用户侧表现为"无法加载 config.toml，因此此对话串无法继续"，
/// 报错信息和真正的故障点毫无关系，极难自诊。所以这种指针绝不能落盘。
///
/// 这里认定**未展开的 shell 变量**这一种形态：codex 自己不做变量展开，所以
/// `%userprofile%\.codex\...` 在任何机器上都不存在，判定是确定的、不会误伤。
/// 「变量已展开但文件确实不存在」另由 `model_catalog_pointer_file_missing`
/// 判定（#2123）——两者后果相同，都是整份 config.toml 拒载。
fn model_catalog_pointer_has_unexpanded_variable(pointer: &str) -> bool {
    let pointer = pointer.trim();
    !pointer.is_empty() && (pointer.contains('%') || pointer.contains('$'))
}

/// 指针指向的 catalog 文件是否**确定不在磁盘上**（#2123）。
///
/// 与 `model_catalog_pointer_has_unexpanded_variable` 是同一族护栏：#2123 报的
/// 是两个形态，「变量没展开」和「变量展开了、但那个路径下什么都没有」。后者常见
/// 于用户换机器/换用户名后指针还写着上一个用户的绝对路径、用户自己清理过
/// `model-catalogs/`，或从别处抄来的配置。codex 遇到读不到的 catalog 直接拒载
/// **整份** config.toml，报错还落在完全无关的行上，所以这种指针同样不能落盘。
///
/// 只按「路径存在性」判定，不做任何猜测：绝对路径直接查；相对路径按 codex 的
/// 语义相对 `CODEX_HOME`（即 `home`）解析。含未展开变量的指针一律视为「无法
/// 判定」，交回上一条护栏处理，避免两次判定互相打架。
fn model_catalog_pointer_file_missing(home: &Path, pointer: &str) -> bool {
    let pointer = pointer.trim();
    if pointer.is_empty() || model_catalog_pointer_has_unexpanded_variable(pointer) {
        return false;
    }
    let path = Path::new(pointer);
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        home.join(path)
    };
    !resolved.is_file()
}

fn sync_context_limits_from_config(profile: &mut RelayProfile, config_text: &str) {
    if let Some(value) = root_positive_int_string(config_text, "model_context_window") {
        profile.context_window = value;
    }
    if let Some(value) = root_positive_int_string(config_text, "model_auto_compact_token_limit") {
        profile.auto_compact_limit = value;
    }
}

fn root_positive_int_string(config_text: &str, key: &str) -> Option<String> {
    if let Ok(doc) = parse_toml_document(config_text) {
        if let Some(value) = doc
            .get(key)
            .and_then(Item::as_value)
            .and_then(toml_edit::Value::as_integer)
            .filter(|value| *value > 0)
        {
            return Some(value.to_string());
        }
    }

    root_key_value(config_text, key)
        .and_then(|value| value.split('#').next())
        .map(str::trim)
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .map(|value| value.to_string())
}

fn toml_value_is_subset(target: &toml_edit::Value, source: &toml_edit::Value) -> bool {
    match (target, source) {
        (toml_edit::Value::String(target), toml_edit::Value::String(source)) => {
            target.value() == source.value()
        }
        (toml_edit::Value::Integer(target), toml_edit::Value::Integer(source)) => {
            target.value() == source.value()
        }
        (toml_edit::Value::Float(target), toml_edit::Value::Float(source)) => {
            target.value() == source.value()
        }
        (toml_edit::Value::Boolean(target), toml_edit::Value::Boolean(source)) => {
            target.value() == source.value()
        }
        (toml_edit::Value::Datetime(target), toml_edit::Value::Datetime(source)) => {
            target.value() == source.value()
        }
        (toml_edit::Value::Array(target), toml_edit::Value::Array(source)) => {
            toml_array_contains_subset(target, source)
        }
        (toml_edit::Value::InlineTable(target), toml_edit::Value::InlineTable(source)) => {
            source.iter().all(|(key, source_item)| {
                target
                    .get(key)
                    .is_some_and(|target_item| toml_value_is_subset(target_item, source_item))
            })
        }
        _ => false,
    }
}

fn toml_array_contains_subset(target: &toml_edit::Array, source: &toml_edit::Array) -> bool {
    let mut matched = vec![false; target.len()];
    let target_items: Vec<&toml_edit::Value> = target.iter().collect();

    source.iter().all(|source_item| {
        if let Some((index, _)) = target_items
            .iter()
            .enumerate()
            .find(|(index, target_item)| {
                !matched[*index] && toml_value_is_subset(target_item, source_item)
            })
        {
            matched[index] = true;
            true
        } else {
            false
        }
    })
}

fn toml_remove_array_items(target: &mut toml_edit::Array, source: &toml_edit::Array) {
    for source_item in source.iter() {
        let index = {
            let target_items: Vec<&toml_edit::Value> = target.iter().collect();
            target_items
                .iter()
                .enumerate()
                .find(|(_, target_item)| toml_value_is_subset(target_item, source_item))
                .map(|(index, _)| index)
        };

        if let Some(index) = index {
            target.remove(index);
        }
    }
}

const WORKTREE_PREFERENCES_KEY: &str = "worktree-repository-preferences";

/// 合并两边的 `[[desktop.worktree-repository-preferences]]`：同一仓库只留一条，以 live 为准，
/// 只在模板里出现的仓库保留。live 没有这个数组表时返回 None，沿用模板的。
fn merged_worktree_preferences(
    template_desktop: Option<&Item>,
    live_desktop: &Item,
) -> Option<toml_edit::ArrayOfTables> {
    let entries = |desktop: &Item| {
        desktop
            .get(WORKTREE_PREFERENCES_KEY)
            .and_then(Item::as_array_of_tables)
            .cloned()
    };
    let live = entries(live_desktop)?;
    let template = template_desktop.and_then(entries).unwrap_or_default();
    // 同一侧的多条先去掉完全相同的，再按仓库比较，避免丢掉同仓库下看不懂的新字段组合。
    let repository = |entry: &toml_edit::Table| {
        let mut value = toml_item_to_json(&Item::Table(entry.clone())).unwrap_or_default();
        if let Some(object) = value.as_object_mut() {
            object.remove("preference");
        }
        value.to_string()
    };
    let live_repositories: HashSet<String> = live.iter().map(repository).collect();
    let mut merged = toml_edit::ArrayOfTables::new();
    for entry in live.iter() {
        merged.push(entry.clone());
    }
    for entry in template.iter() {
        if !live_repositories.contains(&repository(entry)) {
            merged.push(entry.clone());
        }
    }
    dedupe_identical_tables(&mut merged);
    Some(merged)
}

/// 去掉内容完全相同的条目，保留首次出现的顺序。返回去掉的条数。
fn dedupe_identical_tables(tables: &mut toml_edit::ArrayOfTables) -> usize {
    let before = tables.len();
    let mut seen = HashSet::new();
    tables.retain(|entry| {
        toml_item_to_json(&Item::Table(entry.clone()))
            .is_none_or(|value| seen.insert(value.to_string()))
    });
    before - tables.len()
}

/// 旧版本已经写进供应商快照的重复工作树偏好（#4028）在读取设置时收拢，下次保存即写回。
/// 每次读设置都会经过这里，先按文本判断有没有重复块，没有就不解析 TOML。
pub(crate) fn collapse_duplicate_worktree_preferences(contents: &str) -> Option<String> {
    let header = format!("[[desktop.{WORKTREE_PREFERENCES_KEY}]]");
    if contents.matches(header.as_str()).nth(1).is_none() {
        return None;
    }
    let mut seen = HashSet::new();
    let duplicated = contents.split(header.as_str()).skip(1).any(|block| {
        let body = block
            .lines()
            .map(str::trim)
            .take_while(|line| !line.starts_with('['))
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>();
        !seen.insert(body)
    });
    if !duplicated {
        return None;
    }
    let mut doc = parse_toml_document(contents).ok()?;
    let tables = doc
        .get_mut("desktop")?
        .get_mut(WORKTREE_PREFERENCES_KEY)?
        .as_array_of_tables_mut()?;
    (dedupe_identical_tables(tables) > 0).then(|| doc.to_string())
}

fn merge_toml_item(target: &mut Item, source: &Item) {
    if let Some(source_table) = source.as_table_like() {
        if let Some(target_table) = target.as_table_like_mut() {
            merge_toml_table_like(target_table, source_table);
            return;
        }
    }
    // 数组表（[[table]]）重复出现时必须按条目追加，不能整棵替换：
    // 每个独立的 [[skills.config]] 块只含一个条目，逐块合并阶段整棵覆盖会把
    // N 条用户规则塌缩成最后出现的那 1 条（issue #3115：切换供应商后
    // config.toml 里 260 条 [[skills.config]] 只剩最后写的 1 条）。
    if let (Some(target_array), Some(source_array)) =
        (target.as_array_of_tables_mut(), source.as_array_of_tables())
    {
        for entry in source_array.iter() {
            target_array.push(entry.clone());
        }
        return;
    }
    *target = source.clone();
}

fn merge_toml_table_like(target: &mut dyn TableLike, source: &dyn TableLike) {
    for (key, source_item) in source.iter() {
        match target.get_mut(key) {
            Some(target_item) => merge_toml_item(target_item, source_item),
            None => {
                target.insert(key, source_item.clone());
            }
        }
    }
}

fn remove_toml_item(target: &mut Item, source: &Item) {
    if let Some(source_table) = source.as_table_like() {
        if let Some(target_table) = target.as_table_like_mut() {
            remove_toml_table_like(target_table, source_table);
            if target_table.is_empty() {
                *target = Item::None;
            }
            return;
        }
    }

    // 合并时数组表按条目追加（#3125），剥离也要按条目删掉同样的条目；
    // 否则回填后通用配置的 [[skills.config]] 留在供应商快照里，每切换一次就多一份。
    // 相同条目全部删掉：合并时会再补回一份，已经累积的重复也顺带清掉。
    if let (Some(target_array), Some(source_array)) =
        (target.as_array_of_tables_mut(), source.as_array_of_tables())
    {
        let source_entries: Vec<Value> = source_array
            .iter()
            .filter_map(|entry| toml_item_to_json(&Item::Table(entry.clone())))
            .collect();
        target_array.retain(|entry| {
            toml_item_to_json(&Item::Table(entry.clone()))
                .is_none_or(|entry| !source_entries.contains(&entry))
        });
        if target_array.is_empty() {
            *target = Item::None;
        }
        return;
    }

    if let Some(source_value) = source.as_value() {
        let mut remove_item = false;

        if let Some(target_value) = target.as_value_mut() {
            match (target_value, source_value) {
                (toml_edit::Value::Array(target_arr), toml_edit::Value::Array(source_arr)) => {
                    toml_remove_array_items(target_arr, source_arr);
                    remove_item = target_arr.is_empty();
                }
                (target_value, source_value)
                    if toml_value_is_subset(target_value, source_value) =>
                {
                    remove_item = true;
                }
                _ => {}
            }
        }

        if remove_item {
            *target = Item::None;
        }
    }
}

fn remove_toml_table_like(target: &mut dyn TableLike, source: &dyn TableLike) {
    let keys: Vec<String> = source.iter().map(|(key, _)| key.to_string()).collect();

    for key in keys {
        let mut remove_key = false;
        if let (Some(target_item), Some(source_item)) = (target.get_mut(&key), source.get(&key)) {
            remove_toml_item(target_item, source_item);
            remove_key = target_item.is_none()
                || target_item
                    .as_table_like()
                    .is_some_and(|table_like| table_like.is_empty());
        }

        if remove_key {
            target.remove(&key);
        }
    }
}

fn normalize_optional_toml(doc: DocumentMut) -> String {
    let contents = doc.to_string();
    if contents.trim().is_empty() {
        String::new()
    } else {
        ensure_trailing_newline(contents)
    }
}

fn list_context_entries_for_table(doc: &DocumentMut, table_name: &str) -> Vec<CodexContextEntry> {
    let Some(table) = doc.get(table_name).and_then(Item::as_table_like) else {
        return Vec::new();
    };
    table
        .iter()
        .filter_map(|(id, item)| {
            let table = item.as_table_like()?;
            let body = table_body_to_string(table);
            Some(CodexContextEntry {
                id: id.to_string(),
                kind: context_kind_name(table_name).to_string(),
                title: id.to_string(),
                summary: context_entry_summary(&body),
                toml_body: body,
                enabled: context_entry_enabled(table),
            })
        })
        .collect()
}

fn table_body_to_string(table: &dyn TableLike) -> String {
    let mut doc = DocumentMut::new();
    merge_toml_table_like(doc.as_table_mut(), table);
    normalize_optional_toml(doc)
}

fn context_table_name(kind: &str) -> anyhow::Result<&'static str> {
    match kind {
        "mcp" | "mcpServer" | "mcpServers" => Ok("mcp_servers"),
        "skill" | "skills" => Ok("skills"),
        "plugin" | "plugins" => Ok("plugins"),
        other => anyhow::bail!("未知上下文类型：{other}"),
    }
}

fn context_kind_name(table: &str) -> &'static str {
    match table {
        "mcp_servers" => "mcp",
        "skills" => "skill",
        "plugins" => "plugin",
        _ => "unknown",
    }
}

fn context_entry_summary(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or("")
        .chars()
        .take(96)
        .collect()
}

pub(crate) fn context_entry_enabled(table: &dyn TableLike) -> bool {
    if table
        .get("enabled")
        .and_then(|value| value.as_bool())
        .is_some_and(|enabled| !enabled)
    {
        return false;
    }
    if table
        .get("disabled")
        .and_then(|value| value.as_bool())
        .is_some_and(|disabled| disabled)
    {
        return false;
    }
    true
}

fn set_provider_id(doc: &mut DocumentMut, provider_id: &str) {
    doc["model_provider"] = toml_edit::value(provider_id);
}

fn restore_profile_provider_id_for_backfill(
    live_config: &str,
    template_config: &str,
) -> anyhow::Result<String> {
    let Some(template_provider_id) = provider_id_with_table_from_config(template_config)? else {
        return Ok(ensure_trailing_newline(live_config.to_string()));
    };
    if live_config.trim().is_empty() {
        return Ok(ensure_trailing_newline(live_config.to_string()));
    }

    let mut doc = parse_toml_document(live_config)?;
    let Some(live_provider_id) = active_provider_id(&doc) else {
        return Ok(ensure_trailing_newline(doc.to_string()));
    };
    if live_provider_id == template_provider_id {
        return Ok(ensure_trailing_newline(doc.to_string()));
    }
    if live_provider_id != RELAY_PROVIDER || template_provider_id == RELAY_PROVIDER {
        return Ok(ensure_trailing_newline(doc.to_string()));
    }
    if !provider_table_exists(&doc, &live_provider_id) {
        return Ok(ensure_trailing_newline(doc.to_string()));
    }

    rename_provider_table(&mut doc, &live_provider_id, &template_provider_id);
    rewrite_profile_provider_refs(&mut doc, &live_provider_id, &template_provider_id);
    set_provider_id(&mut doc, &template_provider_id);
    Ok(ensure_trailing_newline(doc.to_string()))
}

fn provider_id_with_table_from_config(config_text: &str) -> anyhow::Result<Option<String>> {
    if config_text.trim().is_empty() {
        return Ok(None);
    }
    let doc = parse_toml_document(config_text)?;
    let Some(provider_id) = active_provider_id(&doc) else {
        return Ok(None);
    };
    Ok(provider_table_exists(&doc, &provider_id).then_some(provider_id))
}

fn restore_profile_credentials_after_backfill(
    profile: &mut RelayProfile,
    template_auth: &str,
    template_api_key: &str,
    live_auth: &str,
) -> anyhow::Result<()> {
    if profile.relay_mode == crate::settings::RelayMode::PureApi {
        let provider_token = if profile.uses_no_auth() {
            crate::protocol_proxy::NO_AUTH_PROXY_BEARER_TOKEN
        } else {
            template_api_key
        };
        profile.config_contents =
            set_experimental_bearer_token_in_config(&profile.config_contents, provider_token)?;
        profile.auth_contents =
            set_openai_api_key_in_auth_contents(template_auth, template_api_key)?;
        profile.api_key = template_api_key.trim().to_string();
        return Ok(());
    }

    if profile.relay_mode == crate::settings::RelayMode::Official && profile.official_mix_api_key {
        profile.auth_contents = remove_openai_api_key_from_auth_contents(live_auth)?;
        profile.config_contents =
            set_experimental_bearer_token_in_config(&profile.config_contents, template_api_key)?;
        profile.api_key = template_api_key.trim().to_string();
        return Ok(());
    }

    // issue #2601：live auth.json 是 Codex 写的 API Key 登录态（如 `auth_mode = "apikey"`）
    // 时，吸收进纯官方快照会被存储校验判为「不支持的官方认证存档格式」，整次切换/保存
    // 失败。这类 live 认证不属于官方快照，保留原快照即可；可存储的格式维持原采纳语义。
    if official_auth_snapshot_is_storable(live_auth) {
        profile.auth_contents = live_auth.to_string();
    } else {
        profile.auth_contents = template_auth.to_string();
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "relay_backfill.official_auth.kept_snapshot",
            json!({
                "profileId": profile.id,
                "reason": "live auth.json 不是可存入官方快照的认证格式，保留原快照",
                "liveAuthMode": serde_json::from_str::<Value>(live_auth).ok().and_then(|value| {
                    value.get("auth_mode").and_then(Value::as_str).map(str::to_string)
                }),
            }),
        );
    }
    let Some(token) = experimental_bearer_token_from_config(&profile.config_contents)? else {
        return Ok(());
    };
    profile.api_key = token.clone();

    if !profile.auth_contents.trim().is_empty() {
        if codex_auth_api_key(&profile.auth_contents).is_none() {
            return Ok(());
        }
        profile.config_contents =
            remove_experimental_bearer_token_from_config(&profile.config_contents)?;
        return Ok(());
    }

    profile.config_contents =
        remove_experimental_bearer_token_from_config(&profile.config_contents)?;
    profile.auth_contents = set_openai_api_key_in_auth_contents(template_auth, &token)?;
    Ok(())
}

fn set_openai_api_key_in_auth_contents(
    auth_contents: &str,
    api_key: &str,
) -> anyhow::Result<String> {
    let mut auth = if auth_contents.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str::<Value>(auth_contents).with_context(|| "auth.json JSON 解析失败")?
    };
    if !auth.is_object() {
        auth = json!({});
    }
    if let Some(auth_object) = auth.as_object_mut() {
        if api_key.trim().is_empty() {
            auth_object.remove("OPENAI_API_KEY");
        } else {
            auth_object.insert(
                "OPENAI_API_KEY".to_string(),
                Value::String(api_key.trim().to_string()),
            );
        }
    } else {
        anyhow::bail!("auth.json 必须是 JSON 对象");
    }
    Ok(serde_json::to_string_pretty(&auth)?)
}

fn set_experimental_bearer_token_in_config(
    config_contents: &str,
    api_key: &str,
) -> anyhow::Result<String> {
    let mut doc = parse_toml_document(config_contents)?;
    let session_provider_id = active_provider_id(&doc);
    let provider_id = if session_provider_id.as_deref() == Some("openai") {
        RELAY_PROVIDER.to_string()
    } else {
        active_or_default_provider_id(&doc)
    };
    let provider = ensure_provider_table(&mut doc, &provider_id)?;
    if api_key.trim().is_empty() {
        provider.remove("experimental_bearer_token");
    } else {
        provider["experimental_bearer_token"] = toml_edit::value(api_key.trim());
    }
    Ok(move_model_providers_before_profiles(
        &ensure_trailing_newline(doc.to_string()),
    ))
}

fn sync_profile_mode_from_backfilled_live(profile: &mut RelayProfile) {
    if profile.uses_no_auth() || profile.relay_mode == RelayMode::Aggregate {
        return;
    }
    if profile.relay_mode == crate::settings::RelayMode::Official && !profile.official_mix_api_key {
        return;
    }

    if codex_auth_api_key(&profile.auth_contents)
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        profile.relay_mode = crate::settings::RelayMode::PureApi;
        profile.official_mix_api_key = false;
        return;
    }

    let has_provider_endpoint = provider_string_from_config(&profile.config_contents, "base_url")
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    if has_provider_endpoint || !profile.api_key.trim().is_empty() {
        profile.relay_mode = crate::settings::RelayMode::Official;
        profile.official_mix_api_key = true;
    }
}

/// 切到官方登录（含「官方 + API 混合」）供应商时要写进 live 的 auth.json。
///
/// 供应商里存的登录是上次回填时的快照。Codex 运行中会刷新登录并轮换 refresh token，所以同一个
/// 账号在 live 里的那份比快照新，旧快照里的 refresh token 已经作废。几个供应商各存着同一账号的
/// 旧快照时，照快照写回去，Codex 重开就要求重新登录（#3129）。
/// 因此：live 里是同一个账号就沿用 live（快照的 `last_refresh` 更晚时除外，那是用户刚换上的）；
/// live 是别的账号、没有登录或读不出来，照旧以快照为准。
fn official_profile_auth_for_switch(home: &Path, auth_contents: &str) -> anyhow::Result<String> {
    let live = read_optional_text(&home.join("auth.json"));
    if auth_contents.trim().is_empty() {
        return remove_openai_api_key_from_auth_contents(&live?);
    }
    if let Ok(live) = live {
        if crate::native_auth::same_account(&live, auth_contents)
            && !login_was_refreshed_later(auth_contents, &live)
        {
            return remove_openai_api_key_from_auth_contents(&live);
        }
        if let Some(mut snapshot) = parse_json_object(auth_contents)
            && let Some(current) = parse_json_object(&live)
        {
            let original = snapshot.len();
            crate::native_auth::preserve_custom_auth_fields(&mut snapshot, &current);
            if snapshot.len() != original {
                snapshot.remove("OPENAI_API_KEY");
                return Ok(format!("{}\n", serde_json::to_string_pretty(&snapshot)?));
            }
        }
    }
    remove_openai_api_key_from_auth_contents(auth_contents)
}

/// 统一按 RFC 3339 的实际时间比较，缺失、无法解析或相同时保留当前登录。
fn login_was_refreshed_later(login: &str, than: &str) -> bool {
    let last_refresh = |contents: &str| {
        let auth = serde_json::from_str::<Value>(contents).ok()?;
        let stamp = auth.get("last_refresh")?.as_str()?.trim();
        time::OffsetDateTime::parse(stamp, &time::format_description::well_known::Rfc3339).ok()
    };
    match (last_refresh(login), last_refresh(than)) {
        (Some(login), Some(than)) => login > than,
        _ => false,
    }
}

/// 生成写入 live 的 auth.json 内容：把本地代理的 bearer token 放进 `OPENAI_API_KEY`，
/// 同时保留已有凭据（官方 OAuth `tokens` 等）。聚合切换与代理注入共用（issue #1604）。
///
/// 来源优先级：**live 优先**，profile 快照只在 live 为空或损坏时回退——Codex 运行中可能
/// 刚刷新过 OAuth token，用旧快照回退会静默覆盖更新的凭据。
/// 因此：1) 不清掉 live 里已有的其它凭据；2) 输出永远是合法 JSON 对象，绝不写空文件
/// （Codex 解析空文件会报 EOF 并退回登录页）；3) live 与快照都不可用时直接报错中止，
/// 不静默覆盖用户凭据。
/// 要同步进 Codex 的登录快照。
///
/// `None`：这次不碰 Token 段（开关关着、不是聚合 —— 与历史行为完全一致）。
/// `Some(contents)`：默认成员的 auth.json 快照（可能为空串，表示成员没有可用登录凭据，
/// 此时要把 live 里残留的 ChatGPT 登录态清掉——否则用户关掉开关、或把默认成员换成
/// API 供应商之后，Codex 里还挂着一个已经不参与聚合的账号）。
pub(crate) type SyncedChatgptTokens = Option<String>;

fn auth_contents_with_proxy_key(
    home: &Path,
    auth_contents: &str,
    bearer_token: &str,
    // synced_login：默认成员的登录快照；`Some("")` 表示"要同步但没有凭据"，
    // 由调用方清理残留（本函数只负责代理 Key，登录态合并见
    // `official_login::auth_contents_with_member_login`）。
    synced_login: Option<&str>,
) -> anyhow::Result<String> {
    let auth_path = home.join("auth.json");
    let live = read_optional_text(&auth_path)?;
    let _ = synced_login;
    if let Some(merged) = merge_proxy_key_into_auth_json(&live, bearer_token) {
        return Ok(merged);
    }
    // live 为空或损坏时才退回已验证的 profile 快照。
    if let Some(merged) = merge_proxy_key_into_auth_json(auth_contents, bearer_token) {
        return Ok(merged);
    }
    if !live.trim().is_empty() {
        anyhow::bail!(
            "{} 不是有效 JSON 对象，已停止切换以避免覆盖当前登录凭据",
            auth_path.display()
        );
    }
    if !auth_contents.trim().is_empty() {
        anyhow::bail!(
            "供应商快照里的 auth.json 不是有效 JSON 对象，已停止切换以避免写入损坏内容"
        );
    }
    // 两边都没有凭据：生成只含代理 token 的合法 JSON，绝不产出空文件。
    Ok(format!(
        "{}\n",
        serde_json::to_string_pretty(&json!({ "OPENAI_API_KEY": bearer_token }))?
    ))
}

/// 纯 API 模式写 auth.json 前的合并（issue #2173）。
///
/// Aggregate / Official 两条分支都会先经 `auth_contents_with_proxy_key` 读 live
/// auth.json 再合并，只有 PureApi 过去是直接写 profile 快照。那把 live 里的
/// `tokens` / `auth_mode` 整体覆盖掉，而 `tokens` 正是「OpenAI 会话身份」
/// （`auth_contents_looks_like_chatgpt_auth` 依赖它）让 CUA 浏览器插件可用的前提，
/// 于是纯 API 供应商每切换一次就可能静默弄坏插件，且不报任何配置错误。
///
/// 策略：以 profile 快照为基底（它承载本供应商需要的 `OPENAI_API_KEY` 等字段），
/// 但把 live 里已有的登录态键原样保留——本 profile 没声明的键也一并继承，
/// 使写入结果与 Aggregate / Official 的行为对齐。
fn pure_api_auth_contents_with_live_login(
    home: &Path,
    profile: &RelayProfile,
) -> anyhow::Result<String> {
    let auth_contents = profile.auth_contents.as_str();
    let live = read_optional_text(&home.join("auth.json"))?;
    let mut snapshot = if auth_contents.trim().is_empty() {
        serde_json::Map::new()
    } else {
        parse_json_object(auth_contents)
            .context("供应商快照里的 auth.json 不是有效 JSON 对象，已停止切换以避免写入损坏内容")?
    };
    let Some(live_object) = parse_json_object(&live) else {
        return Ok(auth_contents.to_string());
    };

    let original = snapshot.len();
    crate::native_auth::preserve_custom_auth_fields(&mut snapshot, &live_object);
    // 普通纯 API 只保留用户自定义字段，openai 会话身份还要带上实时 ChatGPT 登录。
    if relay_session_provider_from_config(&profile.config_contents) != RelaySessionProvider::Openai {
        if snapshot.len() == original {
            return Ok(auth_contents.to_string());
        }
        return Ok(format!("{}\n", serde_json::to_string_pretty(&snapshot)?));
    }

    const LOGIN_STATE_KEYS: [&str; 3] = ["tokens", "auth_mode", "last_refresh"];
    for key in LOGIN_STATE_KEYS {
        if let Some(value) = live_object.get(key) {
            if !value.is_null() {
                snapshot.insert(key.to_string(), value.clone());
            }
        }
    }

    // 保留真实 ChatGPT 登录态的同时并入 OPENAI_API_KEY 时，归一化 auth_mode="chatgpt" 与 last_refresh，
    // 防止旧快照缺字段或残留 auth_mode="apikey" 被 Codex 判为 API Key 模式（#3852）。
    if crate::official_login::official_login_from_auth_contents(&live).is_some() {
        crate::official_login::ensure_chatgpt_auth_metadata(&mut snapshot);
    }

    Ok(format!(
        "{}\n",
        serde_json::to_string_pretty(&Value::Object(snapshot))?
    ))
}

/// 解析成 JSON 对象；来源为空、非 JSON 或不是对象时返回 None。
fn parse_json_object(source: &str) -> Option<serde_json::Map<String, Value>> {
    if source.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(source)
        .ok()?
        .as_object()
        .cloned()
}

/// 把代理 token 合进一份 auth.json 文本；来源为空或不是 JSON 对象时返回 None，
/// 由调用方决定是报错还是换一份来源。
fn merge_proxy_key_into_auth_json(source: &str, bearer_token: &str) -> Option<String> {
    if source.trim().is_empty() {
        return None;
    }
    let mut value = serde_json::from_str::<Value>(source).ok()?;
    let object = value.as_object_mut()?;
    object.insert(
        "OPENAI_API_KEY".to_string(),
        Value::String(bearer_token.to_string()),
    );
    serde_json::to_string_pretty(&value)
        .ok()
        .map(|text| format!("{text}\n"))
}

/// 当前 live 配置里实际生效的 API 凭据：`auth.json` 的 `OPENAI_API_KEY` 与
/// 当前 provider 的 `experimental_bearer_token`。读不到或解析失败时返回空列表。
pub fn active_api_credentials_in_home(home: &Path) -> Vec<String> {
    let mut credentials = Vec::new();
    if let Ok(auth) = read_optional_text(&home.join("auth.json"))
        && let Some(key) = codex_auth_api_key(&auth)
    {
        credentials.push(key);
    }
    if let Ok(config) = read_optional_text(&home.join("config.toml"))
        && let Ok(Some(token)) = experimental_bearer_token_from_config(&config)
    {
        let token = token.trim().to_string();
        if !token.is_empty() && !credentials.contains(&token) {
            credentials.push(token);
        }
    }
    credentials
}

fn codex_auth_api_key(auth_contents: &str) -> Option<String> {
    let auth: Value = serde_json::from_str(auth_contents).ok()?;
    auth.get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(ToString::to_string)
}

/// 模型名只接受合理的单行 slug。issue #1097 问题 2：live config 里的
/// `model =` 可能被污染成整段转义后的供应商配置，写侧转义、读侧
/// （`root_key_string` 不反转义）逐轮叠加导致 settings.json 膨胀到几十 MB、
/// 管理工具白屏。这里统一拒绝换行/控制字符/反斜杠、超长值以及明显混入
/// 供应商配置关键字的值，视为「未声明」。
const MAX_MODEL_NAME_LEN: usize = 256;
const MODEL_NAME_FORBIDDEN_KEYWORDS: [&str; 6] = [
    "model_provider",
    "model_providers",
    "base_url",
    "wire_api",
    "requires_openai_auth",
    "model_catalog_json",
];

pub(crate) fn sanitize_relay_model_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_MODEL_NAME_LEN
        || trimmed.contains(['\\', '\r', '\n'])
        || trimmed.chars().any(char::is_control)
        || MODEL_NAME_FORBIDDEN_KEYWORDS
            .iter()
            .any(|keyword| trimmed.contains(keyword))
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// 解析 profile 實際使用的模型：優先取 config.toml 裡的 `model =`，
/// 否則退回 profile.model 欄位。供應商測試用它做回退，避免串到別家供應商的模型名。
/// 两侧来源都过 `sanitize_relay_model_name`：被污染的值视为未声明（issue #1097）。
pub fn relay_profile_model(profile: &RelayProfile) -> String {
    root_key_string(&profile.config_contents, "model")
        .and_then(|value| sanitize_relay_model_name(&value))
        .or_else(|| sanitize_relay_model_name(&profile.model))
        .unwrap_or_default()
}

/// 改 profile 的默认模型：`model` 字段和配置快照里的根键 `model =` 一起改。
/// [`relay_profile_model`] 优先读快照，只改字段的话，读盘规范化时会把旧模型改回来、
/// 再并回模型列表。model 字段不落盘，原快照为空时也要创建根键。传入空值则去掉根键。
pub fn set_relay_profile_model(profile: &mut RelayProfile, model: &str) -> anyhow::Result<()> {
    let (slug, _) = crate::model_suffix::parse_model_suffix(model.trim());
    let slug = slug.trim().to_string();
    let mut doc = parse_toml_document(&profile.config_contents)?;
    if slug.is_empty() {
        doc.as_table_mut().remove("model");
    } else {
        doc["model"] = toml_edit::value(slug.as_str());
    }
    profile.model = slug;
    profile.config_contents = normalize_optional_toml(doc);
    Ok(())
}

/// 「测试供应商」与 Provider Doctor 使用的模型：供应商配置的默认模型 → 模型列表第一项 → 内置兜底。
/// 不再读取单独的测试模型设置，避免测的模型和实际使用的模型不一致。
pub fn relay_profile_test_model(profile: &RelayProfile) -> String {
    let model = relay_profile_model(profile);
    if !model.is_empty() {
        return model;
    }
    profile
        .model_list
        .lines()
        .map(|line| line.split('[').next().unwrap_or_default())
        .find_map(sanitize_relay_model_name)
        .unwrap_or_else(crate::settings::default_relay_test_model)
}

// 旧网关快照只有在直连地址和凭据都能确认时才可恢复。代理开关和自动补出的
// api_keys 都不能作为凭据归属的证据，网关签发的本地令牌也不能发给上游。
fn unverified_gateway_snapshot(profile: &RelayProfile, endpoint: &str) -> bool {
    if profile.id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
        || profile.relay_mode == RelayMode::Aggregate
        || (profile.relay_mode == RelayMode::Official && !profile.official_mix_api_key)
        || !is_managed_codex_gateway_url(endpoint)
    {
        return false;
    }
    let key = relay_profile_api_key(profile);
    let trusted_key = profile.uses_no_auth()
        || (!key.is_empty()
            && !key.starts_with(crate::gateway::store::CLIENT_TOKEN_PREFIX)
            && (profile.selected_api_key().is_some() || key == profile.api_key.trim()));
    // 保存再加载后 base_url 和 api_key 会留空，只剩 upstreamBaseUrl 和 apiKeys。
    let upstream = if profile.upstream_base_url.trim().is_empty() {
        &profile.base_url
    } else {
        &profile.upstream_base_url
    };
    !trusted_key
        || !valid_relay_endpoint(upstream)
        || is_managed_relay_transport(profile, upstream)
        || (!profile.base_url.trim().is_empty()
            && normalize_relay_endpoint(upstream) != normalize_relay_endpoint(&profile.base_url))
}

pub(crate) fn validate_gateway_snapshot(profile: &RelayProfile) -> anyhow::Result<()> {
    // 请求热路径不重复解析普通供应商快照；有 TOML 转义时仍按解析后的地址检查。
    if !profile.config_contents.contains("/gw/codex/v1") && !profile.config_contents.contains('\\') {
        return Ok(());
    }
    if provider_string_from_config(&profile.config_contents, "base_url")
        .is_some_and(|endpoint| unverified_gateway_snapshot(profile, &endpoint))
    {
        anyhow::bail!("旧网关快照的上游地址或凭据归属不明，请重新保存直连供应商的 URL 与 API Key。");
    }
    Ok(())
}

pub fn relay_profile_base_url(profile: &RelayProfile) -> String {
    if profile.relay_mode == crate::settings::RelayMode::Aggregate {
        return crate::protocol_proxy::local_responses_proxy_base_url(
            crate::protocol_proxy::protocol_proxy_port(),
        );
    }
    let provider_base_url = provider_string_from_config(&profile.config_contents, "base_url")
        .unwrap_or_default();
    if unverified_gateway_snapshot(profile, &provider_base_url) {
        return provider_base_url;
    }
    let has_managed_proxy_config = is_managed_relay_transport(profile, &provider_base_url)
        || saved_proxy_endpoint_has_real_upstream(profile, &provider_base_url);
    if profile.requires_local_forwarding() || has_managed_proxy_config {
        if !profile.upstream_base_url.trim().is_empty() {
            return profile.upstream_base_url.trim().to_string();
        }
        if !profile.base_url.trim().is_empty()
            && !crate::protocol_proxy::is_managed_protocol_proxy_base_url(&profile.base_url)
        {
            return profile.base_url.trim().to_string();
        }
    }
    if profile.requires_protocol_proxy_conversion() {
        if !profile.upstream_base_url.trim().is_empty() {
            return profile.upstream_base_url.trim().to_string();
        }
        if let Some(value) = root_key_string(&profile.config_contents, CHAT_UPSTREAM_BASE_URL_KEY)
            .filter(|value| !value.trim().is_empty())
        {
            return value;
        }
        if !profile.base_url.trim().is_empty() {
            return profile.base_url.trim().to_string();
        }
    }
    if profile.requires_protocol_proxy_conversion()
        && provider_base_url
            == crate::protocol_proxy::local_responses_proxy_base_url(
                crate::protocol_proxy::protocol_proxy_port(),
            )
    {
        String::new()
    } else if !provider_base_url.is_empty() {
        provider_base_url
    } else {
        profile.base_url.trim().to_string()
    }
}

pub fn relay_profile_api_key(profile: &RelayProfile) -> String {
    // no-auth快照里的codex-plus-no-auth仅供本地客户端访问代理，不是上游凭据。
    if profile.uses_no_auth() {
        return String::new();
    }
    if profile.relay_mode == crate::settings::RelayMode::Aggregate {
        return "codex-plus-aggregate".to_string();
    }
    if let Some(selected) = profile.selected_api_key() {
        return selected.api_key.trim().to_string();
    }
    if profile.relay_mode == crate::settings::RelayMode::Official {
        return experimental_bearer_token_from_config(&profile.config_contents)
            .ok()
            .flatten()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| profile.api_key.trim().to_string());
    }
    codex_auth_api_key(&profile.auth_contents)
        .or_else(|| {
            experimental_bearer_token_from_config(&profile.config_contents)
                .ok()
                .flatten()
        })
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| profile.api_key.trim().to_string())
}

/// 测试请求实际用的 Key 怎么称呼：(多个 Key 时的名称, 末 4 位)。
///
/// 只露名称和末 4 位（与上游报错里的 `****xxxx` 对得上），不泄露整串 Key；
/// 不用 Key 的供应商（免 Key、聚合、官方登录）和太短的 Key（露末 4 位等于露了大半）返回 None。
/// 直连模式的「测试」与网关共享供应商的「测试」共用。
pub fn relay_test_key_identity(profile: &RelayProfile) -> Option<(Option<String>, String)> {
    if profile.uses_no_auth()
        || profile.relay_mode == RelayMode::Aggregate
        || crate::official_login::is_official_login_profile(profile)
    {
        return None;
    }
    let api_key = relay_profile_api_key(profile);
    let chars: Vec<char> = api_key.trim().chars().collect();
    if chars.len() < 12 {
        return None;
    }
    let tail: String = chars[chars.len() - 4..].iter().collect();
    let name = profile
        .selected_api_key()
        .filter(|selected| profile.api_keys.len() > 1 && !selected.name.trim().is_empty())
        .map(|selected| selected.name.trim().to_string());
    Some((name, tail))
}

/// 供应商测试被上游以 401 / 403 拒绝时，附在结果里的「本次实际用了哪个 Key」（#2754）。
///
/// 测试、切换与多开实例都取 [`relay_profile_api_key`]，即 API Keys 列表里打勾的当前 Key；
/// 「添加 Key」不会自动切换，用户在新行里填了新 Key 却没勾选时，请求一直带着旧 Key，
/// 上游只回「Key 无效」，用户看不出是哪个 Key。这里只露名称和末 4 位，
/// 与 DeepSeek 等上游报错里的 `****xxxx` 对得上，方便比对，不泄露整串 Key。
pub fn relay_test_auth_failure_hint(profile: &RelayProfile, http_status: u16) -> Option<String> {
    if !matches!(http_status, 401 | 403) {
        return None;
    }
    let (name, tail) = relay_test_key_identity(profile)?;
    let key_label = match name {
        Some(name) => format!("「{name}」（末 4 位 {tail}）"),
        None => format!("末 4 位 {tail}"),
    };
    let mut hint = format!("本次测试用的是当前 Key：{key_label}。");
    if profile.api_keys.len() > 1 {
        hint.push_str(
            "该供应商存了多个 Key，「添加 Key」不会自动切换；如果新 Key 填在了别的行，请在编辑页点它左侧的勾设为当前 Key 并保存。",
        );
    } else {
        hint.push_str("如与供应商后台的 Key 对不上，请编辑该供应商重新填写并保存。");
    }
    Some(hint)
}

/// 写进 `[model_providers.<id>].name` 的供应商显示名（issue #192）。
///
/// 去掉首尾空白，换行等控制字符折成空格；为空、或会被 codex 当成官方 OpenAI
/// （大小写 / 空白变体都算，issue #2217）时返回 None，由调用方退回原来的值。
/// 引号、反斜杠等 TOML 转义交给 toml_edit 处理。
pub(crate) fn codex_provider_display_name(profile: &RelayProfile) -> Option<String> {
    let name: String = profile
        .name
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let name = name.trim();
    let compact: String = name.chars().filter(|ch| !ch.is_whitespace()).collect();
    (!name.is_empty() && !compact.eq_ignore_ascii_case("OpenAI")).then(|| name.to_string())
}

/// provider name 是否还是 Codex++ 自动填的值（空、provider id、旧版内置 id），
/// 只有这种情况才会被显示名接管；用户手写的标签不动。
fn provider_name_is_generated(name: &str, provider_id: &str) -> bool {
    let name = name.trim();
    name.is_empty()
        || name == provider_id
        || name == RELAY_PROVIDER
        || LEGACY_RELAY_PROVIDERS.contains(&name)
}

/// 回填 live config 时，把 Codex++ 自己写进去的显示名换回快照里的原值，
/// 免得显示名被固化成「用户手写的 name」，之后改名就不再同步（issue #192）。
fn restore_profile_provider_name_for_backfill(
    config: &str,
    template_config: &str,
    profile: &RelayProfile,
) -> anyhow::Result<String> {
    let Some(display_name) = codex_provider_display_name(profile) else {
        return Ok(config.to_string());
    };
    if config.trim().is_empty() {
        return Ok(config.to_string());
    }
    let mut doc = parse_toml_document(config)?;
    let transport_provider_id = if active_session_provider_id(&doc) == "openai" {
        RELAY_PROVIDER.to_string()
    } else {
        active_or_default_provider_id(&doc)
    };
    let live_name_is_display_name = doc
        .get("model_providers")
        .and_then(|providers| providers.get(&transport_provider_id))
        .and_then(|provider| provider.get("name"))
        .and_then(Item::as_str)
        .is_some_and(|name| name.trim() == display_name);
    if !live_name_is_display_name {
        return Ok(config.to_string());
    }
    let template_name = parse_toml_document(template_config)
        .ok()
        .and_then(|template| {
            template
                .get("model_providers")?
                .get(&transport_provider_id)?
                .get("name")?
                .as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty() && *name != display_name)
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| transport_provider_id.clone());
    if let Some(provider) = doc
        .get_mut("model_providers")
        .and_then(|providers| providers.get_mut(&transport_provider_id))
        .and_then(Item::as_table_like_mut)
    {
        provider.insert("name", toml_edit::value(template_name));
    }
    Ok(doc.to_string())
}

/// Codex 只在 provider 满足「`requires_openai_auth = false` 且 `http_headers` 里有非空
/// `x-openai-actor-authorization`」时，才给非 ChatGPT 登录的会话注册原生 `image_gen`
/// （openai/codex `ModelProviderInfo::uses_openai_actor_authorization`，#1433）。
/// 这个头只是占位：provider 此时走本地代理，代理不向上游透传它。
pub const PURE_API_IMAGE_GENERATION_HEADER: &str = "x-openai-actor-authorization";
pub const PURE_API_IMAGE_GENERATION_HEADER_VALUE: &str = "codex-plus-pure-api-image-generation";

fn apply_pure_api_image_generation_header(provider: &mut Table, enabled: bool) {
    if enabled {
        provider["requires_openai_auth"] = toml_edit::value(false);
        if !provider
            .get("http_headers")
            .is_some_and(Item::is_table_like)
        {
            provider.insert(
                "http_headers",
                toml_edit::value(toml_edit::InlineTable::new()),
            );
        }
        provider["http_headers"][PURE_API_IMAGE_GENERATION_HEADER] =
            toml_edit::value(PURE_API_IMAGE_GENERATION_HEADER_VALUE);
        return;
    }
    // 关闭时只摘掉本工具写的占位头，用户自己配的同名头原样保留。
    let Some(headers) = provider
        .get_mut("http_headers")
        .and_then(Item::as_table_like_mut)
    else {
        return;
    };
    if headers
        .get(PURE_API_IMAGE_GENERATION_HEADER)
        .and_then(Item::as_str)
        == Some(PURE_API_IMAGE_GENERATION_HEADER_VALUE)
    {
        headers.remove(PURE_API_IMAGE_GENERATION_HEADER);
        if headers.is_empty() {
            provider.remove("http_headers");
        }
    }
}

pub(crate) fn complete_relay_profile_config_with_proxy_port_and_settings(
    profile: &RelayProfile,
    proxy_port: u16,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<String> {
    validate_gateway_snapshot(profile)?;
    let mut doc = parse_toml_document(&profile.config_contents)?;
    let loaded_settings;
    let effective_settings = if profile.relay_mode == RelayMode::Aggregate {
        match settings {
            Some(settings) => Some(settings),
            None => {
                loaded_settings = SettingsStore::default().load().ok();
                loaded_settings.as_ref()
            }
        }
    } else {
        settings
    };
    let session_provider_id = if profile.relay_mode == RelayMode::Aggregate {
        effective_settings
            .and_then(|settings| {
                settings
                    .active_aggregate_relay_profile()
                    .filter(|aggregate| aggregate.model_aggregation_enabled)
            })
            .map(|aggregate| aggregate.session_provider.as_str().to_string())
            .unwrap_or_else(|| active_session_provider_id(&doc))
    } else {
        active_session_provider_id(&doc)
    };
    let uses_openai_provider = session_provider_id == "openai";
    if uses_openai_provider && profile.protocol != RelayProtocol::Responses {
        anyhow::bail!("OpenAI 会话身份仅支持 Responses API");
    }
    // 切回直连时，旧快照的网关地址不能继续覆盖真实供应商（#3220）。
    // 保留用户同路径的其它端口以及网关自身的配置。
    if profile.id != crate::gateway::apply::CODEX_GATEWAY_RELAY_ID {
        for key in [OPENAI_BASE_URL_KEY, "chatgpt_base_url"] {
            if doc.get(key).and_then(Item::as_str).is_some_and(is_managed_codex_gateway_url) {
                doc.remove(key);
            }
        }
    }
    update_remote_control_openai_base_url_with_known(
        &mut doc,
        uses_openai_provider
            || (profile.relay_mode == crate::settings::RelayMode::Official
                && profile.official_mix_api_key),
        managed_openai_base_url(),
        &managed_proxy_base_urls_for_profile(profile),
    );
    // `openai` is the Remote session identity, while the actual relay
    // transport remains in `model_providers.custom`.
    let provider_id = active_or_default_provider_id(&doc);
    let transport_provider_id = if uses_openai_provider {
        RELAY_PROVIDER.to_string()
    } else {
        provider_id.clone()
    };
    set_provider_id(
        &mut doc,
        if uses_openai_provider {
            "openai"
        } else {
            &provider_id
        },
    );

    let mut model = relay_profile_model(profile);
    // 若用户未填写默认模型，但 model_list 有内容，则取第一条作为默认 model，
    // 避免 codex 启动时回退到历史会话中带后缀的模型名。
    if model.trim().is_empty() && !profile.model_list.trim().is_empty() {
        if let Some(first) = profile
            .model_list
            .split(['\r', '\n', ','])
            .map(str::trim)
            .find(|value| !value.is_empty())
            .and_then(sanitize_relay_model_name)
        {
            model = crate::model_suffix::parse_model_suffix(&first).0;
        }
    }
    // 若用户把后缀语法（如 deepseek-v4-flash[1M]）写在 model 字段，
    // 写入 config.toml 前需剥离后缀；codex 本身不理解后缀，只会按原串匹配 catalog slug。
    let (model, _) = crate::model_suffix::parse_model_suffix(&model);
    if !model.trim().is_empty() {
        doc["model"] = toml_edit::value(model.trim());
    } else {
        // config_contents 里被污染的 `model =`（issue #1097 问题 2）必须剥掉，
        // 否则 normalize 重写快照时脏值会原样保留、逐轮转义放大。
        doc.as_table_mut().remove("model");
    }

    let base_url = relay_profile_base_url(profile);
    let api_key = relay_profile_api_key(profile);
    doc.as_table_mut().remove(CHAT_UPSTREAM_BASE_URL_KEY);
    retain_only_provider_table(&mut doc, &transport_provider_id);
    for legacy_provider in LEGACY_RELAY_PROVIDERS {
        if transport_provider_id != *legacy_provider {
            remove_provider_table(&mut doc, legacy_provider);
        }
    }
    let provider = ensure_provider_table(&mut doc, &transport_provider_id)?;
    let current_name = provider
        .get("name")
        .and_then(Item::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    // codex 用 `name == "OpenAI"` 的严格匹配判定 provider 是否走 v2 远程压缩
    // （RemoteCompactionSupport::V2，见 openai/codex issue #42313），第三方中转
    // 顶着这个名字会被要求返回 `compaction` 输出项而稳定报错（issue #2217）。
    // 只有真正的 OpenAI 会话身份（官方 OAuth / 混合模式）可以保留该名称，
    // 其余情况一律改写，让 codex 回退到本地压缩。
    let name_must_leave_openai =
        !uses_openai_provider && current_name.eq_ignore_ascii_case("OpenAI");
    // name 仍是 Codex++ 自动生成的值时，换成供应商列表里的显示名（issue #192）；
    // 用户手写过的标签（issue #1886 / #2682）原样保留。
    let display_name = codex_provider_display_name(profile).filter(|_| {
        name_must_leave_openai || provider_name_is_generated(&current_name, &transport_provider_id)
    });
    if let Some(display_name) = display_name {
        provider["name"] = toml_edit::value(display_name);
    } else if current_name.is_empty() || name_must_leave_openai {
        provider["name"] = toml_edit::value(transport_provider_id.as_str());
    }
    // Codex 26.901 起不再支持 `wire_api = "chat"`（见 openai/codex discussion #7782），
    // 一旦出现会导致整份 config.toml 被判为无效并回退内置默认模型。
    // Chat Completions 上游由本地协议代理（protocol_proxy）负责 responses→chat 转换，
    // 因此对 Codex 暴露的 wire_api 必须恒为 "responses"。
    provider["wire_api"] = toml_edit::value("responses");
    if profile.relay_mode != crate::settings::RelayMode::PureApi
        && provider
            .get("requires_openai_auth")
            .and_then(Item::as_bool)
            .is_none()
    {
        provider["requires_openai_auth"] = toml_edit::value(true);
    }
    if profile.relay_mode == crate::settings::RelayMode::Aggregate {
        // 聚合默认是纯 API 形态。打开「同步默认成员登录」且该成员有可用的 ChatGPT 凭据时，
        // 改成与「官方 + API」混合模式一致的形态：requires_openai_auth = true 让 Codex
        // 读取并显示 auth.json 里的账号登录态，请求仍由 experimental_bearer_token
        // （代理 Key）发往本地聚合代理。为 false 时 Codex 根本不看登录态，界面只显示 provider 名。
        provider["requires_openai_auth"] = toml_edit::value(
            aggregate_syncs_member_login_with_settings(profile, effective_settings),
        );
    }
    let provider_base_url = if profile.requires_local_forwarding() {
        crate::protocol_proxy::local_responses_proxy_base_url(proxy_port)
    } else {
        codex_base_url_for_protocol(base_url.trim(), profile.protocol, proxy_port)
    };
    if !provider_base_url.trim().is_empty() {
        provider["base_url"] = toml_edit::value(provider_base_url.trim());
    }
    if profile.uses_no_auth() {
        provider["experimental_bearer_token"] =
            toml_edit::value(crate::protocol_proxy::NO_AUTH_PROXY_BEARER_TOKEN);
    } else if !api_key.trim().is_empty() {
        // Codex 0.149 起不再为 requires_openai_auth=false 的 provider 借用
        // auth.json 凭据。纯 API 也必须显式携带供应商 Key，不能改成依赖官方登录。
        provider["experimental_bearer_token"] = toml_edit::value(api_key.trim());
    }
    apply_pure_api_image_generation_header(provider, profile.enables_pure_api_image_generation());

    sync_managed_session_provider(&mut doc, profile.relay_mode == RelayMode::Aggregate);

    Ok(move_model_providers_before_profiles(
        &ensure_trailing_newline(doc.to_string()),
    ))
}

pub fn normalize_relay_profile_for_storage(profile: &mut RelayProfile) -> anyhow::Result<()> {
    normalize_relay_profile_for_storage_with_settings(profile, None)
}

pub fn normalize_relay_profile_for_storage_with_settings(
    profile: &mut RelayProfile,
    settings: Option<&BackendSettings>,
) -> anyhow::Result<()> {
    // 必须在把旧 auth / TOML 中的 Key 迁入 api_keys 之前校验。
    validate_gateway_snapshot(profile)?;
    if profile.relay_mode == crate::settings::RelayMode::Official
        && !profile.official_mix_api_key
        && !profile.auth_contents.trim().is_empty()
        && !auth_contents_looks_like_chatgpt_auth(&profile.auth_contents)
    {
        // 保留合法的显式退出/旧 API-only 快照清理语义，其余未知格式不能静默删除。
        let value: Value = serde_json::from_str(&profile.auth_contents)
            .context("认证存档不是有效 JSON，原内容未修改")?;
        let object = value.as_object().ok_or_else(|| anyhow::anyhow!("认证存档必须是 JSON 对象，原内容未修改"))?;
        if object.keys().any(|key| key != "OPENAI_API_KEY") {
            anyhow::bail!("不支持的官方认证存档格式，原内容未修改；请使用受支持的登录流程");
        }
    }
    if profile.api_keys.is_empty()
        && !profile.uses_no_auth()
        && (profile.relay_mode != crate::settings::RelayMode::Official || profile.official_mix_api_key)
    {
        let key = relay_profile_api_key(profile);
        if !key.is_empty() {
            profile.api_keys.push(crate::settings::RelayApiKey {
                id: "default".into(), name: "默认".into(), api_key: key,
            });
        }
    }
    let mut seen_api_key_ids = HashSet::new();
    profile.api_keys = profile
        .api_keys
        .drain(..)
        .filter_map(|mut entry| {
            entry.id = entry.id.trim().to_string();
            entry.name = entry.name.trim().to_string();
            if entry.id.is_empty() || !seen_api_key_ids.insert(entry.id.clone()) {
                return None;
            }
            if entry.name.is_empty() {
                entry.name = "未命名 Key".to_string();
            }
            Some(entry)
        })
        .collect();
    if !profile
        .api_keys
        .iter()
        .any(|entry| entry.id == profile.active_api_key_id)
    {
        profile.active_api_key_id = profile
            .api_keys
            .first()
            .map(|entry| entry.id.clone())
            .unwrap_or_default();
    }
    if let Some(selected) = profile.selected_api_key() {
        profile.api_key = selected.api_key.clone();
    }
    profile.no_auth = profile.relay_mode == crate::settings::RelayMode::PureApi && profile.no_auth;
    if profile.no_auth {
        profile.api_key.clear();
        profile.sub2api_enabled = false;
        profile.sub2api_multiplier.clear();
    }
    let mut seen_models = HashSet::new();
    profile.model_routes = profile
        .model_routes
        .drain(..)
        .filter_map(|mut route| {
            route.model = route.model.trim().to_string();
            route.target_relay_id = route.target_relay_id.trim().to_string();
            route.target_model = route.target_model.trim().to_string();
            if route.model.is_empty()
                || route.target_relay_id.is_empty()
                || !seen_models.insert(route.model.clone())
            {
                None
            } else {
                Some(route)
            }
        })
        .collect();
    normalize_relay_headers(&mut profile.custom_headers)?;
    // Anthropic 上游的认证字段只认两种写法，别名（bearer / x_api_key 等）在这里收敛；
    // 空串表示默认 `x-api-key`。`anthropic_max_tokens` 的 0 表示用内置兜底值，
    // 不强制写盘，避免给既有设置文件引入无意义 diff。
    profile.anthropic_auth_header =
        crate::settings::normalize_anthropic_auth_header(&profile.anthropic_auth_header);

    if profile.model_list.contains('[') {
        let (clean_list, migrated_windows) =
            crate::model_suffix::migrate_model_list_with_suffixes(&profile.model_list);
        let mut windows = parse_model_string_map(&profile.model_windows, "model_windows")?;
        for (slug, window) in migrated_windows {
            windows.entry(slug).or_insert(window);
        }
        profile.model_list = clean_list;
        profile.model_windows = serde_json::to_string(&windows)?;
    }
    let model_windows = parse_model_string_map(&profile.model_windows, "model_windows")?;
    validate_model_windows(&model_windows)?;
    let model_auto_compact =
        parse_model_string_map(&profile.model_auto_compact, "model_auto_compact")?;
    validate_model_auto_compact(&model_auto_compact)?;
    parse_model_metadata_map(&profile.model_metadata)?;
    if profile.relay_mode == crate::settings::RelayMode::Official && !profile.official_mix_api_key {
        profile.config_contents = sanitize_official_profile_config(&profile.config_contents)?;
        if !profile.model_list.trim().is_empty() {
            profile.model_list = merge_model_into_model_list(&profile.model, &profile.model_list);
        }
        profile.model.clear();
        profile.base_url.clear();
        profile.upstream_base_url.clear();
        profile.api_key.clear();
        profile.model_routes.clear();
        if auth_contents_looks_like_chatgpt_auth(&profile.auth_contents) {
            profile.auth_contents =
                remove_openai_api_key_from_auth_contents(&profile.auth_contents)?;
        } else {
            profile.auth_contents.clear();
        }
        return Ok(());
    }
    let source_base_url = relay_profile_base_url(profile);
    let source_api_key = relay_profile_api_key(profile);
    if !profile.config_contents.trim().is_empty()
        || profile.relay_mode == crate::settings::RelayMode::PureApi
        || profile.official_mix_api_key
    {
        profile.config_contents = complete_relay_profile_config_with_proxy_port_and_settings(
            profile,
            crate::protocol_proxy::protocol_proxy_port(),
            settings,
        )?;
    }
    // PureApi 的 provider token 用于请求鉴权；auth.json 继续保存 API Key，
    // 保持 API 登录态和旧版本兼容，不把它与 live OAuth 凭据混合。
    // 这里过去还要求 auth_contents 为空，于是「非空但不含 OPENAI_API_KEY」的 auth.json
    // （例如退出 ChatGPT 登录后残留的 tokens/last_refresh）会把写入挡掉，
    // key 两边都没有，Codex CLI 只能回退到 OPENAI_API_KEY 环境变量，上游返回 401（issue #1965）。
    if profile.relay_mode == crate::settings::RelayMode::PureApi
        && !source_api_key.trim().is_empty()
    {
        profile.auth_contents =
            set_openai_api_key_in_auth_contents(&profile.auth_contents, &source_api_key)
                // auth.json 本身已损坏时保不住原内容，但 key 必须有落点，直接重建。
                .or_else(|_| set_openai_api_key_in_auth_contents("", &source_api_key))?;
    }
    if profile.uses_no_auth() {
        profile.auth_contents = no_auth_auth_contents(&profile.auth_contents)?;
    }
    if profile.relay_mode == crate::settings::RelayMode::Official {
        profile.auth_contents = remove_openai_api_key_from_auth_contents(&profile.auth_contents)?;
    }
    profile.model = relay_profile_model(profile);
    profile.model_list = merge_model_into_model_list(&profile.model, &profile.model_list);
    profile.upstream_base_url = source_base_url.clone();
    profile.base_url = source_base_url;
    profile.api_key = relay_profile_api_key(profile);
    if profile.uses_no_auth() {
        profile.api_key.clear();
    }
    Ok(())
}

fn remove_openai_api_key_from_auth_contents(auth_contents: &str) -> anyhow::Result<String> {
    if auth_contents.trim().is_empty() {
        return Ok(String::new());
    }
    let mut value =
        serde_json::from_str::<Value>(auth_contents).with_context(|| "auth.json JSON 解析失败")?;
    let Some(object) = value.as_object_mut() else {
        anyhow::bail!("auth.json 必须是 JSON 对象");
    };
    if object.remove("OPENAI_API_KEY").is_none() && !object.is_empty() {
        // 官方登录无需清理时按原文透传，避免在每次同步时因格式不同而重写登录文件。
        return Ok(auth_contents.to_string());
    }
    if object.is_empty() {
        return Ok(String::new());
    }
    Ok(format!("{}\n", serde_json::to_string_pretty(&value)?))
}

fn no_auth_auth_contents(auth_contents: &str) -> anyhow::Result<String> {
    let mut value = if auth_contents.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str::<Value>(auth_contents).with_context(|| "auth.json JSON 解析失败")?
    };
    let Some(object) = value.as_object_mut() else {
        anyhow::bail!("auth.json 必须是 JSON 对象");
    };
    object.remove("OPENAI_API_KEY");
    Ok(format!("{}\n", serde_json::to_string_pretty(&value)?))
}

fn merge_model_into_model_list(model: &str, model_list: &str) -> String {
    // 入参可能来自 official 分支的原始 profile.model 字段（未经 relay_profile_model
    // 出口过滤），污染值并入列表后会在 normalize 逐轮转义放大（issue #1097 问题 2）。
    let model = sanitize_relay_model_name(model).unwrap_or_default();
    let mut models = Vec::new();
    if !model.is_empty() {
        models.push(model.to_string());
    }
    for item in model_list.split(['\r', '\n', ',']).map(str::trim) {
        if !item.is_empty()
            // 模型名不区分大小写（#3431）：聚合合成供应商的 model 字段继承自用户 Codex
            // 配置快照的 `model =`，可能是旧的大小写写法，与池内规范名只差大小写时也要合并，
            // 否则同名模型在 Codex 选择器里出现重复。
            && !models.iter().any(|existing| existing.eq_ignore_ascii_case(item))
        {
            models.push(item.to_string());
        }
    }
    models.join("\n")
}

/// 纯官方（非混合）快照能否原样落盘，口径与 `normalize_relay_profile_for_storage`
/// 一致：空（显式退出）、ChatGPT 登录态，或只含 OPENAI_API_KEY 的旧快照。
fn official_auth_snapshot_is_storable(contents: &str) -> bool {
    if contents.trim().is_empty() || auth_contents_looks_like_chatgpt_auth(contents) {
        return true;
    }
    serde_json::from_str::<Value>(contents)
        .ok()
        .and_then(|value| {
            value
                .as_object()
                .map(|object| object.keys().all(|key| key == "OPENAI_API_KEY"))
        })
        .unwrap_or(false)
}

fn auth_contents_looks_like_chatgpt_auth(contents: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(contents) else {
        return false;
    };
    let is_chatgpt = value
        .get("auth_mode")
        .and_then(Value::as_str)
        .map(|mode| mode.eq_ignore_ascii_case("chatgpt"))
        .unwrap_or(false);
    is_chatgpt
        && value
            .get("tokens")
            .map(tokens_have_login_secret)
            .unwrap_or(false)
}

fn active_transport_string(doc: &DocumentMut, provider_id: &str, key: &str) -> Option<String> {
    // OpenAI 是会话身份，地址与凭据同取 custom。选定的表缺字段时不能借用
    // 其它表（例如排在 custom 前面的旧网关或第三方供应商）的地址。
    let transport = if provider_id == "openai" && provider_table_exists(doc, RELAY_PROVIDER) {
        RELAY_PROVIDER
    } else {
        provider_id
    };
    doc.get("model_providers")?
        .get(transport)?
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn provider_string_from_config(config_contents: &str, key: &str) -> Option<String> {
    let doc = parse_toml_document(config_contents).ok()?;
    if let Some(provider_id) = active_provider_id(&doc) {
        return active_transport_string(&doc, &provider_id, key);
    }

    for provider in provider_tables(&doc) {
        if let Some(value) = provider
            .get(key)
            .and_then(Item::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_string());
        }
    }
    None
}

fn experimental_bearer_token_from_config(config_contents: &str) -> anyhow::Result<Option<String>> {
    let doc = parse_toml_document(config_contents)?;
    Ok(active_provider_id(&doc).and_then(|provider_id| {
        active_transport_string(&doc, &provider_id, "experimental_bearer_token")
    }))
}

fn remove_experimental_bearer_token_from_config(config_contents: &str) -> anyhow::Result<String> {
    let mut doc = parse_toml_document(config_contents)?;
    if let Some(providers) = doc.get_mut("model_providers").and_then(Item::as_table_mut) {
        for (_, item) in providers.iter_mut() {
            if let Some(provider) = item.as_table_like_mut() {
                provider.remove("experimental_bearer_token");
            }
        }
    }
    Ok(ensure_trailing_newline(doc.to_string()))
}

/// 单独增删、替换 Key 后（#2782）：从直连模式导入的供应商在 auth / config 文本里也存着 Key，
/// 有的话同步成当前选中的 Key，删掉或换掉的旧 Key 不会留在文件里。没有就不动。
pub(crate) fn sync_stored_api_key(profile: &mut RelayProfile) -> anyhow::Result<()> {
    let key = profile.api_key.trim().to_string();
    if codex_auth_api_key(&profile.auth_contents).is_some() {
        profile.auth_contents = set_openai_api_key_in_auth_contents(&profile.auth_contents, &key)?;
    }
    if !profile.config_contents.trim().is_empty()
        && experimental_bearer_token_from_config(&profile.config_contents)?.is_some()
    {
        profile.config_contents =
            set_experimental_bearer_token_in_config(&profile.config_contents, &key)?;
    }
    Ok(())
}

fn provider_tables(doc: &DocumentMut) -> Vec<&dyn TableLike> {
    let mut tables: Vec<&dyn TableLike> = Vec::new();
    if let Some(providers) = doc.get("model_providers").and_then(Item::as_table) {
        for (_, item) in providers.iter() {
            if let Some(provider) = item.as_table_like() {
                tables.push(provider);
            }
        }
    }
    tables
}

fn ensure_provider_table<'a>(
    doc: &'a mut DocumentMut,
    provider_id: &str,
) -> anyhow::Result<&'a mut Table> {
    let providers = table_mut_or_insert(doc, "model_providers")?;
    if let Some(inline) = providers
        .get(provider_id)
        .and_then(Item::as_inline_table)
        .cloned()
    {
        providers.insert(provider_id, Item::Table(inline.into_table()));
    } else if !providers.contains_key(provider_id)
        || providers
            .get(provider_id)
            .and_then(Item::as_table)
            .is_none()
    {
        providers.insert(provider_id, toml_edit::table());
    }
    providers
        .get_mut(provider_id)
        .and_then(Item::as_table_mut)
        .ok_or_else(|| anyhow::anyhow!("model_providers.{provider_id} 必须是 TOML table"))
}

fn remove_provider_table(doc: &mut DocumentMut, provider_id: &str) {
    if let Some(providers) = doc
        .get_mut("model_providers")
        .and_then(Item::as_table_like_mut)
    {
        providers.remove(provider_id);
        if providers.is_empty() {
            doc.as_table_mut().remove("model_providers");
        }
    }
}

fn retain_only_provider_table(doc: &mut DocumentMut, provider_id: &str) {
    if let Some(inline) = doc
        .get("model_providers")
        .and_then(Item::as_inline_table)
        .cloned()
    {
        doc["model_providers"] = Item::Table(inline.into_table());
    }
    if let Some(providers) = doc.get_mut("model_providers").and_then(Item::as_table_mut) {
        let provider = providers
            .remove(provider_id)
            .unwrap_or_else(toml_edit::table);
        providers.clear();
        providers.insert(provider_id, provider);
    }
}

fn rename_provider_table(doc: &mut DocumentMut, from: &str, to: &str) {
    if from == to {
        return;
    }
    if let Some(inline) = doc
        .get("model_providers")
        .and_then(Item::as_inline_table)
        .cloned()
    {
        doc["model_providers"] = Item::Table(inline.into_table());
    }
    if let Some(providers) = doc.get_mut("model_providers").and_then(Item::as_table_mut) {
        let moved = providers.remove(from).unwrap_or_else(toml_edit::table);
        providers.insert(to, moved);
    }
}

fn rewrite_profile_provider_refs(doc: &mut DocumentMut, from: &str, to: &str) {
    let Some(profiles) = doc.get_mut("profiles").and_then(Item::as_table_mut) else {
        return;
    };
    for (_, item) in profiles.iter_mut() {
        let Some(profile) = item.as_table_mut() else {
            continue;
        };
        if profile
            .get("model_provider")
            .and_then(Item::as_str)
            .is_some_and(|provider| provider == from)
        {
            profile.insert("model_provider", toml_edit::value(to));
        }
    }
}

fn read_optional_text(path: &Path) -> anyhow::Result<String> {
    match std::fs::read_to_string(path) {
        Ok(contents) => Ok(contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
            // 上游客户端在中文代码页下可能把 config.toml 写成 GBK/ANSI 字节（#585）。
            // 不能按「没有 live 配置」返回空串：那样切换供应商会把 MCP、项目信任、
            // Windows 沙箱等非供应商设置全部丢掉且毫无提示。这里按 UTF-8 宽松解码——
            // TOML 结构与 ASCII 内容完整保留，只有无法识别的字节变成 U+FFFD；
            // 原始字节先按内容哈希备份一次（同一内容重复读取不再重复备份）。
            let bytes = std::fs::read(path)?;
            let digest = sha2::Sha256::digest(&bytes);
            let tag: String = digest.iter().take(6).map(|byte| format!("{byte:02x}")).collect();
            let backup = path.with_file_name(format!(
                "{}.invalid-utf8-{tag}.bak",
                path.file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_else(|| "config.toml".to_string()),
            ));
            let backup_result = if backup.exists() {
                Ok(())
            } else {
                crate::settings::atomic_write_secret(&backup, &bytes)
            };
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "relay_config.non_utf8_config",
                serde_json::json!({
                    "path": path.to_string_lossy(),
                    "backup": backup.to_string_lossy(),
                    "backup_ok": backup_result.is_ok(),
                    "error": error.to_string(),
                }),
            );
            if backup_result.is_err() {
                return Err(error).context(
                    "config.toml 不是有效 UTF-8，且无法创建备份；原文件未修改",
                );
            }
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn read_optional_bytes(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn restore_optional_file(path: &Path, contents: Option<&[u8]>) -> anyhow::Result<()> {
    match contents {
        Some(contents) => crate::settings::atomic_write_secret(path, contents),
        None => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        },
    }
}

/// 放弃实时改动前把当前 config.toml / auth.json 原样备份，返回备份目录；
/// 两个文件都不存在时没有可备份的内容，返回 None。
pub fn backup_live_files(home: &Path) -> anyhow::Result<Option<String>> {
    let read = |name: &str| match std::fs::read(home.join(name)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(anyhow::Error::from(error).context(format!("读取实时 {name} 失败"))),
    };
    let config = read("config.toml")?;
    let auth = read("auth.json")?;
    create_live_backup(home, config.as_deref(), auth.as_deref())
}

pub fn create_live_backup(
    home: &Path,
    config: Option<&[u8]>,
    auth: Option<&[u8]>,
) -> anyhow::Result<Option<String>> {
    if config.is_none() && auth.is_none() {
        return Ok(None);
    }

    let backups_root = home.join("backups");
    std::fs::create_dir_all(&backups_root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&backups_root, std::fs::Permissions::from_mode(0o700));
    }

    let base_name = format!("codex-plus-live-{}", timestamp_millis());
    let mut backup_dir = None;
    for suffix in 0usize..1000 {
        let name = if suffix == 0 {
            base_name.clone()
        } else {
            format!("{base_name}-{suffix}")
        };
        let candidate = backups_root.join(name);
        match crate::paths::create_private_dir(&candidate) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o700))?;
                }
                backup_dir = Some(candidate);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    let backup_dir = match backup_dir {
        Some(dir) => dir,
        None => {
            let candidate = backups_root.join(format!("{base_name}-{}", uuid::Uuid::new_v4().simple()));
            crate::paths::create_private_dir(&candidate)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o700))?;
            }
            candidate
        }
    };

    if let Some(config) = config {
        crate::settings::atomic_write_secret(&backup_dir.join("config.toml"), config)?;
    }
    if let Some(auth) = auth {
        crate::settings::atomic_write_secret(&backup_dir.join("auth.json"), auth)?;
    }
    Ok(Some(backup_dir.to_string_lossy().to_string()))
}

fn timestamp_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn ensure_trailing_newline(mut contents: String) -> String {
    if !contents.ends_with('\n') {
        contents.push('\n');
    }
    contents
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct TomlScannerState {
    multiline_quote: Option<char>,
    bracket_depth: usize,
    brace_depth: usize,
}

impl TomlScannerState {
    fn is_top_level(&self) -> bool {
        self.multiline_quote.is_none() && self.bracket_depth == 0 && self.brace_depth == 0
    }

    fn advance_line(&mut self, line: &str) {
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if let Some(quote) = self.multiline_quote {
                if quote == '"' && bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote as u8
                    && i + 2 < bytes.len()
                    && bytes[i + 1] == quote as u8
                    && bytes[i + 2] == quote as u8
                {
                    let mut count = 3;
                    while count < 5 && i + count < bytes.len() && bytes[i + count] == quote as u8 {
                        count += 1;
                    }
                    i += count;
                    self.multiline_quote = None;
                    continue;
                }
                i += 1;
                continue;
            }

            match bytes[i] {
                b'#' => break,
                b'"' => {
                    if i + 2 < bytes.len() && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                        self.multiline_quote = Some('"');
                        i += 3;
                    } else {
                        i += 1;
                        while i < bytes.len() {
                            if bytes[i] == b'\\' {
                                i += 2;
                            } else if bytes[i] == b'"' {
                                i += 1;
                                break;
                            } else {
                                i += 1;
                            }
                        }
                    }
                }
                b'\'' => {
                    if i + 2 < bytes.len() && bytes[i + 1] == b'\'' && bytes[i + 2] == b'\'' {
                        self.multiline_quote = Some('\'');
                        i += 3;
                    } else {
                        i += 1;
                        while i < bytes.len() {
                            if bytes[i] == b'\'' {
                                i += 1;
                                break;
                            }
                            i += 1;
                        }
                    }
                }
                b'[' => {
                    self.bracket_depth += 1;
                    i += 1;
                }
                b']' => {
                    self.bracket_depth = self.bracket_depth.saturating_sub(1);
                    i += 1;
                }
                b'{' => {
                    self.brace_depth += 1;
                    i += 1;
                }
                b'}' => {
                    self.brace_depth = self.brace_depth.saturating_sub(1);
                    i += 1;
                }
                _ => i += 1,
            }
        }
    }
}

fn parse_toml_table_header_root(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    if !trimmed.starts_with('[') {
        return None;
    }
    if let Ok(doc) = format!("{trimmed}\n").parse::<DocumentMut>()
        && let Some((root_key, _)) = doc.iter().next()
    {
        return Some(root_key.to_string());
    }
    let inner = trimmed
        .strip_prefix("[[")
        .or_else(|| trimmed.strip_prefix('['))?
        .trim_start();
    let end = inner
        .find(|ch: char| ch == '.' || ch == ']' || ch.is_whitespace())
        .unwrap_or(inner.len());
    let first = inner[..end].trim().trim_matches('"').trim_matches('\'');
    (!first.is_empty()).then(|| first.to_string())
}

fn move_model_providers_before_profiles(contents: &str) -> String {
    let lines = contents.lines().collect::<Vec<_>>();
    if lines.is_empty() {
        return ensure_trailing_newline(contents.to_string());
    }
    let mut sections: Vec<(Option<String>, usize, usize)> = Vec::new();
    let mut current_root: Option<String> = None;
    let mut current_start: usize = 0;
    let mut state = TomlScannerState::default();

    for (idx, line) in lines.iter().enumerate() {
        if state.is_top_level()
            && let Some(root_key) = parse_toml_table_header_root(line)
        {
            if idx > current_start {
                sections.push((current_root.take(), current_start, idx));
            }
            current_root = Some(root_key);
            current_start = idx;
            continue;
        }
        state.advance_line(line);
    }
    if current_start < lines.len() {
        sections.push((current_root, current_start, lines.len()));
    }

    let Some(first_profile_idx) = sections
        .iter()
        .position(|(root, _, _)| root.as_deref() == Some("profiles"))
    else {
        return ensure_trailing_newline(contents.to_string());
    };
    let has_later_provider = sections[first_profile_idx + 1..]
        .iter()
        .any(|(root, _, _)| root.as_deref() == Some("model_providers"));
    if !has_later_provider {
        return ensure_trailing_newline(contents.to_string());
    }

    let mut output = Vec::with_capacity(lines.len() + 2);
    fn append_section<'a>(output: &mut Vec<&'a str>, slice: &[&'a str]) {
        if !output.is_empty()
            && output.last().is_some_and(|line| !line.trim().is_empty())
            && slice.first().is_some_and(|line| !line.trim().is_empty())
        {
            output.push("");
        }
        output.extend_from_slice(slice);
    }

    for &(_, start, end) in &sections[..first_profile_idx] {
        append_section(&mut output, &lines[start..end]);
    }
    for (root, start, end) in &sections[first_profile_idx + 1..] {
        if root.as_deref() == Some("model_providers") {
            append_section(&mut output, &lines[*start..*end]);
        }
    }
    for (offset, (root, start, end)) in sections[first_profile_idx..].iter().enumerate() {
        if offset > 0 && root.as_deref() == Some("model_providers") {
            continue;
        }
        append_section(&mut output, &lines[*start..*end]);
    }

    let reordered = ensure_trailing_newline(output.join("\n"));
    if parse_toml_document(contents).is_ok() && parse_toml_document(&reordered).is_err() {
        return ensure_trailing_newline(contents.to_string());
    }
    reordered
}

fn auth_json_chatgpt_account_label(path: &Path) -> Option<Option<String>> {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return None;
    };
    let Ok(value) = serde_json::from_str::<Value>(&contents) else {
        return None;
    };
    let is_chatgpt = value
        .get("auth_mode")
        .and_then(Value::as_str)
        .map(|mode| mode.eq_ignore_ascii_case("chatgpt"))
        .unwrap_or(false);
    let tokens = value.get("tokens")?;
    if !is_chatgpt || !tokens_have_login_secret(tokens) {
        return None;
    }
    Some(account_label_from_tokens(tokens))
}

fn tokens_have_login_secret(tokens: &Value) -> bool {
    ["access_token", "id_token", "refresh_token"]
        .iter()
        .any(|key| {
            tokens
                .get(*key)
                .and_then(Value::as_str)
                .map(|token| !token.trim().is_empty())
                .unwrap_or(false)
        })
}

fn account_label_from_tokens(tokens: &Value) -> Option<String> {
    ["id_token", "access_token"].iter().find_map(|key| {
        tokens
            .get(*key)
            .and_then(Value::as_str)
            .and_then(account_label_from_jwt)
    })
}

fn account_label_from_jwt(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    use base64::Engine;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.as_bytes())
        .ok()
        .or_else(|| {
            base64::engine::general_purpose::URL_SAFE
                .decode(payload.as_bytes())
                .ok()
        })?;
    let value: Value = serde_json::from_slice(&decoded).ok()?;
    value
        .get("email")
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("https://api.openai.com/profile")
                .and_then(|profile| profile.get("email"))
                .and_then(Value::as_str)
        })
        .or_else(|| value.get("name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(ToString::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_config_write_recovers_only_the_auth_generation_written_by_this_transaction() {
        for (previous, concurrent) in [
            (Some(r#"{"tokens":{"access_token":"old"}}"#), None),
            (None, None),
            (Some(r#"{"tokens":{"access_token":"old"}}"#), Some(r#"{"tokens":{"access_token":"newer"}}"#)),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let auth_path = temp.path().join("auth.json");
            let config_path = temp.path().join("config.toml");
            let previous_config = "model = \"old\"\n";
            std::fs::write(&config_path, previous_config).unwrap();
            if let Some(previous) = previous {
                std::fs::write(&auth_path, previous).unwrap();
            }
            let result = write_codex_live_atomic_with(
                temp.path(), Some("model = \"new\"\n"), Some(br#"{"OPENAI_API_KEY":"test"}"#),
                |path, bytes| {
                    if path == config_path {
                        if let Some(concurrent) = concurrent {
                            std::fs::write(&auth_path, concurrent)?;
                        }
                        anyhow::bail!("synthetic config write failure");
                    }
                    crate::settings::atomic_write(path, bytes)
                },
            );
            assert!(result.unwrap_err().to_string().contains("config.toml"));
            assert_eq!(read_optional_bytes(&auth_path).unwrap(),
                concurrent.or(previous).map(|contents| contents.as_bytes().to_vec()));
            assert_eq!(std::fs::read_to_string(&config_path).unwrap(), previous_config);
        }
    }

    #[test]
    fn concurrent_config_change_is_not_overwritten_and_auth_is_recovered() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("config.toml");
        let auth_path = temp.path().join("auth.json");
        std::fs::write(&config_path, "model = \"old\"\n").unwrap();
        let result = write_codex_live_atomic_with(
            temp.path(), Some("model = \"ours\"\n"), Some(b"{}"),
            |path, bytes| {
                crate::settings::atomic_write(path, bytes)?;
                if path == auth_path {
                    std::fs::write(&config_path, "model = \"external\"\n")?;
                }
                Ok(())
            },
        );
        assert!(result.unwrap_err().to_string().contains("config.toml"));
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), "model = \"external\"\n");
        assert!(!auth_path.exists());
    }

    #[test]
    fn relay_rollback_compares_the_final_repair_and_keeps_recovery_data_private() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let config = home.join("config.toml");
        let auth = home.join("auth.json");
        std::fs::write(&config, "model = 'original'\n").unwrap();
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (model_provider TEXT);
            INSERT INTO threads VALUES ('codex_plus_managed');",
        )
        .unwrap();
        let mut applied = write_codex_live_atomic(
            home,
            Some("model = 'intermediate'\n"),
            Some(br#"{"marker":"private-fixture"}"#),
        )
        .unwrap();
        let intermediate = std::fs::read(&config).unwrap();
        assert!(
            repair_managed_session_provider_in_home(
                home,
                ManagedSessionProviderScan::IndexOnly,
                Some(&mut applied.changes),
            )
            .unwrap()
        );
        assert_ne!(std::fs::read(&config).unwrap(), intermediate);
        assert_eq!(applied.changes.len(), 2);
        assert!(serde_json::to_value(&applied).unwrap().get("changes").is_none());
        assert!(!format!("{applied:?}").contains("private-fixture"));
        let backup = PathBuf::from(applied.backup_path.as_ref().unwrap());
        std::fs::write(&config, &intermediate).unwrap();
        assert!(applied.rollback_live().is_err());
        assert_eq!(std::fs::read(config).unwrap(), intermediate);
        assert!(!auth.exists());
        assert!(backup.is_dir());
    }

    #[test]
    fn managed_session_provider_follows_effective_transport_without_selecting_it() {
        let mut doc = parse_toml_document(
            r#"
model_provider = "relay"
[model_providers.relay]
name = "Relay"
base_url = "http://127.0.0.1:64000/v1"
wire_api = "responses"
requires_openai_auth = false
experimental_bearer_token = "synthetic-new"
http_headers = { "X-Test" = "test" }
[model_providers.codex_plus_managed]
name = "custom"
base_url = "http://127.0.0.1:12345/v1"
experimental_bearer_token = "synthetic-old"
"#,
        )
        .unwrap();
        assert!(sync_managed_session_provider(&mut doc, false));
        assert_eq!(doc["model_provider"].as_str(), Some("relay"));
        assert_eq!(
            doc["model_providers"][MANAGED_SESSION_PROVIDER].to_string(),
            doc["model_providers"]["relay"].to_string()
        );
        assert!(!sync_managed_session_provider(&mut doc, true));
    }

    #[test]
    fn managed_session_provider_official_switch_drops_old_credentials() {
        let mut doc = parse_toml_document(
            r#"
openai_base_url = "http://127.0.0.1:64001/v1"
[model_providers.codex_plus_managed]
name = "custom"
experimental_bearer_token = "synthetic-old"
env_key = "OLD_KEY"
http_headers = { "Authorization" = "old" }
[model_providers.openai]
experimental_bearer_token = "unused-token"
env_key = "UNUSED_KEY"
http_headers = { "Authorization" = "unused" }
"#,
        )
        .unwrap();
        assert!(sync_managed_session_provider(&mut doc, false));
        let provider = &doc["model_providers"][MANAGED_SESSION_PROVIDER];
        assert_eq!(provider["requires_openai_auth"].as_bool(), Some(true));
        assert_eq!(
            provider["base_url"].as_str(),
            Some("http://127.0.0.1:64001/v1")
        );
        assert!(provider.get("experimental_bearer_token").is_none());
        assert!(provider.get("env_key").is_none());
        assert!(provider.get("http_headers").is_none());
        assert!(doc.get("model_provider").is_none());
    }

    #[test]
    fn managed_session_provider_does_not_guess_unknown_provider_or_touch_unrelated_homes() {
        for text in [
            "model_provider = 'unknown'",
            "model_provider = 'openai'",
            "model_providers = 1",
        ] {
            let mut doc = parse_toml_document(text).unwrap();
            let original = doc.to_string();
            assert!(!sync_managed_session_provider(&mut doc, false));
            assert_eq!(doc.to_string(), original);
        }
        let mut doc = parse_toml_document("model_provider = 'unknown'").unwrap();
        assert!(!sync_managed_session_provider(&mut doc, true));
        for invalid in ["model_provider = ''", "model_provider = 7"] {
            let mut doc = parse_toml_document(invalid).unwrap();
            let original = doc.to_string();
            assert!(!sync_managed_session_provider(&mut doc, true));
            assert_eq!(doc.to_string(), original);
        }
    }

    #[test]
    fn managed_session_provider_removes_stale_alias_when_active_provider_is_unresolved() {
        for active in ["'missing'", "''", "7", "'broken'"] {
            for providers in [
                "[model_providers]\nbroken = 7\n[model_providers.unrelated]\nname = 'Keep'\n[model_providers.codex_plus_managed]\nexperimental_bearer_token = 'synthetic-old'\n",
                "model_providers = { broken = 7, unrelated = { name = 'Keep' }, codex_plus_managed = { experimental_bearer_token = 'synthetic-old' } }\n",
            ] {
                let mut doc = parse_toml_document(&format!("model_provider = {active}\n{providers}")).unwrap();
                let original_active = doc["model_provider"].to_string();
                assert!(sync_managed_session_provider(&mut doc, true));
                assert!(doc["model_providers"].get(MANAGED_SESSION_PROVIDER).is_none());
                assert_eq!(doc["model_providers"]["unrelated"]["name"].as_str(), Some("Keep"));
                assert_eq!(doc["model_provider"].to_string(), original_active);
                assert!(!doc.to_string().contains("synthetic-old"));
                assert!(!sync_managed_session_provider(&mut doc, true));
            }
        }
    }

    #[test]
    fn managed_session_provider_supports_inline_provider_tables() {
        for text in [
            "model_provider = 'relay'\nmodel_providers = { relay = { name = 'Relay', wire_api = 'responses' }, codex_plus_managed = { name = 'old' } }",
            "model_provider = 'relay'\n[model_providers]\nrelay = { name = 'Relay', wire_api = 'responses' }\ncodex_plus_managed = { name = 'old' }",
        ] {
            let mut doc = parse_toml_document(text).unwrap();
            assert!(sync_managed_session_provider(&mut doc, false));
            let written = parse_toml_document(&doc.to_string()).unwrap();
            assert_eq!(
                written["model_providers"][MANAGED_SESSION_PROVIDER]["name"].as_str(),
                Some("Relay")
            );
            assert!(!sync_managed_session_provider(&mut doc, false));
        }
    }

    #[test]
    fn managed_session_provider_repairs_native_resume_from_catalog_and_is_idempotent() {
        let home = tempfile::tempdir().unwrap();
        let db = rusqlite::Connection::open(home.path().join("state_5.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE threads (id TEXT, model_provider TEXT); INSERT INTO threads VALUES ('legacy', 'codex_plus_managed');").unwrap();
        std::fs::write(
            home.path().join("config.toml"),
            r#"
model_provider = "relay"
[model_providers.relay]
name = "Relay"
wire_api = "responses"
base_url = "http://127.0.0.1:64002/v1"
requires_openai_auth = false
"#,
        )
        .unwrap();
        let settings = BackendSettings::default();
        assert!(ensure_managed_session_provider_in_home(home.path(), &settings).unwrap());
        let text = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert!(text.contains("[model_providers.codex_plus_managed]"));
        assert!(!ensure_managed_session_provider_in_home(home.path(), &settings).unwrap());
        assert_eq!(
            db.query_row("SELECT model_provider FROM threads", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            MANAGED_SESSION_PROVIDER
        );
        // 切换供应商时会重建 provider 表，兼容项必须由新配置重新生成。
        apply_pure_api_config_to_home(home.path(), "https://next.invalid/v1", "synthetic-key")
            .unwrap();
        let switched =
            parse_toml_document(&std::fs::read_to_string(home.path().join("config.toml")).unwrap())
                .unwrap();
        assert_eq!(
            switched["model_providers"][MANAGED_SESSION_PROVIDER]["base_url"].as_str(),
            Some("https://next.invalid/v1")
        );
    }

    #[test]
    fn managed_session_provider_repair_keeps_legacy_rollout_identity_after_index_provider_migration() {
        let home = tempfile::tempdir().unwrap();
        let rollout = home.path().join("sessions").join("legacy.jsonl");
        std::fs::create_dir_all(rollout.parent().unwrap()).unwrap();
        std::fs::write(
            &rollout,
            r#"{"type":"session_meta","payload":{"model_provider":"codex_plus_managed"}}
"#,
        )
        .unwrap();
        let db_path = home.path().join("state_5.sqlite");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute(
            "CREATE TABLE threads (rollout_path TEXT, model_provider TEXT)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, 'custom')",
            [format!(r"\\?\{}", rollout.display())],
        )
        .unwrap();
        drop(db);

        assert!(!managed_session_provider_needed_in_db(&db_path, home.path(), ManagedSessionProviderScan::IndexOnly));
        assert!(managed_session_provider_needed_in_db(&db_path, home.path(), ManagedSessionProviderScan::LegacyRollouts));
        std::fs::write(
            home.path().join("config.toml"),
            r#"model_provider = "custom"
[model_providers.custom]
name = "Relay"
wire_api = "responses"
base_url = "http://127.0.0.1:64003/v1"
requires_openai_auth = false
"#,
        )
        .unwrap();
        let settings = BackendSettings::default();
        assert!(!ensure_managed_session_provider_in_home(home.path(), &settings).unwrap());
        assert!(!ensure_active_protocol_proxy_config_in_home(home.path(), &settings).unwrap());
        apply_pure_api_config_to_home(home.path(), "https://next.invalid/v1", "synthetic-key")
            .unwrap();
        let before_switch = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert!(!before_switch.contains("[model_providers.codex_plus_managed]"));
        let profile = RelayProfile {
            relay_mode: RelayMode::PureApi,
            base_url: "https://next.invalid/v1".to_string(),
            api_key: "synthetic-key".to_string(),
            ..RelayProfile::default()
        };
        apply_relay_profile_to_home_with_switch_rules(home.path(), &profile, "").unwrap();
        assert!(
            std::fs::read_to_string(home.path().join("config.toml"))
                .unwrap()
                .contains("[model_providers.codex_plus_managed]")
        );
    }

    #[cfg(windows)]
    #[test]
    fn managed_session_provider_accepts_short_home_aliases() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows::Win32::Storage::FileSystem::GetShortPathNameW;

        let home = tempfile::Builder::new()
            .prefix("Codex legacy home ")
            .tempdir()
            .unwrap();
        let canonical_home = home.path().canonicalize().unwrap();
        let input: Vec<u16> = canonical_home
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let mut output = vec![0_u16; 32768];
        let length = unsafe {
            GetShortPathNameW(windows::core::PCWSTR(input.as_ptr()), Some(&mut output))
        } as usize;
        assert!(length > 0 && length < output.len());
        let short_home = std::path::PathBuf::from(std::ffi::OsString::from_wide(&output[..length]));
        if short_home == canonical_home {
            eprintln!("当前文件系统未提供 8.3 别名，跳过该别名场景");
            return;
        }
        let rollout = home.path().join("legacy.jsonl");
        std::fs::write(&rollout, "{}").unwrap();
        let expected = rollout.canonicalize().unwrap();
        assert_eq!(
            managed_rollout_path(&short_home, Path::new("legacy.jsonl")),
            Some(expected.clone())
        );
        assert_eq!(
            managed_rollout_path(&short_home, &rollout),
            Some(expected)
        );
    }

    #[cfg(unix)]
    #[test]
    fn managed_session_provider_accepts_symlinked_home_and_rejects_external_rollouts() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let alias = temp.path().join("alias");
        std::fs::create_dir(&home).unwrap();
        std::os::unix::fs::symlink(&home, &alias).unwrap();
        let rollout = home.join("legacy.jsonl");
        std::fs::write(&rollout, "{}").unwrap();
        let expected = rollout.canonicalize().unwrap();
        assert_eq!(managed_rollout_path(&alias, &rollout), Some(expected.clone()));
        assert_eq!(managed_rollout_path(&home, &alias.join("legacy.jsonl")), Some(expected.clone()));
        assert_eq!(managed_rollout_path(&alias, Path::new("legacy.jsonl")), Some(expected));
        let external = temp.path().join("external.jsonl");
        std::fs::write(&external, "{}").unwrap();
        std::os::unix::fs::symlink(&external, home.join("escape.jsonl")).unwrap();
        assert!(managed_rollout_path(&alias, Path::new("escape.jsonl")).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn managed_session_provider_accepts_var_and_private_var_home_spellings() {
        let home = tempfile::Builder::new().prefix("managed-resume-").tempdir_in("/var/tmp").unwrap();
        let rollout = home.path().join("legacy.jsonl");
        std::fs::write(&rollout, "{}").unwrap();
        let canonical_home = home.path().canonicalize().unwrap();
        let canonical_rollout = rollout.canonicalize().unwrap();
        assert_eq!(managed_rollout_path(home.path(), &canonical_rollout), Some(canonical_rollout.clone()));
        assert_eq!(managed_rollout_path(&canonical_home, &rollout), Some(canonical_rollout));
    }

    #[test]
    fn managed_session_provider_repair_respects_disabled_profiles_and_gateway_mode() {
        for (enabled, active_id) in [(false, "relay"), (true, crate::gateway::apply::CODEX_GATEWAY_RELAY_ID)] {
            let home = tempfile::tempdir().unwrap();
            let settings = BackendSettings {
                relay_profiles_enabled: enabled,
                active_relay_id: active_id.to_string(),
                ..BackendSettings::default()
            };
            let config = "model_provider = 'relay'\n[model_providers.relay]\nname = 'Relay'\n[model_providers.codex_plus_managed]\nname = 'Leave alone'\n";
            for text in [config, "invalid toml = ["] {
                std::fs::write(home.path().join("config.toml"), text).unwrap();
                assert!(!ensure_managed_session_provider_in_home(home.path(), &settings).unwrap());
                assert_eq!(std::fs::read_to_string(home.path().join("config.toml")).unwrap(), text);
                assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 1);
            }
        }
    }

    #[test]
    fn managed_session_provider_ignores_rollouts_outside_home_and_unrelated_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let neighbor = temp.path().join("home-other");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&neighbor).unwrap();
        let outside = neighbor.join("legacy.jsonl");
        std::fs::write(
            &outside,
            r#"{"type":"session_meta","payload":{"model_provider":"codex_plus_managed"}}"#,
        )
        .unwrap();
        let local = home.join("local.jsonl");
        std::fs::write(
            &local,
            r#"{"type":"session_meta","payload":{"model_provider":"custom"}}"#,
        )
        .unwrap();
        let db_path = home.join("state_5.sqlite");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE threads (model_provider TEXT, rollout_path TEXT);")
            .unwrap();
        for path in [&outside, &local, &home.join("missing.jsonl")] {
            db.execute(
                "INSERT INTO threads VALUES ('custom', ?1)",
                [path.to_string_lossy().as_ref()],
            )
            .unwrap();
        }
        assert!(!managed_session_provider_needed_in_db(&db_path, &home, ManagedSessionProviderScan::LegacyRollouts));
        assert!(managed_rollout_path(&home, Path::new("local.jsonl")).is_some());
        assert!(managed_rollout_path(&home, &outside).is_none());
    }

    #[test]
    fn live_config_detects_managed_protocol_proxy_for_active_provider_only() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join("config.toml");
        let managed = managed_openai_base_url();
        let direct = "https://upstream.example/v1";

        // 没有 config.toml：不需要本地代理。
        assert!(!live_config_uses_managed_protocol_proxy_in_home(
            home.path()
        ));

        // 活动 provider 直连上游：不需要。
        std::fs::write(
            &config_path,
            format!("model_provider = 'custom'\n[model_providers.custom]\nbase_url = '{direct}'\n"),
        )
        .unwrap();
        assert!(!live_config_uses_managed_protocol_proxy_in_home(
            home.path()
        ));

        // 活动 provider 指向本地代理：需要常驻。
        std::fs::write(
            &config_path,
            format!(
                "model_provider = 'custom'\n[model_providers.custom]\nbase_url = '{managed}'\n"
            ),
        )
        .unwrap();
        assert!(live_config_uses_managed_protocol_proxy_in_home(home.path()));

        // 只有非活动 provider 指向本地代理时不能误判，否则会拉起用不到的 helper。
        std::fs::write(
            &config_path,
            format!(
                "model_provider = 'custom'\n[model_providers.custom]\nbase_url = '{direct}'\n\
                 [model_providers.other]\nbase_url = '{managed}'\n"
            ),
        )
        .unwrap();
        assert!(!live_config_uses_managed_protocol_proxy_in_home(
            home.path()
        ));

        // 官方会话身份：根键 openai_base_url 指向本地代理。
        std::fs::write(
            &config_path,
            format!(
                "model_provider = 'openai'\nopenai_base_url = '{managed}'\n\
                 [model_providers.custom]\nbase_url = 'https://chatgpt.com/backend-api/codex'\n"
            ),
        )
        .unwrap();
        assert!(live_config_uses_managed_protocol_proxy_in_home(home.path()));
    }

    #[test]
    fn independent_proxy_routes_responses_and_preserves_the_real_upstream() {
        let state = tempfile::tempdir().unwrap();
        let _scope = crate::relay_proxy::ProxyPathTestScope::new(state.path());
        let mut profile = RelayProfile {
            id: "independent-proxy-regression".to_string(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::Responses,
            model: "fixture-model".to_string(),
            base_url: "https://upstream.example/v1".to_string(),
            api_key: "fixture-key".to_string(),
            ..RelayProfile::default()
        };
        crate::relay_proxy::set_proxy_for_profile(&profile.id, "http://127.0.0.1:17890").unwrap();
        normalize_relay_profile_for_storage(&mut profile).unwrap();
        assert_eq!(relay_profile_base_url(&profile), "https://upstream.example/v1");
        assert!(profile.config_contents.contains(&format!("base_url = \"{}\"", managed_openai_base_url())));

        let settings = BackendSettings {
            relay_profiles_enabled: true,
            active_relay_id: profile.id.clone(),
            relay_profiles: vec![profile.clone()],
            ..BackendSettings::default()
        };
        assert!(settings.active_relay_transport_uses_protocol_proxy());
        assert!(settings.active_relay_uses_protocol_proxy());
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.toml"),
            "model_provider = 'custom'\n[model_providers.custom]\nbase_url = 'https://upstream.example/v1'\n",
        ).unwrap();
        assert!(ensure_active_protocol_proxy_config_in_home(home.path(), &settings).unwrap());
        let live = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert!(live.contains(&managed_openai_base_url()));

        crate::relay_proxy::set_proxy_for_profile(&profile.id, "").unwrap();
        normalize_relay_profile_for_storage(&mut profile).unwrap();
        assert_eq!(relay_profile_base_url(&profile), "https://upstream.example/v1");
        assert!(profile.config_contents.contains("base_url = \"https://upstream.example/v1\""));
        assert!(!settings.active_relay_transport_uses_protocol_proxy());

        // 同一个 sidecar 配置不能接管纯官方 OAuth。
        crate::relay_proxy::set_proxy_for_profile(&profile.id, "http://127.0.0.1:17890").unwrap();
        profile.relay_mode = RelayMode::Official;
        profile.official_mix_api_key = false;
        assert!(!profile.uses_independent_proxy());
    }

    #[test]
    fn launcher_keeps_a_restored_gateway_endpoint_when_using_a_stale_proxy_snapshot() {
        let home = tempfile::tempdir().unwrap();
        let gateway_url = "http://127.0.0.1:57321/gw/codex/v1";
        std::fs::write(
            home.path().join("config.toml"),
            format!(
                "model_provider = 'custom'\nmodel_catalog_json = 'model-catalogs/codex-plus-gateway.json'\n\n[model_providers.custom]\nbase_url = '{gateway_url}'\nrequires_openai_auth = false\n"
            ),
        )
        .unwrap();
        let profile = RelayProfile {
            id: "stale-direct-profile".to_string(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::ChatCompletions,
            base_url: "https://direct.example.test/v1".to_string(),
            api_key: "fixture-key".to_string(),
            ..RelayProfile::default()
        };
        let settings = BackendSettings {
            relay_profiles_enabled: true,
            active_relay_id: profile.id.clone(),
            relay_profiles: vec![profile],
            ..BackendSettings::default()
        };

        assert!(settings.active_relay_transport_uses_protocol_proxy());
        assert!(!ensure_active_protocol_proxy_config_in_home(home.path(), &settings).unwrap());
        let live = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert!(live.contains(gateway_url), "恢复后的网关入口不能被旧快照覆盖：{live}");
        assert!(!live.contains("http://127.0.0.1:57321/v1"));
    }

    #[test]
    fn repeated_port_migrations_rewrite_only_known_managed_openai_base_urls() {
        let known = [57321, 58077, 58088].map(crate::protocol_proxy::local_responses_proxy_base_url);
        let current = crate::protocol_proxy::local_responses_proxy_base_url(58099);
        for old in &known {
            let mut doc: DocumentMut = format!("openai_base_url = '{old}'\n").parse().unwrap();
            update_remote_control_openai_base_url_with_known(&mut doc, true, current.clone(), &known);
            assert_eq!(doc[OPENAI_BASE_URL_KEY].as_str(), Some(current.as_str()));
            let mut doc: DocumentMut = format!("openai_base_url = '{old}'\n").parse().unwrap();
            update_remote_control_openai_base_url_with_known(&mut doc, false, current.clone(), &known);
            assert!(doc.get(OPENAI_BASE_URL_KEY).is_none());
            let mut doc: DocumentMut = format!("openai_base_url = '{old}/'\n").parse().unwrap();
            update_remote_control_openai_base_url_with_known(&mut doc, true, current.clone(), &known);
            assert_eq!(doc[OPENAI_BASE_URL_KEY].as_str(), Some(current.as_str()));
        }
        for custom in ["http://127.0.0.1:15721/v1", "http://localhost:58077/v1", "http://127.0.0.1:58077/other"] {
            let mut doc: DocumentMut = format!("openai_base_url = '{custom}'\n").parse().unwrap();
            update_remote_control_openai_base_url_with_known(&mut doc, true, current.clone(), &known);
            assert_eq!(doc[OPENAI_BASE_URL_KEY].as_str(), Some(custom));
            update_remote_control_openai_base_url_with_known(&mut doc, false, current.clone(), &known);
            assert_eq!(doc[OPENAI_BASE_URL_KEY].as_str(), Some(custom));
        }
    }

    #[test]
    fn pre_history_snapshot_repairs_owned_old_port_but_preserves_custom_loopback() {
        let old = "http://127.0.0.1:58113/v1";
        let upstream = "https://upstream.example/v1";
        let mut owned = RelayProfile {
            id: "legacy-managed-port-regression".to_string(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::Responses,
            base_url: upstream.to_string(),
            upstream_base_url: upstream.to_string(),
            api_key: "fixture-key".to_string(),
            config_contents: format!(
                "model_provider = 'openai'\nopenai_base_url = '{old}'\n[model_providers.custom]\nbase_url = '{old}'\nwire_api = 'responses'\n"
            ),
            ..RelayProfile::default()
        };
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("config.toml"), &owned.config_contents).unwrap();
        let settings = BackendSettings {
            relay_profiles_enabled: true,
            active_relay_id: owned.id.clone(),
            relay_profiles: vec![owned.clone()],
            ..BackendSettings::default()
        };
        assert!(ensure_active_protocol_proxy_config_in_home(home.path(), &settings).unwrap());
        let live = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert_eq!(root_key_string(&live, OPENAI_BASE_URL_KEY).as_deref(), Some(managed_openai_base_url().as_str()));
        normalize_relay_profile_for_storage(&mut owned).unwrap();
        assert_eq!(relay_profile_base_url(&owned), upstream);
        assert_eq!(root_key_string(&owned.config_contents, OPENAI_BASE_URL_KEY).as_deref(), Some(managed_openai_base_url().as_str()));

        // root 自定义回环 URL 与 transport 快照无关，不能借其它字段认领。
        let mut custom_root = owned.clone();
        custom_root.config_contents = format!(
            "model_provider = 'openai'\nopenai_base_url = '{old}'\n[model_providers.custom]\nbase_url = '{upstream}'\nwire_api = 'responses'\n"
        );
        normalize_relay_profile_for_storage(&mut custom_root).unwrap();
        assert_eq!(root_key_string(&custom_root.config_contents, OPENAI_BASE_URL_KEY).as_deref(), Some(old));

        // 真正的自定义本地上游没有分离的真实 upstream，保持其 root 和 provider。
        let mut custom_transport = owned;
        custom_transport.base_url = old.to_string();
        custom_transport.upstream_base_url = old.to_string();
        custom_transport.config_contents = format!(
            "model_provider = 'openai'\nopenai_base_url = '{old}'\n[model_providers.custom]\nbase_url = '{old}'\nwire_api = 'responses'\n"
        );
        normalize_relay_profile_for_storage(&mut custom_transport).unwrap();
        assert_eq!(relay_profile_base_url(&custom_transport), old);
        assert_eq!(root_key_string(&custom_transport.config_contents, OPENAI_BASE_URL_KEY).as_deref(), Some(old));
    }

    #[test]
    fn migrated_proxy_port_rewrites_default_port_openai_base_url_only() {
        // #1163：端口迁移后，根级 openai_base_url 必须跟到新端口；用户自己的本地代理不动。
        let migrated = crate::protocol_proxy::local_responses_proxy_base_url(58077);
        let mut doc: DocumentMut = "openai_base_url = \"http://127.0.0.1:57321/v1\"\n".parse().unwrap();
        update_remote_control_openai_base_url_with(&mut doc, true, migrated.clone());
        assert_eq!(doc[OPENAI_BASE_URL_KEY].as_str(), Some(migrated.as_str()));

        let mut doc: DocumentMut = "openai_base_url = \"http://127.0.0.1:15721/v1\"\n".parse().unwrap();
        update_remote_control_openai_base_url_with(&mut doc, true, migrated.clone());
        assert_eq!(doc[OPENAI_BASE_URL_KEY].as_str(), Some("http://127.0.0.1:15721/v1"));

        // 关闭时旧端口的托管值也要清掉。
        let mut doc: DocumentMut = "openai_base_url = \"http://127.0.0.1:57321/v1\"\n".parse().unwrap();
        update_remote_control_openai_base_url_with(&mut doc, false, migrated);
        assert!(doc.get(OPENAI_BASE_URL_KEY).is_none());
    }

    #[test]
    fn elevated_windows_sandbox_is_kept_once_setup_is_complete() {
        // #2615：已完成 elevated 初始化的用户不能被每次启动降级成 unelevated。
        let home = tempfile::tempdir().unwrap();
        let config = "[windows]\nsandbox = \"elevated\"\n";
        std::fs::write(home.path().join("config.toml"), config).unwrap();

        // 未初始化：普通权限进程照旧降级，避免卡在 updateRequired。
        assert!(ensure_windows_sandbox_usable_with(home.path(), false).unwrap());
        let downgraded = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert!(downgraded.contains("sandbox = \"unelevated\""), "{downgraded}");

        // 初始化产物齐全且版本一致：保留用户的 elevated。
        std::fs::write(home.path().join("config.toml"), config).unwrap();
        std::fs::create_dir_all(home.path().join(".sandbox")).unwrap();
        std::fs::create_dir_all(home.path().join(".sandbox-secrets")).unwrap();
        std::fs::write(
            home.path().join(".sandbox").join("setup_marker.json"),
            r#"{"version":5,"offline_username":"CodexSandboxOffline","online_username":"CodexSandboxOnline"}"#,
        )
        .unwrap();
        std::fs::write(
            home.path().join(".sandbox-secrets").join("sandbox_users.json"),
            r#"{"version":5,"offline":{},"online":{}}"#,
        )
        .unwrap();
        assert!(!ensure_windows_sandbox_usable_with(home.path(), false).unwrap());
        let kept = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert_eq!(kept, config, "初始化完成后不应改写用户配置");

        // 两份产物版本不一致（初始化未完成或被升级打断）：仍按未初始化处理。
        std::fs::write(
            home.path().join(".sandbox-secrets").join("sandbox_users.json"),
            r#"{"version":4}"#,
        )
        .unwrap();
        assert!(ensure_windows_sandbox_usable_with(home.path(), false).unwrap());

        // 管理员进程从不改写。
        std::fs::write(home.path().join("config.toml"), config).unwrap();
        assert!(!ensure_windows_sandbox_usable_with(home.path(), true).unwrap());
    }

    /// 回归 09-23 现场故障：裸的 [mcp_servers] 父表头把切块锚点钉在 mcp_servers，
    /// 之后两个重复的 [mcp_servers.node_repl] 落在同一块里，整块解析失败后退回
    /// 逐行去重，后出现的那段四键被整段丢掉。修复后重复标准表头必须触发切块。
    #[test]
    fn normalize_duplicate_toml_text_keeps_node_repl_keys_under_repeated_header() {
        let contents = r#"[mcp_servers]
[mcp_servers.search]
command = "search"

[mcp_servers.node_repl]
NODE_REPL_NODE_PATH = "n"

[mcp_servers.node_repl.env]
CODEX_HOME = "h"

[mcp_servers.node_repl]
args = []
command = "node_repl"
env_vars = ["CODEX_WINDOWS_REGISTERED_CORE"]
startup_timeout_sec = 120

[mcp_servers.cua_repl]
command = "cua"
"#;

        let normalized = normalize_duplicate_toml_text(contents);
        let doc = normalized
            .parse::<DocumentMut>()
            .expect("normalized output must stay valid TOML");

        let node = &doc["mcp_servers"]["node_repl"];
        assert_eq!(node["command"].as_str(), Some("node_repl"));
        assert_eq!(node["startup_timeout_sec"].as_integer(), Some(120));
        assert_eq!(node["env_vars"].as_array().map(|a| a.len()), Some(1));
        assert_eq!(node["NODE_REPL_NODE_PATH"].as_str(), Some("n"));
        assert_eq!(node["env"]["CODEX_HOME"].as_str(), Some("h"));
        assert_eq!(doc["mcp_servers"]["cua_repl"]["command"].as_str(), Some("cua"));
    }

    /// 回归真实故障：`[mcp_servers.node_repl]`（带正确的 `.env` 子表）之后又混入
    /// 一个裸的空 `[mcp_servers]` 表头。行级去重会把两者当成互不相干的字符串，
    /// 原样保留进输出——空表头在 TOML 语义上会与已有子表冲突，Codex 加载时报
    /// `invalid transport`。语义合并后 `mcp_servers.node_repl` 的字段必须完整
    /// 保留，且不能再出现裸的 `[mcp_servers]` 空表头。
    #[test]
    fn normalize_duplicate_toml_text_merges_child_table_with_later_empty_parent_header() {
        let contents = "\
[mcp_servers.node_repl]
command = \"node\"

[mcp_servers.node_repl.env]
CODEX_HOME = \"/home/user/.codex\"

[mcp_servers]
";

        let normalized = normalize_duplicate_toml_text(contents);
        let doc = normalized.parse::<DocumentMut>().expect("must stay valid TOML");

        assert_eq!(
            doc["mcp_servers"]["node_repl"]["command"].as_str(),
            Some("node")
        );
        assert_eq!(
            doc["mcp_servers"]["node_repl"]["env"]["CODEX_HOME"].as_str(),
            Some("/home/user/.codex")
        );
    }

    /// 同一个表头出现两次、各自只写了部分字段：语义合并要拼成一份完整的表，
    /// 而不是按旧的行级去重丢弃第二次出现的整段内容。
    #[test]
    fn normalize_duplicate_toml_text_merges_fields_from_repeated_same_header() {
        let contents = "\
[mcp_servers.node_repl]
command = \"node\"

[mcp_servers.node_repl]
cwd = \"/tmp\"
";

        let normalized = normalize_duplicate_toml_text(contents);
        let doc = normalized.parse::<DocumentMut>().expect("must stay valid TOML");

        assert_eq!(doc["mcp_servers"]["node_repl"]["command"].as_str(), Some("node"));
        assert_eq!(doc["mcp_servers"]["node_repl"]["cwd"].as_str(), Some("/tmp"));
    }

    /// 重复根键：后写覆盖前写，与 TOML 对同名键重复赋值时的直觉一致。
    #[test]
    fn normalize_duplicate_toml_text_later_root_key_wins() {
        let contents = "model = \"a\"\nmodel = \"b\"\n";
        let normalized = normalize_duplicate_toml_text(contents);
        let doc = normalized.parse::<DocumentMut>().expect("must stay valid TOML");
        assert_eq!(doc["model"].as_str(), Some("b"));
    }

    #[test]
    fn relay_keeps_live_hook_arrays_and_trust_state() {
        let live: DocumentMut = r#"[hooks.state.'example:0']
trusted_hash = "keep"
[[hooks.Stop]]
[[hooks.Stop.hooks]]
command = "first"
[[hooks.Stop]]
matcher = "only-this"
[[hooks.Stop.hooks]]
command = "second"
[[hooks.PostModelRequest]]
[[hooks.PostModelRequest.hooks]]
command = "third"
"#.parse().unwrap();
        let mut target: DocumentMut = "[hooks]\n".parse().unwrap();
        for _ in 0..2 {
            preserve_live_hook_definitions(&mut target, &live);
            preserve_live_hook_state(&mut target, &live);
            let written = target.to_string();
            validate_toml_config(&written, Path::new("config.toml")).unwrap();
            target = written.parse().unwrap();
            let hooks = &target["hooks"];
            assert_eq!(hooks["Stop"].as_array_of_tables().unwrap().len(), 2);
            assert_eq!(hooks["Stop"][1]["matcher"].as_str(), Some("only-this"));
            assert_eq!(hooks["PostModelRequest"][0]["hooks"][0]["command"].as_str(), Some("third"));
            assert_eq!(hooks["state"]["example:0"]["trusted_hash"].as_str(), Some("keep"));
        }
    }

    #[test]
    fn relay_preserves_inline_hooks_without_overwriting_explicit_groups() {
        let live: DocumentMut = "[hooks]\nStop = [{ hooks = [] }]\nPostModelRequest = [{ hooks = [] }]\n".parse().unwrap();
        let mut target: DocumentMut = "[[hooks.Stop]]\nmatcher = 'explicit'\n".parse().unwrap();
        preserve_live_hook_definitions(&mut target, &live);
        let doc: DocumentMut = target.to_string().parse().unwrap();
        assert_eq!(doc["hooks"]["Stop"][0]["matcher"].as_str(), Some("explicit"));
        assert_eq!(doc["hooks"]["PostModelRequest"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn relay_rejects_orphan_hook_actions_before_writing() {
        let path = Path::new("config.toml");
        for event in ["Stop", "PostModelRequest"] {
            let broken = format!("[hooks]\n[[hooks.{event}.hooks]]\ncommand = 'private-command'\n");
            let error = validate_toml_config(&broken, path).unwrap_err().to_string();
            assert!(error.contains(event));
            assert!(!error.contains("private-command"));
        }
        validate_toml_config("[hooks.state.'key']\ntrusted_hash = 'ok'\n", path).unwrap();
        validate_toml_config("[hooks]\nStop = [{ hooks = [] }]\n", path).unwrap();
    }

    #[test]
    fn relay_duplicate_recovery_keeps_interleaved_hook_groups() {
        let contents = r#"
model = "old"
model = "new"
[hooks]
[[hooks.Stop]]
matcher = "first"
[[hooks.Stop.hooks]]
command = "first"
[[hooks.Stop]]
[[hooks.PostModelRequest]]
[features]
goals = true
[hooks.state.'stop:0']
trusted_hash = "keep"
[[hooks.Stop.hooks]]
command = "stop"
[hooks.state.'post:0']
trusted_hash = "also-keep"
[[hooks.PostModelRequest.hooks]]
command = "post"
"#;
        let normalized = normalize_config_text(contents);
        let config: toml::Table = normalized.parse().unwrap();
        assert_eq!(config["model"].as_str(), Some("new"));
        assert_eq!(config["hooks"]["Stop"][0]["hooks"][0]["command"].as_str(), Some("first"));
        for (event, command, count) in [("Stop", "stop", 2), ("PostModelRequest", "post", 1)] {
            let groups = config["hooks"][event].as_array().expect("lost hook parent");
            assert_eq!(groups.len(), count);
            assert_eq!(groups[count - 1]["hooks"][0]["command"].as_str(), Some(command));
        }
    }

    /// 回归真实故障：数组表父表头与它的子表头被切块逻辑拆开后，子表片段单独解析
    /// 会把父级隐式降级成普通表，合并时整棵数组表被覆盖，外层表头不再打印。
    #[test]
    fn normalize_duplicate_toml_text_keeps_array_table_parent_headers() {
        let contents = "\
[hooks]
[[hooks.UserPromptSubmit]]
[[hooks.UserPromptSubmit.hooks]]
type = \"command\"
command = \"pwsh -File ups.ps1\"

[[hooks.Stop]]
[[hooks.Stop.hooks]]
type = \"command\"
command = \"pwsh -File stop.ps1\"

[[hooks.SessionEnd]]
[[hooks.SessionEnd.hooks]]
type = \"command\"
command = \"pwsh -File end.ps1\"
";

        let normalized = normalize_duplicate_toml_text(contents);
        let doc = normalized
            .parse::<DocumentMut>()
            .expect("normalized output must stay valid TOML");

        let hooks = doc["hooks"].as_table().expect("hooks must stay a table");
        for key in ["UserPromptSubmit", "Stop", "SessionEnd"] {
            let tables = hooks[key]
                .as_array_of_tables()
                .unwrap_or_else(|| panic!("hooks.{key} must stay an array of tables"));
            assert_eq!(tables.len(), 1, "hooks.{key} must have exactly one element");
        }

        for header in ["[[hooks.UserPromptSubmit]]", "[[hooks.Stop]]", "[[hooks.SessionEnd]]"] {
            assert!(normalized.contains(header), "missing outer array-table header {header}");
        }
    }

    #[test]
    fn repair_flattened_hook_array_tables_round_trips_with_state_and_multiple_events() {
        let contents = r#"[hooks]
[hooks.state.'session:0']
trusted_hash = "sha256:fixture"

[[hooks.Stop.hooks]]
type = "command"
command = "stop"

[[hooks.PostModelRequest.hooks]]
type = "command"
command = "post"

[[hooks.PostModelRequest.hooks]]
type = "command"
command = "post-2"
"#;
        let mut doc = contents.parse::<DocumentMut>().unwrap();
        repair_flattened_hook_array_tables(&mut doc);
        let rendered = doc.to_string();
        let round_trip = rendered.parse::<DocumentMut>().expect("repaired TOML must parse");
        assert_eq!(round_trip["hooks"]["state"]["session:0"]["trusted_hash"].as_str(), Some("sha256:fixture"));
        assert_eq!(round_trip["hooks"]["Stop"].as_array_of_tables().unwrap().len(), 1);
        assert_eq!(round_trip["hooks"]["PostModelRequest"].as_array_of_tables().unwrap().len(), 1);
        assert_eq!(round_trip["hooks"]["PostModelRequest"][0]["hooks"].as_array_of_tables().unwrap().len(), 2);
        assert!(rendered.contains("[[hooks.Stop]]"));
        assert!(rendered.contains("[[hooks.PostModelRequest]]"));
    }

    #[test]
    fn merge_common_config_preserves_explicit_profile_goals_override() {
        let disabled = merge_common_config_into_config(
            "[features]\ngoals = false\n",
            "[features]\ngoals = true\nfast_mode = true\n",
        )
        .unwrap();
        let disabled_doc = disabled.parse::<DocumentMut>().unwrap();
        assert_eq!(disabled_doc["features"]["goals"].as_bool(), Some(false));
        assert_eq!(disabled_doc["features"]["fast_mode"].as_bool(), Some(true));

        let enabled = merge_common_config_into_config(
            "[features]\ngoals = true\n",
            "[features]\ngoals = false\nfast_mode = true\n",
        )
        .unwrap();
        let enabled_doc = enabled.parse::<DocumentMut>().unwrap();
        assert_eq!(enabled_doc["features"]["goals"].as_bool(), Some(true));
        assert_eq!(enabled_doc["features"]["fast_mode"].as_bool(), Some(true));
    }

    #[test]
    fn merge_common_config_uses_common_goals_without_profile_override() {
        let merged =
            merge_common_config_into_config("model = \"gpt-5\"\n", "[features]\ngoals = true\n")
                .unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["features"]["goals"].as_bool(), Some(true));
    }

    #[test]
    fn backfill_relay_profile_from_home_with_common_restores_template_provider_id() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"custom\"\nmodel = \"gpt-image-2\"\n\n[model_providers.custom]\nname = \"custom\"\nwire_api = \"responses\"\nrequires_openai_auth = true\nbase_url = \"https://ahg.codes\"\n",
        )
        .unwrap();
        std::fs::write(temp.path().join("auth.json"), "{}\n").unwrap();

        let mut profile = RelayProfile {
            relay_mode: crate::settings::RelayMode::PureApi,
            protocol: crate::settings::RelayProtocol::Responses,
            config_contents: "model_provider = \"ai\"\nmodel = \"gpt-image-2\"\n\n[model_providers.ai]\nname = \"ai\"\nwire_api = \"responses\"\nrequires_openai_auth = true\nbase_url = \"https://ahg.codes\"\n"
                .to_string(),
            auth_contents: "{}\n".to_string(),
            ..RelayProfile::default()
        };
        let mut common = String::new();

        backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common)
            .unwrap();

        assert!(profile.config_contents.contains("model_provider = \"ai\""));
        assert!(profile.config_contents.contains("[model_providers.ai]"));
        assert!(!profile.config_contents.contains("[model_providers.custom]"));
    }

    #[test]
    fn relay_profile_model_prefers_config_then_field_then_empty() {
        // 1. 供應商測試的回退第一級：config.toml 的 model = 優先
        let from_config = RelayProfile {
            config_contents: "model = \"deepseek-v4-flash\"\nmodel_provider = \"custom\"\n"
                .to_string(),
            model: "should-not-be-used".to_string(),
            ..RelayProfile::default()
        };
        assert_eq!(relay_profile_model(&from_config), "deepseek-v4-flash");

        // 2. config 沒寫 model 時退回 profile.model 欄位
        let from_field = RelayProfile {
            config_contents: "model_provider = \"custom\"\n".to_string(),
            model: "deepseek-v4-pro".to_string(),
            ..RelayProfile::default()
        };
        assert_eq!(relay_profile_model(&from_field), "deepseek-v4-pro");

        // 3. 兩者皆空 → 空字串；呼叫端據此才回退到全域 relayTestModel
        let empty = RelayProfile {
            config_contents: String::new(),
            model: String::new(),
            ..RelayProfile::default()
        };
        assert!(relay_profile_model(&empty).trim().is_empty());
    }

    /// 聚合合成供应商（#3431）的 `model` 字段继承自用户 Codex 配置快照的 `model =`，
    /// 可能与池内规范名只差大小写；并入模型列表时按不区分大小写去重，避免 Codex
    /// 选择器里出现同名重复。
    #[test]
    fn merge_model_into_model_list_dedups_case_insensitively() {
        let merged = merge_model_into_model_list(
            "GPT-5.1-Codex",
            "gpt-5.1-codex\ndeepseek-v4-flash\nDeepSeek-V4-Flash",
        );
        assert_eq!(merged, "GPT-5.1-Codex\ndeepseek-v4-flash");

        // 无大小写冲突时原样保留全部条目。
        let distinct =
            merge_model_into_model_list("gpt-5.6-sol", "deepseek-v4-flash\nopenai/gpt-4o");
        assert_eq!(distinct, "gpt-5.6-sol\ndeepseek-v4-flash\nopenai/gpt-4o");
    }

    /// 目标模式任务 fixture：home 里放带未归档 automation_runs 的 session 库。
    fn seed_goal_thread(home: &Path, model: &str) {
        let db_path = home.join("state_5.sqlite");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch(&format!(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, model TEXT);
             CREATE TABLE automation_runs(id TEXT PRIMARY KEY, thread_id TEXT, archived_reason TEXT, updated_at TEXT);
             INSERT INTO threads VALUES('t1', '{model}');
             INSERT INTO automation_runs VALUES('r1', 't1', NULL, '2026-01-01');",
        ))
        .unwrap();
    }

    /// issue #3441：用户明确把默认模型切到 model_list 第一条（declared == head）
    /// 且 live 还是旧模型时，apply 不得用目标任务对齐把新模型拉回旧模型。
    #[test]
    fn explicit_switch_to_list_head_survives_goal_thread_alignment() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("config.toml"), "model = \"model-a\"\n").unwrap();
        seed_goal_thread(temp.path(), "model-a");

        let profile = RelayProfile {
            model: "model-b".to_string(),
            model_list: "model-b\nother-model".to_string(),
            ..RelayProfile::default()
        };
        let aligned = align_profile_model_with_active_goal_thread(temp.path(), &profile);
        assert_eq!(
            aligned.model, "model-b",
            "明确切换到列表第一条不得被拉回旧模型"
        );
    }

    /// 对照（issue #2264）：declared == head == live 时仍是旧版工具写入的隐式
    /// 默认，目标任务对齐照旧生效。
    #[test]
    fn tool_written_head_still_aligns_to_goal_thread_model() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("config.toml"), "model = \"model-b\"\n").unwrap();
        seed_goal_thread(temp.path(), "model-a");

        let profile = RelayProfile {
            model: "model-b".to_string(),
            model_list: "model-b\nother-model".to_string(),
            ..RelayProfile::default()
        };
        let aligned = align_profile_model_with_active_goal_thread(temp.path(), &profile);
        assert_eq!(aligned.model, "model-a");
    }

    /// issue #3441：启动对齐时，待迁移记录说明 live 默认模型是用户刚明确切换
    /// 过去的（live == pending.to），不得再用目标任务模型把它拉回旧模型。
    #[test]
    fn startup_alignment_keeps_explicitly_switched_default_with_pending_migration() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("config.toml"), "model = \"model-b\"\n").unwrap();
        seed_goal_thread(temp.path(), "model-a");
        let profile = RelayProfile {
            model: "model-b".to_string(),
            model_list: "model-b\nother-model".to_string(),
            ..RelayProfile::default()
        };

        // 无待迁移记录：维持 #2264 的启动对齐（拉回目标任务模型）。
        let changed = align_live_config_model_with_goal_thread(temp.path(), &profile).unwrap();
        assert!(changed);
        assert_eq!(
            root_key_string(
                &std::fs::read_to_string(temp.path().join("config.toml")).unwrap(),
                "model",
            )
            .as_deref(),
            Some("model-a"),
        );

        // 恢复 live 并写入待迁移记录：明确切换（to == live）时不回拉。
        std::fs::write(temp.path().join("config.toml"), "model = \"model-b\"\n").unwrap();
        std::fs::write(
            temp.path()
                .join("codex-plus-pending-thread-model-migration.json"),
            "{\"from\":[\"model-a\"],\"to\":\"model-b\"}",
        )
        .unwrap();
        let changed = align_live_config_model_with_goal_thread(temp.path(), &profile).unwrap();
        assert!(!changed, "pending 迁移记录说明 live 是用户明确切过去的");
        assert_eq!(
            root_key_string(
                &std::fs::read_to_string(temp.path().join("config.toml")).unwrap(),
                "model",
            )
            .as_deref(),
            Some("model-b"),
        );
        assert_eq!(
            crate::codex_sqlite::peek_pending_thread_model_migration_to(temp.path()),
            Some("model-b".to_string()),
            "对齐只读记录，不消费它",
        );
    }

    /// issue #1097 问题 2：live config 的 `model =` 可能被污染成整段转义后的
    /// 供应商配置（含反斜杠/换行逃逸、base_url 等关键字），读回不反转义会在
    /// 保存/切换循环里逐轮放大。这里验证出口统一拒绝污染值。
    #[test]
    fn relay_profile_model_rejects_polluted_model_values() {
        let polluted = "gpt-5.6-sol\\n\\nmodel_provider = \\\"custom\\\"\\nbase_url = \\\"https://relay.example.test/v1\\\"\\n";

        // config 里的污染值视为未声明，退回 profile.model 字段
        let falls_back = RelayProfile {
            config_contents: format!("model = \"{polluted}\"\nmodel_provider = \"custom\"\n"),
            model: "deepseek-v4-pro".to_string(),
            ..RelayProfile::default()
        };
        assert_eq!(relay_profile_model(&falls_back), "deepseek-v4-pro");

        // 两侧都被污染（字段值含反斜杠逃逸）→ 空串
        let rejected = RelayProfile {
            config_contents: format!("model = \"{polluted}\"\nmodel_provider = \"custom\"\n"),
            model: "also\\npolluted".to_string(),
            ..RelayProfile::default()
        };
        assert!(relay_profile_model(&rejected).trim().is_empty());

        // 合法形态不受影响：斜杠命名空间、后缀语法
        for valid in ["gpt-5.6-sol", "openai/gpt-4o", "deepseek-v4-flash[1M]"] {
            assert_eq!(
                relay_profile_model(&RelayProfile {
                    config_contents: format!("model = \"{valid}\"\n"),
                    ..RelayProfile::default()
                }),
                valid
            );
        }
    }

    /// 伪造一个带 threads / automation_runs 表的 Codex 会话库。
    /// 列名与真实 Codex schema 对齐（threads: id+model；automation_runs 至少含
    /// thread_id / updated_at / archived_reason）。
    fn write_goal_thread_fixture_db(home: &Path, threads: &[(&str, &str)], runs: &[(&str, &str, Option<&str>)]) {
        let sqlite_dir = home.join("sqlite");
        std::fs::create_dir_all(&sqlite_dir).unwrap();
        let conn = rusqlite::Connection::open(sqlite_dir.join("codex-dev.db")).unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS threads (id TEXT PRIMARY KEY, model TEXT)",
            [],
        )
        .unwrap();
        for (id, model) in threads {
            conn.execute(
                "INSERT OR REPLACE INTO threads (id, model) VALUES (?1, ?2)",
                [id, model],
            )
            .unwrap();
        }
        conn.execute(
            "CREATE TABLE IF NOT EXISTS automation_runs (\
                thread_id TEXT, automation_id TEXT, status TEXT, read_at TEXT, \
                thread_title TEXT, source_cwd TEXT, inbox_title TEXT, inbox_summary TEXT, \
                created_at TEXT, updated_at TEXT, archived_user_message TEXT, \
                archived_assistant_message TEXT, archived_reason TEXT\
             )",
            [],
        )
        .unwrap();
        for (thread_id, updated_at, archived_reason) in runs {
            conn.execute(
                "INSERT INTO automation_runs (thread_id, updated_at, archived_reason) VALUES (?1, ?2, ?3)",
                rusqlite::params![thread_id, updated_at, archived_reason],
            )
            .unwrap();
        }
    }

    fn goal_drift_test_profile() -> RelayProfile {
        RelayProfile {
            relay_mode: crate::settings::RelayMode::PureApi,
            protocol: crate::settings::RelayProtocol::Responses,
            config_contents: "model_provider = \"ai\"\n\n[model_providers.ai]\nname = \"ai\"\nwire_api = \"responses\"\nrequires_openai_auth = true\nbase_url = \"https://ahg.codes\"\n"
                .to_string(),
            auth_contents: "{}\n".to_string(),
            model_list: "astra-6-high\ngpt-5.6-luna-max".to_string(),
            ..RelayProfile::default()
        }
    }

    fn apply_and_read_model(home: &Path, profile: &RelayProfile) -> String {
        apply_relay_profile_to_home_with_switch_rules(home, profile, "").unwrap();
        let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
        config
            .lines()
            .find_map(|line| line.strip_prefix("model = "))
            .unwrap_or_default()
            .to_string()
    }

    /// issue #2264：重启后目标模式任务自动继续，但默认 model 回落到
    /// model_list 第一条（astra-6-high），长线任务被静默换模型烧额度。
    /// 修复预期：profile 未声明默认模型时，优先对齐未归档目标任务的持久化模型。
    #[test]
    fn apply_aligns_default_model_with_unarchived_goal_thread() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("auth.json"), "{}\n").unwrap();
        write_goal_thread_fixture_db(
            temp.path(),
            &[("t-goal", "gpt-5.6-luna-max"), ("t-old", "astra-6-high")],
            &[("t-goal", "2026-09-21T02:00:00Z", None)],
        );

        let model = apply_and_read_model(temp.path(), &goal_drift_test_profile());
        assert_eq!(
            model, "\"gpt-5.6-luna-max\"",
            "未归档目标任务的模型应优先于 model_list 第一条"
        );
    }

    #[test]
    fn gateway_goal_alignment_does_not_restore_an_unlisted_group() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("auth.json"), "{}\n").unwrap();
        write_goal_thread_fixture_db(
            temp.path(),
            &[("t-goal", "group/fast")],
            &[("t-goal", "2026-09-21T02:00:00Z", None)],
        );
        let mut profile = goal_drift_test_profile();
        profile.id = crate::gateway::apply::CODEX_GATEWAY_RELAY_ID.to_string();
        assert_eq!(apply_and_read_model(temp.path(), &profile), "\"astra-6-high\"");
        assert!(!align_live_config_model_with_goal_thread(temp.path(), &profile).unwrap());
        profile.model_list.push_str("\ngroup/fast[1M]");
        assert!(align_live_config_model_with_goal_thread(temp.path(), &profile).unwrap());
        assert_eq!(apply_and_read_model_config_line(temp.path()), "\"group/fast\"");
    }

    /// 对照组：没有未归档目标任务时保持旧行为（model_list 第一条），
    /// 无目标任务的用户不受本次修复影响。
    #[test]
    fn apply_keeps_model_list_head_without_unarchived_goal_runs() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("auth.json"), "{}\n").unwrap();
        write_goal_thread_fixture_db(
            temp.path(),
            &[("t-goal", "gpt-5.6-luna-max")],
            &[("t-goal", "2026-09-21T02:00:00Z", Some("done"))],
        );

        let model = apply_and_read_model(temp.path(), &goal_drift_test_profile());
        assert_eq!(model, "\"astra-6-high\"");
    }

    /// 用户显式声明的默认模型优先级最高，不被目标任务模型覆盖。
    #[test]
    fn apply_keeps_explicit_profile_model_over_goal_thread_model() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("auth.json"), "{}\n").unwrap();
        write_goal_thread_fixture_db(
            temp.path(),
            &[("t-goal", "gpt-5.6-luna-max")],
            &[("t-goal", "2026-09-21T02:00:00Z", None)],
        );

        let mut profile = goal_drift_test_profile();
        profile.model = "my-explicit-model".to_string();
        let model = apply_and_read_model(temp.path(), &profile);
        assert_eq!(model, "\"my-explicit-model\"");
    }

    /// threads 表缺 model 列（schema 漂移）时静默回落旧行为。
    #[test]
    fn apply_falls_back_when_threads_table_lacks_model_column() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("auth.json"), "{}\n").unwrap();
        let sqlite_dir = temp.path().join("sqlite");
        std::fs::create_dir_all(&sqlite_dir).unwrap();
        let conn = rusqlite::Connection::open(sqlite_dir.join("codex-dev.db")).unwrap();
        conn.execute("CREATE TABLE threads (id TEXT PRIMARY KEY)", [])
            .unwrap();
        conn.execute(
            "CREATE TABLE automation_runs (thread_id TEXT, updated_at TEXT, archived_reason TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO automation_runs VALUES ('t-goal', '2026-09-21T02:00:00Z', NULL)",
            [],
        )
        .unwrap();
        drop(conn);

        let model = apply_and_read_model(temp.path(), &goal_drift_test_profile());
        assert_eq!(model, "\"astra-6-high\"");
    }

    /// 完全没有会话库时回落旧行为。
    #[test]
    fn apply_falls_back_without_session_db() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("auth.json"), "{}\n").unwrap();
        let model = apply_and_read_model(temp.path(), &goal_drift_test_profile());
        assert_eq!(model, "\"astra-6-high\"");
    }

    /// 目标任务的持久化模型带 catalog 后缀语法时，写入 config 前剥掉后缀。
    #[test]
    fn apply_strips_suffix_from_goal_thread_model() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("auth.json"), "{}\n").unwrap();
        write_goal_thread_fixture_db(
            temp.path(),
            &[("t-goal", "gpt-5.6-luna-max[1M]")],
            &[("t-goal", "2026-09-21T02:00:00Z", None)],
        );

        let model = apply_and_read_model(temp.path(), &goal_drift_test_profile());
        assert_eq!(model, "\"gpt-5.6-luna-max\"");
    }

    /// 多条未归档目标任务时取 updated_at 最新的一条。
    #[test]
    fn apply_prefers_most_recent_unarchived_goal_run() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("auth.json"), "{}\n").unwrap();
        write_goal_thread_fixture_db(
            temp.path(),
            &[("t-old", "qwen4-max"), ("t-new", "gpt-5.6-luna-max")],
            &[
                ("t-old", "2026-09-20T01:00:00Z", None),
                ("t-new", "2026-09-21T02:00:00Z", None),
            ],
        );

        let model = apply_and_read_model(temp.path(), &goal_drift_test_profile());
        assert_eq!(model, "\"gpt-5.6-luna-max\"");
    }

    /// 存量污染救援：旧版把 model_list 第一条写进 config.toml 后，切换供应商时
    /// backfill 又把它固化进 profile（profile.model 或 config_contents 的 model =）。
    /// 该值是工具写入的隐式默认而非用户显式意图，目标任务存在且模型不同时
    /// 必须重新对齐，否则修复对存量用户无效。
    #[test]
    fn apply_rescues_profile_model_polluted_by_legacy_model_list_head() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("auth.json"), "{}\n").unwrap();
        write_goal_thread_fixture_db(
            temp.path(),
            &[("t-goal", "gpt-5.6-luna-max")],
            &[("t-goal", "2026-09-21T02:00:00Z", None)],
        );

        // 污染形态一：profile.model 字段被 backfill 固化成 model_list 第一条
        let mut polluted_field = goal_drift_test_profile();
        polluted_field.model = "astra-6-high".to_string();
        let model = apply_and_read_model(temp.path(), &polluted_field);
        assert_eq!(
            model, "\"gpt-5.6-luna-max\"",
            "被固化的 model_list 第一条不应挡住目标任务对齐"
        );

        // 污染形态二：config_contents 里被固化了 model = 第一条
        let mut polluted_config = goal_drift_test_profile();
        polluted_config.config_contents = format!(
            "model = \"astra-6-high\"\n{}",
            polluted_config.config_contents
        );
        let model = apply_and_read_model(temp.path(), &polluted_config);
        assert_eq!(
            model, "\"gpt-5.6-luna-max\"",
            "config_contents 里固化的 model_list 第一条不应挡住目标任务对齐"
        );
    }

    /// 完整时间线（issue #2264 的长期使用形态）：apply 对齐写入目标任务模型 →
    /// 切换供应商触发 backfill → 用户把目标任务换到新模型 → 再次 apply。
    /// backfill 不得把工具写入的目标任务模型固化进 profile，否则第二次 apply
    /// 会被固化值挡住、漂移重现。
    #[test]
    fn apply_realigns_after_backfill_when_goal_model_changed() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("auth.json"), "{}\n").unwrap();
        write_goal_thread_fixture_db(
            temp.path(),
            &[("t-goal", "gpt-5.6-luna-max")],
            &[("t-goal", "2026-09-21T02:00:00Z", None)],
        );

        let mut profile = goal_drift_test_profile();
        // 第一次 apply：对齐写入 gpt-5.6-luna-max
        assert_eq!(
            apply_and_read_model(temp.path(), &profile),
            "\"gpt-5.6-luna-max\""
        );

        // 切换供应商：backfill 把 live config 固化回 profile
        let mut common = String::new();
        backfill_relay_profile_from_home_with_common(temp.path(), &mut profile, &mut common)
            .unwrap();

        // 目标任务换到新模型继续跑
        write_goal_thread_fixture_db(
            temp.path(),
            &[("t-goal", "gpt-5.6-luna-max"), ("t-goal-2", "kimi-k3")],
            &[("t-goal-2", "2026-09-21T23:00:00Z", None)],
        );

        // 第二次 apply：必须对齐到新目标任务模型
        let model = apply_and_read_model(temp.path(), &profile);
        assert_eq!(
            model, "\"kimi-k3\"",
            "backfill 固化的旧目标任务模型不应挡住重新对齐"
        );
    }

    /// launcher 启动时的 live config 对齐：issue #2264 的漂移发生在重启链路上，
    /// 而 manager apply 不在重启路径里（launcher 不重放完整 apply，避免覆盖
    /// Codex 回写的 live 值）。这一步只接管「工具写入的隐式默认」——live model
    /// 为空、等于 profile 模板声明值、或等于 model_list 第一条——且有未归档
    /// 目标任务时，把 config.toml 根 model 改写为目标任务模型。用户/Codex 在
    /// UI 选择后回写的 live 值（不属于以上集合）一律不动。
    #[test]
    fn align_live_config_rewrites_tool_written_default_to_goal_model() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("auth.json"), "{}\n").unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            "model = \"astra-6-high\"\nmodel_provider = \"ai\"\n",
        )
        .unwrap();
        write_goal_thread_fixture_db(
            temp.path(),
            &[("t-goal", "gpt-5.6-luna-max")],
            &[("t-goal", "2026-09-21T02:00:00Z", None)],
        );

        let profile = goal_drift_test_profile();
        assert!(align_live_config_model_with_goal_thread(temp.path(), &profile).unwrap());
        let model = apply_and_read_model_config_line(temp.path());
        assert_eq!(model, "\"gpt-5.6-luna-max\"");
    }

    /// Codex 在 UI 选择后回写的 live 值（不属于工具写入集合）必须保留。
    #[test]
    fn align_live_config_preserves_user_written_live_model() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            "model = \"gpt-5.6-sol\"\nmodel_provider = \"ai\"\n",
        )
        .unwrap();
        write_goal_thread_fixture_db(
            temp.path(),
            &[("t-goal", "gpt-5.6-luna-max")],
            &[("t-goal", "2026-09-21T02:00:00Z", None)],
        );

        let profile = goal_drift_test_profile();
        assert!(!align_live_config_model_with_goal_thread(temp.path(), &profile).unwrap());
        let model = apply_and_read_model_config_line(temp.path());
        assert_eq!(model, "\"gpt-5.6-sol\"");
    }

    /// 无未归档目标任务时不改写；live 值已等于目标任务模型时也不改写。
    #[test]
    fn align_live_config_noop_without_goal_or_when_matching() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            "model = \"astra-6-high\"\nmodel_provider = \"ai\"\n",
        )
        .unwrap();
        let profile = goal_drift_test_profile();
        assert!(!align_live_config_model_with_goal_thread(temp.path(), &profile).unwrap());

        write_goal_thread_fixture_db(
            temp.path(),
            &[("t-goal", "astra-6-high")],
            &[("t-goal", "2026-09-21T02:00:00Z", None)],
        );
        assert!(!align_live_config_model_with_goal_thread(temp.path(), &profile).unwrap());
    }

    fn apply_and_read_model_config_line(home: &Path) -> String {
        let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
        config
            .lines()
            .find_map(|line| line.strip_prefix("model = "))
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn upstream_supports_responses_lite_matches_only_chatgpt_host() {
        // 官方登录态下，仅 chatgpt.com 及其子域判 true
        let official = true;
        assert!(upstream_supports_responses_lite(
            Some("https://chatgpt.com/backend-api/codex"),
            official
        ));
        assert!(upstream_supports_responses_lite(
            Some("https://ab.chatgpt.com/backend-api/codex"),
            official
        ));
        assert!(upstream_supports_responses_lite(
            Some("HTTPS://ChatGPT.com"),
            official
        ));
        assert!(upstream_supports_responses_lite(
            Some("https://chatgpt.com:443/backend-api"),
            official
        ));
        assert!(!upstream_supports_responses_lite(
            Some("https://api.openai.com/v1"),
            official
        ));
        assert!(!upstream_supports_responses_lite(
            Some("https://chatgpt.com.evil.example/v1"),
            official
        ));
        assert!(!upstream_supports_responses_lite(
            Some("https://notchatgpt.com/v1"),
            official
        ));
        assert!(!upstream_supports_responses_lite(
            Some("https://relay.example/v1"),
            official
        ));
        // 非官方登录态一律 false
        assert!(!upstream_supports_responses_lite(Some("https://chatgpt.com"), false));
        // URL 缺失/无 scheme 一律 false（安全默认，不猜测）
        assert!(!upstream_supports_responses_lite(None, official));
        assert!(!upstream_supports_responses_lite(Some(""), official));
    }

    #[test]
    fn official_reference_applies_only_the_linked_login_and_rejects_a_missing_reference() {
        use crate::gateway::store::{GatewayPathTestScope, GatewayProvider, GatewayStore};

        let temp = tempfile::tempdir().unwrap();
        let _scope = GatewayPathTestScope::new(temp.path());
        let home = temp.path().join("codex");
        std::fs::create_dir_all(&home).unwrap();
        let auth_path = home.join("auth.json");
        let previous = json!({
            "tokens": {"account_id": "desktop", "access_token": "first"},
            "OPENAI_API_KEY": "previous", "desktop_extra": {"keep": true}
        });
        std::fs::write(&auth_path, previous.to_string()).unwrap();
        let linked = json!({
            "auth_mode": "chatgpt",
            "tokens": {"account_id":"linked", "access_token":"second", "refresh_token":"new"},
            "codex_plus_gateway": true, "pool_extra": true
        });
        let provider = RelayProfile {
            id: "linked-id".into(),
            name: "Linked".into(),
            relay_mode: RelayMode::Official,
            auth_contents: linked.to_string(),
            ..RelayProfile::default()
        };
        GatewayStore::default().update(|gateway| {
            gateway.providers.push(GatewayProvider::new(provider, "login:chatgpt"));
            Ok(())
        }).unwrap();
        let mut profile = RelayProfile {
            id: "official".into(),
            relay_mode: RelayMode::Official,
            official_account_ref: "linked-id".into(),
            ..RelayProfile::default()
        };
        apply_relay_profile_with_preservation(&home, &profile, "", 57321, false).unwrap();
        let written = std::fs::read(&auth_path).unwrap();
        let applied: Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(applied["tokens"], linked["tokens"]);
        assert_eq!(applied["desktop_extra"], previous["desktop_extra"]);
        assert!(applied.get("OPENAI_API_KEY").is_none());
        assert!(applied.get("codex_plus_gateway").is_none());
        assert!(applied.get("pool_extra").is_none());
        let resolved = resolve_relay_profile_for_apply(&profile).unwrap();
        std::fs::write(&auth_path, previous.to_string()).unwrap();
        assert!(verify_referenced_login(&home, &resolved, None).is_err());
        std::fs::write(&auth_path, &written).unwrap();
        GatewayStore::default().update(|gateway| {
            assert!(gateway.set_credential_auth("linked-id", previous.to_string()));
            Ok(())
        }).unwrap();
        assert!(verify_referenced_login(&home, &resolved, None).is_err());
        profile.official_account_ref = "removed".into();
        let error = apply_relay_profile_with_preservation(&home, &profile, "", 57321, false).unwrap_err();
        assert!(error.to_string().contains("重新选择账号"));
        assert_eq!(std::fs::read(&auth_path).unwrap(), written);
    }

    #[test]
    fn pure_api_openai_identity_normalizes_chatgpt_auth_mode_and_last_refresh() {
        let temp = tempfile::tempdir().unwrap();
        let live_auth = json!({
            "auth_mode": "apikey",
            "OPENAI_API_KEY": "old-provider",
            "desktop_extra": 1,
            "tokens": {
                "account_id": "acct-live",
                "access_token": "eyJhbGciOiJub25lIn0.eyJpYXQiOjE3OTM3NTA0MDB9.sig",
                "refresh_token": "rt-live",
                "id_token": "eyJhbGciOiJub25lIn0.eyJzdWIiOiJ1MSJ9.sig"
            }
        });
        std::fs::write(
            temp.path().join("auth.json"),
            serde_json::to_string_pretty(&live_auth).unwrap(),
        )
        .unwrap();

        let profile = RelayProfile {
            id: "codex-gateway".into(),
            relay_mode: RelayMode::PureApi,
            config_contents: "model_provider = \"openai\"\nopenai_base_url = \"http://127.0.0.1:57321/v1\"\n".into(),
            auth_contents: r#"{"OPENAI_API_KEY":"cpx-gw-token"}"#.into(),
            ..RelayProfile::default()
        };
        let merged = pure_api_auth_contents_with_live_login(temp.path(), &profile).unwrap();
        let parsed: Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(parsed["OPENAI_API_KEY"], "cpx-gw-token");
        assert_eq!(parsed["auth_mode"], "chatgpt");
        assert_eq!(parsed["last_refresh"], "2026-11-04T00:00:00.000Z");
        assert_eq!(parsed["tokens"]["account_id"], "acct-live");
        for contents in ["", "  ", "{}"] {
            let mut missing = profile.clone();
            missing.auth_contents = contents.into();
            let merged = pure_api_auth_contents_with_live_login(temp.path(), &missing).unwrap();
            let parsed: Value = serde_json::from_str(&merged).unwrap();
            assert!(parsed.get("OPENAI_API_KEY").is_none());
            assert_eq!(parsed["desktop_extra"], 1);
            assert_eq!(parsed["tokens"], live_auth["tokens"]);
        }
    }
}

pub fn root_key_string(contents: &str, key: &str) -> Option<String> {
    root_key_value(contents, key).map(unquote_toml_string)
}

fn root_key_value<'a>(contents: &'a str, key: &str) -> Option<&'a str> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            return None;
        }
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        let Some((name, value)) = trimmed.split_once('=') else {
            continue;
        };
        if name.trim() == key {
            return Some(value);
        }
    }
    None
}

fn upsert_model_provider_config_with_session_provider(
    contents: &str,
    base_url: &str,
    bearer_token: &str,
    requires_openai_auth: bool,
    session_provider: RelaySessionProvider,
) -> anyhow::Result<String> {
    let mut doc = parse_toml_document(contents)?;
    let provider_id = if session_provider == RelaySessionProvider::Openai {
        RELAY_PROVIDER.to_string()
    } else {
        active_or_default_provider_id(&doc)
    };
    set_provider_id(
        &mut doc,
        if session_provider == RelaySessionProvider::Openai {
            session_provider.as_str()
        } else {
            &provider_id
        },
    );
    update_remote_control_openai_base_url(
        &mut doc,
        session_provider == RelaySessionProvider::Openai,
    );
    for legacy_provider in LEGACY_RELAY_PROVIDERS {
        remove_provider_table(&mut doc, legacy_provider);
    }
    if provider_id != RELAY_PROVIDER {
        remove_provider_table(&mut doc, RELAY_PROVIDER);
    }

    let provider = ensure_provider_table(&mut doc, &provider_id)?;
    provider["name"] = toml_edit::value(provider_id.as_str());
    provider["wire_api"] = toml_edit::value("responses");
    if requires_openai_auth {
        provider["requires_openai_auth"] = toml_edit::value(true);
    }
    provider["base_url"] = toml_edit::value(base_url);
    provider["experimental_bearer_token"] = toml_edit::value(bearer_token);

    Ok(move_model_providers_before_profiles(
        &ensure_trailing_newline(doc.to_string()),
    ))
}

fn remove_root_key(contents: &str, key: &str) -> String {
    if let Some(updated) = remove_root_key_with_toml_edit(contents, key) {
        return updated;
    }
    remove_root_key_line_fallback(contents, key)
}

fn remove_root_key_with_toml_edit(contents: &str, key: &str) -> Option<String> {
    let stripped = contents.trim_start_matches('\u{feff}');
    if stripped.trim().is_empty() {
        return Some(contents.to_string());
    }
    let im_doc = toml_edit::ImDocument::parse(stripped).ok()?;
    let Some(item) = im_doc.get(key) else {
        return Some(contents.to_string());
    };
    if item.is_value()
        && let (Some(key_span), Some(val_span)) = (
            im_doc.as_table().key(key).and_then(|k| k.span()),
            item.span(),
        )
    {
        let bytes = stripped.as_bytes();
        let mut line_start = key_span.start;
        while line_start > 0 && matches!(bytes[line_start - 1], b' ' | b'\t') {
            line_start -= 1;
        }
        let starts_at_line = line_start == 0 || bytes[line_start - 1] == b'\n';

        let mut line_end = val_span.end;
        while line_end < bytes.len() && matches!(bytes[line_end], b' ' | b'\t') {
            line_end += 1;
        }
        if line_end < bytes.len() && bytes[line_end] == b'#' {
            while line_end < bytes.len() && !matches!(bytes[line_end], b'\r' | b'\n') {
                line_end += 1;
            }
        }
        let ends_at_line = if line_end >= bytes.len() {
            true
        } else if bytes[line_end] == b'\r'
            && line_end + 1 < bytes.len()
            && bytes[line_end + 1] == b'\n'
        {
            line_end += 2;
            true
        } else if bytes[line_end] == b'\n' {
            line_end += 1;
            true
        } else {
            false
        };

        if starts_at_line && ends_at_line {
            let candidate = format!("{}{}", &stripped[..line_start], &stripped[line_end..]);
            if toml_edit::ImDocument::parse(candidate.as_str())
                .is_ok_and(|updated| !updated.contains_key(key))
            {
                return Some(candidate);
            }
        }
    }
    let mut doc = parse_toml_document(stripped).ok()?;
    doc.as_table_mut().remove(key);
    Some(doc.to_string())
}

fn remove_root_key_line_fallback(contents: &str, key: &str) -> String {
    let mut lines = Vec::new();
    let mut in_root = true;
    let mut skipping_key = false;
    let mut state = TomlScannerState::default();
    for line in contents.lines() {
        if skipping_key {
            state.advance_line(line);
            if state.is_top_level() {
                skipping_key = false;
            }
            continue;
        }
        let trimmed = line.trim_start();
        if state.is_top_level() && trimmed.starts_with('[') {
            in_root = false;
            lines.push(line.to_string());
            continue;
        }
        if in_root && state.is_top_level() && root_line_key(line) == Some(key) {
            state.advance_line(line);
            if !state.is_top_level() {
                skipping_key = true;
            }
            continue;
        }
        state.advance_line(line);
        lines.push(line.to_string());
    }
    lines.join("\n")
}

fn table_values(contents: &str, table: &str) -> Option<std::collections::HashMap<String, String>> {
    let header = format!("[{table}]");
    let mut in_table = false;
    let mut values = std::collections::HashMap::new();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_table {
                break;
            }
            in_table = trimmed == header;
            continue;
        }
        if !in_table || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            values.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    in_table.then_some(values)
}

fn strip_inline_toml_comment(value: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in value.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return value[..idx].trim_end(),
                _ => {}
            }
        }
    }
    value.trim_end()
}

fn unquote_toml_string(value: &str) -> String {
    let trimmed = value.trim();
    if let Ok(doc) = format!("v = {trimmed}\n").parse::<DocumentMut>()
        && let Some(parsed) = doc.get("v").and_then(Item::as_str)
    {
        return parsed.to_string();
    }
    let cleaned = strip_inline_toml_comment(trimmed).trim();
    cleaned
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .or_else(|| {
            cleaned
                .strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
        })
        .unwrap_or(cleaned)
        .to_string()
}

fn root_line_key(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.starts_with('#') || trimmed.starts_with('[') {
        return None;
    }
    let raw_key = trimmed.split_once('=')?.0.trim();
    if let Some(unquoted) = raw_key
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| raw_key.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
    {
        return Some(unquoted);
    }
    Some(raw_key)
}

#[cfg(test)]
mod window_value_parsing_tests {
    use super::parse_optional_positive_u64;

    #[test]
    fn accepts_plain_digits() {
        assert_eq!(parse_optional_positive_u64("1050000", "上下文大小").unwrap(), Some(1_050_000));
        assert_eq!(parse_optional_positive_u64(" 1050000 ", "上下文大小").unwrap(), Some(1_050_000));
    }

    #[test]
    fn accepts_thousand_separators() {
        // 用户从文档复制 `1,050,000` 时，此前会判整次保存失败（issue #2590）。
        assert_eq!(parse_optional_positive_u64("1,050,000", "上下文大小").unwrap(), Some(1_050_000));
        assert_eq!(parse_optional_positive_u64("1_050_000", "上下文大小").unwrap(), Some(1_050_000));
        assert_eq!(
            parse_optional_positive_u64("1，050，000", "上下文大小").unwrap(),
            Some(1_050_000),
            "全角逗号同样应被接受"
        );
    }

    #[test]
    fn still_rejects_non_numeric_and_zero() {
        assert!(parse_optional_positive_u64("abc", "上下文大小").is_err());
        assert!(parse_optional_positive_u64("0", "上下文大小").is_err());
        assert!(parse_optional_positive_u64("1.05M", "上下文大小").is_err());
        assert_eq!(parse_optional_positive_u64("   ", "上下文大小").unwrap(), None);
    }

    #[test]
    fn separator_position_is_not_validated() {
        // 逗号位置不规范（例如 1,0,5,0）仍按纯数字处理：这个字段的目标是拿到
        // 用户想要的窗口值，不是校验排版。真正的非数字才拒绝。
        assert_eq!(parse_optional_positive_u64("1,0,5,0", "上下文大小").unwrap(), Some(1_050));
    }
}

#[cfg(test)]
mod stale_codex_managed_mcp_tests {
    use super::{mcp_arg_local_path_text, remove_stale_codex_managed_mcp_servers_with, windows_is_absolute};
    use toml_edit::DocumentMut;

    /// 模拟 Windows 文件系统：分隔符等价、大小写不敏感。
    fn windows_fs(existing: &'static [&'static str]) -> impl Fn(&str) -> bool {
        move |path: &str| {
            let key = path.replace('/', "\\").to_ascii_lowercase();
            existing
                .iter()
                .any(|item| item.replace('/', "\\").to_ascii_lowercase() == key)
        }
    }

    const NEW_NODE: &str =
        r"C:\Users\Aqiw\AppData\Local\OpenAI\Codex\runtimes\cua_node\5c41f77a7900391c\bin\node.exe";
    const NEW_CUA_REPL: &str = r"C:\Users\Aqiw\AppData\Local\OpenAI\Codex\runtimes\cua_node\5c41f77a7900391c\bin\node_modules\@oai\cua-repl\bin\cua-repl.mjs";
    const NEW_IMPORT: &str = r"C:\Users\Aqiw\.codex\plugins\cache\openai-bundled\unified-computer-use\26.1027.30824\require-browser-access.mjs";

    fn run(text: &str, existing: &'static [&'static str]) -> String {
        let mut doc: DocumentMut = text.parse().unwrap();
        let exists = windows_fs(existing);
        remove_stale_codex_managed_mcp_servers_with(&mut doc, &windows_is_absolute, &exists);
        doc.to_string()
    }

    #[test]
    fn windows_snapshot_pipe_never_shadows_bundled_or_live_cua() {
        let home = tempfile::tempdir().unwrap();
        let snapshot = format!(
            r#"[mcp_servers.cua_repl]
command = '{NEW_NODE}'
args = ['{NEW_CUA_REPL}']
[mcp_servers.cua_repl.env]
SKY_CUA_NATIVE_PIPE_DIRECTORY = 'old-session'
[mcp_servers.other]
command = 'node'
"#
        );
        // #2583 的文件检查会保留这个仍可启动的运行时，管道不能因此跟着快照写回。
        let existing = run(&snapshot, &[NEW_NODE, NEW_CUA_REPL]);
        assert!(existing.contains("old-session"));
        let mut doc: DocumentMut = existing.parse().unwrap();
        super::discard_snapshot_cua_pipe(&mut doc);
        assert!(!doc.to_string().contains("cua_repl"));

        let render = || super::preserve_live_app_settings(home.path(), &snapshot).unwrap();
        assert!(!render().contains("cua_repl"));
        let config = home.path().join("config.toml");
        std::fs::write(&config, "[features]\ncomputer_use = true\n").unwrap();
        let out = render();
        assert!(!out.contains("cua_repl"), "{out}");
        assert!(out.contains("[mcp_servers.other]"), "{out}");
        assert!(out.contains("computer_use = true"), "{out}");
        std::fs::write(
            config,
            "[mcp_servers.cua_repl]\ncommand = 'node'\n[mcp_servers.cua_repl.env]\nSKY_CUA_NATIVE_PIPE_DIRECTORY = 'current-session'\n",
        )
        .unwrap();
        let out = render();
        assert!(out.contains("current-session"), "{out}");
        assert!(!out.contains("old-session"), "{out}");
    }

    #[test]
    fn windows_snapshot_preserves_custom_cua_and_managed_cua_without_pipe() {
        let no_pipe = format!("[mcp_servers.cua_repl]\ncommand = '{NEW_NODE}'\n");
        let mut doc: DocumentMut = no_pipe.parse().unwrap();
        super::discard_snapshot_cua_pipe(&mut doc);
        assert_eq!(doc.to_string(), no_pipe);

        for (command, pipe, extra) in [
            ("node", "custom", ""),
            (r"C:\tools\node.exe", "custom", ""),
            ("/opt/OpenAI/Codex/runtimes/cua_node/node", "custom", ""),
            (NEW_NODE, "  ", ""),
            (NEW_NODE, "old-session", "enabled = false\n"),
            (NEW_NODE, "old-session", "enabled_tools = ['js_reset']\n"),
        ] {
            let text = format!(
                "[mcp_servers.cua_repl]\ncommand = '{command}'\n{extra}env = {{ SKY_CUA_NATIVE_PIPE_DIRECTORY = '{pipe}' }}\n"
            );
            let mut doc: DocumentMut = text.parse().unwrap();
            super::discard_snapshot_cua_pipe(&mut doc);
            assert_eq!(doc.to_string(), text);
        }
    }

    #[test]
    fn windows_command_case_and_separator_insensitive() {
        // 大小写、正反斜杠不同但指向同一个存在的文件：保留。
        let text = r#"[mcp_servers.cua_repl]
command = 'c:/users/aqiw/appdata/local/openai/codex/runtimes/cua_node/5C41F77A7900391C/bin/NODE.EXE'
"#;
        let out = run(text, &[NEW_NODE]);
        assert!(out.contains("[mcp_servers.cua_repl]"), "{out}");
    }

    #[test]
    fn windows_old_hash_command_removed_with_subtables() {
        let text = r#"[mcp_servers.cua_repl]
command = 'C:\Users\Aqiw\AppData\Local\OpenAI\Codex\runtimes\cua_node\78fb63cda1a9e2b2\bin\node.exe'

[mcp_servers.cua_repl.env]
CODEX_HOME = 'C:\Users\Aqiw\.codex'

[mcp_servers.my_tool]
command = 'C:\tools\missing.exe'
"#;
        let out = run(text, &[NEW_NODE]);
        assert!(!out.contains("cua_repl"), "{out}");
        assert!(!out.contains("78fb63cda1a9e2b2"), "{out}");
        // 用户自己的条目即便指向不存在的程序也不动。
        assert!(out.contains("[mcp_servers.my_tool]"), "{out}");
    }

    #[test]
    fn windows_stale_versioned_plugin_cache_arg_removed() {
        // command 还在，但 args 里 file:///C:/ 形式的插件缓存旧版本路径已经不存在。
        let text = r#"[mcp_servers.cua_repl]
command = 'C:\Users\Aqiw\AppData\Local\OpenAI\Codex\runtimes\cua_node\5c41f77a7900391c\bin\node.exe'
args = ["--import", "file:///C:/Users/Aqiw/.codex/plugins/cache/openai-bundled/unified-computer-use/26.1013.1/require-browser-access.mjs", 'C:\Users\Aqiw\AppData\Local\OpenAI\Codex\runtimes\cua_node\5c41f77a7900391c\bin\node_modules\@oai\cua-repl\bin\cua-repl.mjs']
"#;
        let out = run(text, &[NEW_NODE, NEW_CUA_REPL]);
        assert!(!out.contains("cua_repl"), "{out}");
    }

    #[test]
    fn windows_managed_cua_rejects_a_missing_worker_without_losing_custom_policy() {
        let old_worker = r"C:\Users\test\AppData\Local\OpenAI\Codex\runtimes\cua_node\aaaaaaaaaaaaaaaa\bin\node_repl.exe";
        let config = |command: &str, extra: &str, worker: &str| format!(
            "[mcp_servers.cua_repl]\ncommand = '{command}'\n{extra}[mcp_servers.cua_repl.env]\nCUA_REPL_NODE_REPL_PATH = '{worker}'\n"
        );
        let stale = config(NEW_NODE, "", old_worker);
        assert!(!run(&stale, &[NEW_NODE]).contains("cua_repl"));
        for safe in [
            config("node", "", old_worker),
            config(NEW_NODE, "enabled = false\n", old_worker),
            config(NEW_NODE, "enabled_tools = ['js_reset']\n", old_worker),
            config(NEW_NODE, "", r"C:\custom\node_repl.exe"),
            config(NEW_NODE, "", NEW_NODE),
        ] {
            assert!(run(&safe, &[NEW_NODE]).contains("cua_repl"));
        }
    }

    #[test]
    fn windows_current_plugin_entry_kept() {
        let text = r#"[mcp_servers.cua_repl]
command = 'C:\Users\Aqiw\AppData\Local\OpenAI\Codex\runtimes\cua_node\5c41f77a7900391c\bin\node.exe'
args = ["--import", "file:///C:/Users/Aqiw/.codex/plugins/cache/openai-bundled/unified-computer-use/26.1027.30824/require-browser-access.mjs", 'C:\Users\Aqiw\AppData\Local\OpenAI\Codex\runtimes\cua_node\5c41f77a7900391c\bin\node_modules\@oai\cua-repl\bin\cua-repl.mjs']
"#;
        let out = run(text, &[NEW_NODE, NEW_CUA_REPL, NEW_IMPORT]);
        assert!(out.contains("[mcp_servers.cua_repl]"), "{out}");
    }

    #[test]
    fn non_absolute_command_and_foreign_style_path_are_not_judged() {
        // `node` 这类非绝对路径、以及 Windows 上的 Unix 风格路径都不判断、不删除。
        let text = r#"[mcp_servers.node_repl]
command = "node"
args = ["./server.mjs"]

[mcp_servers.cua_repl]
command = "/opt/codex/cua"
"#;
        let out = run(text, &[]);
        assert!(out.contains("[mcp_servers.node_repl]"), "{out}");
        assert!(out.contains("[mcp_servers.cua_repl]"), "{out}");
    }

    #[test]
    fn arg_path_text_handles_file_uri_and_flag_value() {
        assert_eq!(
            mcp_arg_local_path_text("file:///C:/a/b.mjs").as_deref(),
            Some("C:/a/b.mjs")
        );
        assert_eq!(
            mcp_arg_local_path_text("--import=file:///Users/u/x.mjs").as_deref(),
            Some("/Users/u/x.mjs")
        );
        assert_eq!(mcp_arg_local_path_text("file:///C:/a%20b/x.mjs"), None);
        assert_eq!(mcp_arg_local_path_text("--import").as_deref(), Some("--import"));
    }
}

#[cfg(test)]
mod architectural_hardening_tests {
    use super::*;
    use crate::settings::{
        AggregateRelayMember, AggregateRelayProfile, AggregateRelayStrategy, BackendSettings,
        RelayMode, RelayProfile, RelaySessionProvider,
    };

    #[test]
    fn native_auth_write_guard_is_reentrant_on_same_thread_and_blocks_other_threads() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex-home");
        let other_home = temp.path().join("other-home");

        let outer = native_auth_write_guard(&home).unwrap();
        // 同线程嵌套重入（含 `.` 别名路径）绝不自死锁。
        let inner = native_auth_write_guard(&home.join(".")).unwrap();

        // 另一个 home 不受当前锁阻塞。
        let other_guard = native_auth_write_guard(&other_home).unwrap();
        drop(other_guard);

        // 底层 fs2 文件锁处于持有状态，外部句柄 try_lock_exclusive 应检测到竞争。
        let probe = open_config_lock_file(&canonical_config_lock_key(&home).join(CONFIG_WRITE_LOCK_FILE))
            .unwrap();
        assert!(FileExt::try_lock_exclusive(&probe).is_err());

        // 另一个线程获取同一 home 锁必须等待最外层释放。
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let worker_home = home.clone();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _worker_guard = native_auth_write_guard(&worker_home).unwrap();
            acquired_tx.send(()).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(acquired_rx.recv_timeout(std::time::Duration::from_millis(60)).is_err());

        // 仅释放内层守卫，锁仍被外层持有，工作线程不得提前获得锁。
        drop(inner);
        assert!(acquired_rx.recv_timeout(std::time::Duration::from_millis(60)).is_err());

        // 释放最外层守卫后，工作线程顺利获得锁并退出，之后 probe 也可重新加锁。
        drop(outer);
        acquired_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        worker.join().unwrap();

        FileExt::try_lock_exclusive(&probe).unwrap();
        let _ = FileExt::unlock(&probe);
    }

    #[test]
    fn with_settings_helpers_use_in_memory_settings_instead_of_default_disk_settings() {
        let official_auth = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"acc-mem","refresh_token":"ref-mem","account_id":"acct-mem-01"}}"#;
        let member = RelayProfile {
            id: "member-official".to_string(),
            name: "官方成员".to_string(),
            model: "gpt-5.6-sol".to_string(),
            relay_mode: RelayMode::Official,
            auth_contents: official_auth.to_string(),
            ..RelayProfile::default()
        };
        let memory_member = RelayProfile {
            id: "member-mem".to_string(),
            name: "记忆成员".to_string(),
            model: "deepseek-chat".to_string(),
            base_url: "https://mem.example/v1".to_string(),
            api_key: "sk-mem".to_string(),
            relay_mode: RelayMode::PureApi,
            ..RelayProfile::default()
        };
        let aggregate_profile = RelayProfile {
            id: "agg-in-mem".to_string(),
            name: "内存聚合".to_string(),
            relay_mode: RelayMode::Aggregate,
            base_url: "http://127.0.0.1:57321/v1".to_string(),
            api_key: "sk-agg-proxy".to_string(),
            ..RelayProfile::default()
        };
        let mut settings = BackendSettings::default();
        settings.active_relay_id = "agg-in-mem".to_string();
        settings.active_aggregate_relay_id = "agg-in-mem".to_string();
        settings.relay_profiles = vec![member, memory_member, aggregate_profile.clone()];
        settings.aggregate_relay_profiles = vec![AggregateRelayProfile {
            id: "agg-in-mem".to_string(),
            name: "内存聚合".to_string(),
            session_provider: RelaySessionProvider::Openai,
            model_aggregation_enabled: true,
            sync_default_member_login: true,
            auto_review_relay_id: String::new(),
            memory_relay_id: "member-mem".to_string(),
            memory_extract_model: "deepseek-chat".to_string(),
            memory_consolidation_model: "deepseek-chat".to_string(),
            title_relay_id: String::new(),
            title_model: String::new(),
            strategy: AggregateRelayStrategy::Failover,
            members: vec![
                AggregateRelayMember {
                    relay_id: "member-official".to_string(),
                    weight: 1,
                },
                AggregateRelayMember {
                    relay_id: "member-mem".to_string(),
                    weight: 1,
                },
            ],
            routes: Vec::new(),
            default_relay_id: "member-official".to_string(),
        }];

        // 1. resolve_synced_chatgpt_tokens_with_settings 直接命中内存设置中的官方默认成员。
        let synced = resolve_synced_chatgpt_tokens_with_settings(&aggregate_profile, Some(&settings));
        assert_eq!(synced.as_deref(), Some(official_auth));

        // 2. apply_aggregate_memory_models_to_config_text_with_settings 注入托管记忆模型。
        let with_memory = apply_aggregate_memory_models_to_config_text_with_settings(
            &aggregate_profile,
            "model = \"gpt-5.6-sol\"\n",
            Some(&settings),
        )
        .unwrap();
        assert!(
            with_memory.contains(crate::aggregate_catalog::CODEX_MEMORY_EXTRACT_MODEL),
            "{with_memory}"
        );
        assert!(
            with_memory.contains(crate::aggregate_catalog::CODEX_MEMORY_CONSOLIDATION_MODEL),
            "{with_memory}"
        );

        // 3. complete_relay_profile_config_with_proxy_port_and_settings 读取内存聚合的
        //    session_provider = openai 与 requires_openai_auth = true。
        let completed = complete_relay_profile_config_with_proxy_port_and_settings(
            &aggregate_profile,
            57321,
            Some(&settings),
        )
        .unwrap();
        assert!(completed.contains("model_provider = \"openai\""), "{completed}");
        assert!(completed.contains("requires_openai_auth = true"), "{completed}");

        // 4. 整条 apply_relay_profile_to_home_with_switch_rules_and_settings 链路也完全
        //    基于传入的内存设置写入目录、记忆模型与同步登录。
        let home = tempfile::tempdir().unwrap();
        apply_relay_profile_to_home_with_switch_rules_and_settings(
            home.path(),
            &aggregate_profile,
            "",
            57321,
            Some(&settings),
        )
        .unwrap();
        let live_config = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert!(live_config.contains("model_catalog_json"), "{live_config}");
        assert!(live_config.contains("cpx-memory/extract"), "{live_config}");
        let live_auth = std::fs::read_to_string(home.path().join("auth.json")).unwrap();
        assert!(live_auth.contains("acct-mem-01"), "{live_auth}");
    }

    #[test]
    fn remove_root_key_handles_multiline_strings_arrays_and_malformed_fallback() {
        // 多行基本字符串 + 保留注释与 [profiles.*] 里的同名键。
        let multiline_str = concat!(
            "# keep header comment\n",
            "model_catalog_json = \"\"\"\n",
            "/tmp/line1\n",
            "[not_a_table]\n",
            "\"\"\"\n",
            "keep_root = \"yes\"\n",
            "\n",
            "[profiles.work]\n",
            "model_catalog_json = \"profile-keep\"\n",
        );
        let removed = remove_root_key(multiline_str, "model_catalog_json");
        assert!(parse_toml_document(&removed).is_ok(), "{removed}");
        assert!(removed.contains("# keep header comment"), "{removed}");
        assert!(removed.contains("keep_root = \"yes\""), "{removed}");
        assert!(!removed.contains("/tmp/line1"), "{removed}");
        assert!(removed.contains("model_catalog_json = \"profile-keep\""), "{removed}");

        // 多行数组内含 `[not_a_table]` 也不影响移除后续根键，且移除数组本身会清除所有续行。
        let multiline_array = concat!(
            "tags = [\n",
            "  \"[not_a_table]\",\n",
            "  \"two\",\n",
            "]\n",
            "model = \"gpt-5\"\n",
        );
        let removed_model = remove_root_key(multiline_array, "model");
        assert!(parse_toml_document(&removed_model).is_ok(), "{removed_model}");
        assert!(!removed_model.contains("model ="), "{removed_model}");
        assert!(removed_model.contains("\"[not_a_table]\""), "{removed_model}");

        let removed_tags = remove_root_key(multiline_array, "tags");
        assert!(parse_toml_document(&removed_tags).is_ok(), "{removed_tags}");
        assert!(!removed_tags.contains("tags"), "{removed_tags}");
        assert!(!removed_tags.contains("not_a_table"), "{removed_tags}");
        assert!(removed_tags.contains("model = \"gpt-5\""), "{removed_tags}");

        // 损坏 TOML 回落到增强行扫描器时同样完整移除多行数组根键。
        let malformed = concat!(
            "tags = [\n",
            "  \"a\",\n",
            "  \"b\",\n",
            "]\n",
            "broken = [unclosed\n",
            "keep = \"ok\"\n",
        );
        let fallback = remove_root_key(malformed, "tags");
        assert!(!fallback.contains("tags"), "{fallback}");
        assert!(!fallback.contains("\"a\""), "{fallback}");
        assert!(fallback.contains("keep = \"ok\""), "{fallback}");
    }

    #[test]
    fn move_model_providers_before_profiles_preserves_multiline_values_and_subtables() {
        let input = concat!(
            "# top comment\n",
            "model = \"gpt-5\"\n",
            "\n",
            "[profiles.work]\n",
            "prompt = \"\"\"\n",
            "[model_providers.fake]\n",
            "not a real header\n",
            "\"\"\"\n",
            "model = \"gpt-5-mini\"\n",
            "\n",
            "[model_providers.custom]\n",
            "name = \"custom\"\n",
            "note = \"\"\"\n",
            "[profiles.fake]\n",
            "still inside note\n",
            "\"\"\"\n",
            "base_url = \"https://relay.example/v1\"\n",
            "\n",
            "[model_providers.custom.http_headers]\n",
            "x-custom = \"1\"\n",
            "\n",
            "[model_providers.codex_plus_managed]\n",
            "name = \"managed\"\n",
            "\n",
            "[features]\n",
            "goals = true\n",
        );
        let reordered = move_model_providers_before_profiles(input);
        let doc = parse_toml_document(&reordered).expect("重排后仍必须是合法 TOML");
        assert_eq!(
            doc["profiles"]["work"]["prompt"].as_str().unwrap(),
            "[model_providers.fake]\nnot a real header\n"
        );
        assert_eq!(
            doc["model_providers"]["custom"]["note"].as_str().unwrap(),
            "[profiles.fake]\nstill inside note\n"
        );
        assert_eq!(
            doc["model_providers"]["custom"]["http_headers"]["x-custom"]
                .as_str()
                .unwrap(),
            "1"
        );
        let custom_pos = reordered.find("[model_providers.custom]").unwrap();
        let headers_pos = reordered
            .find("[model_providers.custom.http_headers]")
            .unwrap();
        let managed_pos = reordered
            .find("[model_providers.codex_plus_managed]")
            .unwrap();
        let profile_pos = reordered.find("[profiles.work]").unwrap();
        let features_pos = reordered.find("[features]").unwrap();
        assert!(custom_pos < profile_pos, "{reordered}");
        assert!(headers_pos < profile_pos, "{reordered}");
        assert!(managed_pos < profile_pos, "{reordered}");
        assert!(profile_pos < features_pos, "{reordered}");
        assert!(reordered.contains("# top comment"), "{reordered}");
    }
}
