//! 把 ChatGPT 桌面版接到本地兼容服务上，以及还原。
//!
//! 有两种做法（[`LoginMode`]）：
//! - 内存登录（macOS）：不碰用户的文件，由 [`crate::codex_login_proxy`] 在 Codex++ 启动的那次运行里登录；
//! - 写文件（其余平台，以及 Codex 还开着、暂时不能迁移的老用户）：下面说的都是这一种。
//!
//! 打开时改两处，都先存档：
//! - `config.toml`：加 `chatgpt_base_url`，让桌面的 ChatGPT 后端请求打到兼容服务；
//!   生效的供应商自带凭据时再把它的 `requires_openai_auth` 声明成 true（Codex 只在这时认登录）。
//!   模型请求仍走用户原来的供应商、带它自己的凭据，地址和 token 一律不动。
//! - `auth.json`：写入假的 ChatGPT 登录，保留已有的 API Key。
//!
//! 关掉时按存档还原，只改回动过的键，期间的其它改动保留。

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde_json::{Value, json};
use toml_edit::DocumentMut;

use crate::chatgpt_compat::{self, ACCOUNT_ID};
use crate::gateway::restore::{self, FileStash};
use crate::relay_config::RelayFileChange;

const CONFIG_STASH: &str = "chatgpt-compat-config.json";
const AUTH_STASH: &str = "chatgpt-compat-auth.json";
const PROVIDER_STASH: &str = "chatgpt-compat-provider.json";
const LOGIN_STASHES: [&str; 3] = [PROVIDER_STASH, CONFIG_STASH, AUTH_STASH];

#[derive(Debug, thiserror::Error)]
#[error("本地登录配置存档 {CONFIG_STASH} 缺失，已保留现有文件和其余存档。请恢复存档，或在 config.toml 中将 chatgpt_base_url 改回原值（原先未设置时删除此项），然后重试关闭。")]
pub(crate) struct MissingManagedConfigBackup;

/// 旧版存档只有 before/changed 或 provider/original。保留这些字段，给每一份加上原目录，
/// 即使上次关闭只剩下其中一份，也能独立核验归属。
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginStash<T> {
    codex_home: Option<PathBuf>,
    #[serde(flatten)]
    data: T,
}

fn save_login_stash(home: &Path, name: &str, data: &impl serde::Serialize) -> anyhow::Result<()> {
    restore::save_stash(
        &stash_path(name),
        &LoginStash {
            codex_home: Some(home.canonicalize()?),
            data,
        },
    )
}

fn load_login_stash<T: serde::de::DeserializeOwned>(
    home: &Path,
    name: &'static str,
    legacy: &mut Vec<&'static str>,
) -> anyhow::Result<Option<T>> {
    let Some(text) = restore::read_optional(&stash_path(name))? else {
        return Ok(None);
    };
    let corrupt = || anyhow::anyhow!("本地登录存档 {name} 损坏，已保留存档，请检查后重试。");
    let value: Value = serde_json::from_str(&text).map_err(|_| corrupt())?;
    let required = if name == PROVIDER_STASH {
        ["provider", "original"]
    } else {
        ["before", "changed"]
    };
    if required.iter().any(|field| value.get(field).is_none())
        || value.get("codexHome").is_some_and(Value::is_null)
    {
        return Err(corrupt());
    }
    let stash: LoginStash<T> = serde_json::from_value(value).map_err(|_| corrupt())?;
    if let Some(owner) = stash.codex_home {
        anyhow::ensure!(
            owner == home.canonicalize()?,
            "本地登录存档属于其他 CODEX_HOME，请切回原目录后关闭本地登录。"
        );
    } else {
        legacy.push(name);
    }
    Ok(Some(stash.data))
}

struct LoginBackups {
    config: Option<FileStash>,
    auth: Option<FileStash>,
    provider: Option<ProviderDeclaration>,
}

impl LoginBackups {
    fn load(home: &Path, bind_legacy: bool) -> anyhow::Result<Self> {
        let mut legacy = Vec::new();
        let backups = Self {
            config: load_login_stash(home, CONFIG_STASH, &mut legacy)?,
            auth: load_login_stash(home, AUTH_STASH, &mut legacy)?,
            provider: load_login_stash(home, PROVIDER_STASH, &mut legacy)?,
        };
        if let Some(config) = &backups.config {
            restore::toml_value(config.before.as_deref())?;
            anyhow::ensure!(
                config.changed.len() == 1
                    && config.changed[0].path == ["chatgpt_base_url"]
                    && config.changed[0].written.as_ref().is_some_and(Value::is_string),
                "本地登录配置存档缺少后端地址变更记录。"
            );
        }
        if let Some(auth) = &backups.auth {
            anyhow::ensure!(
                restore::json_value(auth.before.as_deref())?.is_object()
                    && (recorded_token(auth, "account_id") == Some(ACCOUNT_ID)
                        || ["id_token", "access_token"].iter().any(|field| {
                            recorded_token(auth, field).and_then(crate::official_login::jwt_account_id).as_deref()
                                == Some(ACCOUNT_ID)
                        }))
                    && auth.changed.iter().all(|key| match key.path.as_slice() {
                        [name] => matches!(
                            name.as_str(),
                            "auth_mode" | "last_refresh" | "tokens" | "OPENAI_API_KEY"
                        ),
                        [name, _] => name == "tokens",
                        _ => false,
                    }),
                "本地登录认证存档损坏，已保留存档。"
            );
        }
        if let Some(provider) = &backups.provider {
            anyhow::ensure!(
                !provider.provider.trim().is_empty(),
                "本地登录供应商存档损坏，已保留存档。"
            );
        }
        if !legacy.is_empty() {
            // 所有存档都通过格式与归属检查后才能升级旧档。查询状态只读，不能认领存档。
            let live = restore::read_optional(&home.join("auth.json"))?;
            let current = restore::json_value(live.as_deref())?;
            anyhow::ensure!(
                current.get("tokens").is_some_and(Value::is_object)
                    && login_is_local(&current)
                    && backups
                        .auth
                        .as_ref()
                        .is_some_and(|auth| legacy_token_matches(auth, &current)),
                "无法确认旧版本地登录存档所属的 CODEX_HOME，已保留存档，请切回原目录后重试。"
            );
            if bind_legacy {
                if let Some(config) = &backups.config
                    && legacy.contains(&CONFIG_STASH)
                {
                    save_login_stash(home, CONFIG_STASH, config)?;
                }
                if let Some(auth) = &backups.auth
                    && legacy.contains(&AUTH_STASH)
                {
                    save_login_stash(home, AUTH_STASH, auth)?;
                }
                if let Some(provider) = &backups.provider
                    && legacy.contains(&PROVIDER_STASH)
                {
                    save_login_stash(home, PROVIDER_STASH, provider)?;
                }
            }
        }
        Ok(backups)
    }
}

fn recorded_token<'a>(stash: &'a FileStash, field: &str) -> Option<&'a str> {
    stash.changed.iter().find_map(|key| {
        let written = key.written.as_ref()?;
        match key.path.as_slice() {
            [name] if name == "tokens" => written.get(field)?.as_str(),
            [name, child] if name == "tokens" && child == field => written.as_str(),
            _ => None,
        }
    })
}

fn legacy_token_matches(stash: &FileStash, current: &Value) -> bool {
    ["id_token", "access_token"].iter().any(|field| {
        recorded_token(stash, field)
            .is_some_and(|recorded| {
                !recorded.is_empty()
                    && crate::official_login::jwt_account_id(recorded).as_deref() == Some(ACCOUNT_ID)
                    && current["tokens"][*field]
                        .as_str()
                        .is_some_and(|live| {
                            crate::official_login::jwt_account_id(live).as_deref() == Some(ACCOUNT_ID)
                        })
            })
    })
}

/// 虚拟账号怎么登录。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMode {
    /// 只在 Codex++ 启动的那次运行里登录，不写文件。
    Memory,
    /// 写进 `auth.json` / `config.toml`，关掉时按存档还原。
    Files,
}

impl LoginMode {
    /// 现在该用哪一种。以前写进文件的登录要等 Codex 退出后才能清：
    /// 开着时清掉，正在用的界面会立刻变成没登录。
    pub fn current(codex_running: bool) -> Self {
        if !crate::codex_login_proxy::supported() || (codex_running && written()) {
            Self::Files
        } else {
            Self::Memory
        }
    }
}

/// 开关当前是否开着（看实际状态，不看设置里的布尔值）。
pub fn enabled() -> bool {
    written() || crate::codex_login_proxy::active()
}

/// 假登录是否写在用户的文件里（以存档是否存在为准）。
pub fn written() -> bool {
    LOGIN_STASHES
        .iter()
        .any(|name| stash_path(name).try_exists().unwrap_or(true))
}

pub(crate) fn written_for(home: &Path) -> bool {
    if !written() {
        return false;
    }
    let Ok(_guard) = crate::relay_config::native_auth_write_guard(&stash_path("")) else {
        return false;
    };
    LoginBackups::load(home, false).is_ok_and(|storage| storage.config.is_some() && storage.auth.is_some())
}

pub(crate) fn enabled_for(home: &Path) -> bool {
    crate::codex_login_proxy::active_for(home) || written_for(home)
}

/// 假登录归文件管时，别处写 `config.toml` / `auth.json` 不能把它当成「不登录」清掉；
/// 内存登录不在文件里，文件就按「不登录」来写。
pub(crate) fn owns_files(settings: &crate::settings::BackendSettings) -> bool {
    settings.chatgpt_compat_enabled
        && (written_for(&crate::codex_home::default_codex_home_dir())
            || (!written() && !crate::codex_login_proxy::supported()))
}

/// Codex 已经退出、马上要重新启动时调：把老办法写进文件的假登录清掉，改成内存登录。返回是否迁移了。
pub fn migrate_to_memory(home: &Path) -> anyhow::Result<bool> {
    if !crate::codex_login_proxy::supported() || !written() {
        return Ok(false);
    }
    reconcile_with(home, true, LoginMode::Memory)?;
    let _ = crate::diagnostic_log::append_diagnostic_log("chatgpt_compat.migrated_to_memory", json!({}));
    Ok(true)
}

/// 虚拟账号的首页固定进「工作」。Codex 默认停在「聊天」，聊天要真实账号，一发消息就报错；
/// 注入层已把「聊天 / 工作」切换藏起来，以前选过「聊天」的也要改回来。
///
/// Codex 按登录身份分开记这个选择，不影响真实账号。只在 Codex 没运行时调。
pub fn prefer_work_home(home: &Path) -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    let path = home.join(".codex-global-state.sqlite");
    // 全新安装还没有这个库：由 Codex 自己建，下次启动再写。
    if !path.is_file() {
        return Ok(());
    }
    let owner = json!([crate::chatgpt_compat::USER_ID, crate::chatgpt_compat::ACCOUNT_ID]).to_string();
    let owner: String = Sha256::digest(owner.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
    let db = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(std::time::Duration::from_secs(1))?;
    db.execute(
        "INSERT INTO settings (scope, key, value) VALUES (?1, 'home-composer-mode-v1', '\"work\"') \
         ON CONFLICT (scope, key) DO UPDATE SET value = excluded.value",
        [format!("electron-owner-atoms:{owner}")],
    )?;
    Ok(())
}

/// 打开：写入假登录和指向兼容服务的后端地址。
///
/// 已经开着时也会补写：切换供应商会去掉 `chatgpt_base_url`、改写 `auth.json`，
/// 补写只动缺了的键；期间有新的真实登录时，改用它作为关闭时的恢复点。
pub fn enable(home: &Path) -> anyhow::Result<()> {
    let _guard = crate::relay_config::reentrant_official_native_auth_write_guard(home)?;
    let _home_guard = crate::relay_config::native_auth_write_guard(home)?;
    let _stash_guard = crate::relay_config::native_auth_write_guard(&stash_path(""))?;
    let backups = LoginBackups::load(home, true)?;
    let live_auth = restore::read_optional(&home.join("auth.json"))?;
    let auth_value = restore::json_value(live_auth.as_deref())?;
    anyhow::ensure!(auth_value.is_object(), "auth.json 必须是 JSON 对象。");
    let outcome = write_config(home, backups.config, backups.provider.as_ref())?;
    write_auth(home, backups.auth, live_auth, auth_value)?;
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "chatgpt_compat.enabled",
        json!({
            "account": ACCOUNT_ID,
            "provider": outcome.provider,
            "requires_openai_auth": outcome.requires_openai_auth,
            "has_own_auth": outcome.has_own_auth,
            "stash_ready": outcome.stash_ready,
        }),
    );
    Ok(())
}

/// 关掉：按存档还原配置和登录。内存登录没写过文件，只关开关。
pub fn disable(home: &Path) -> anyhow::Result<()> {
    crate::codex_login_proxy::deactivate()?;
    if !written() {
        return Ok(());
    }
    restore_written(home)
}

fn restore_written(home: &Path) -> anyhow::Result<()> {
    restore_written_tracking(home, &mut Vec::new())
}

fn restore_written_tracking(home: &Path, changes: &mut Vec<RelayFileChange>) -> anyhow::Result<()> {
    let _guard = crate::relay_config::reentrant_official_native_auth_write_guard(home)?;
    let _home_guard = crate::relay_config::native_auth_write_guard(home)?;
    let _stash_guard = crate::relay_config::native_auth_write_guard(&stash_path(""))?;
    let backups = LoginBackups::load(home, true)?;
    // 先校验两份文件和全部存档，失败可重试。全部写回成功后才清理存档。
    let config_path = home.join("config.toml");
    let auth_path = home.join("auth.json");
    let live_config = restore::read_optional(&config_path)?;
    if backups.config.is_none() {
        let current = restore::toml_value(live_config.as_deref())?;
        if let Some(address) = current.get("chatgpt_base_url").and_then(Value::as_str)
            && address.trim().trim_end_matches('/')
                .eq_ignore_ascii_case(backend_url().trim_end_matches('/'))
        {
            return Err(MissingManagedConfigBackup.into());
        }
    }
    let live_auth = restore::read_optional(&auth_path)?;
    let mut config = live_config.clone();
    if let Some(provider) = backups.provider {
        restore_provider_declaration(&mut config, &provider)?;
    }
    if let Some(stash) = backups.config {
        let current = restore::toml_value(config.as_deref())?;
        let managed = &stash.changed[0];
        if current.get("chatgpt_base_url").is_none()
            || current.get("chatgpt_base_url") == managed.written.as_ref()
        {
            config = restore::restore_toml(stash.before.as_deref(), config.as_deref(), &stash.paths())?;
        }
    }
    let auth = if let Some(stash) = backups.auth {
        if live_auth.is_none() {
            // 文件整体丢失时，未被虚拟登录改动的 API Key 和其他字段也只能从原文恢复。
            stash.before
        } else {
            let current = restore::json_value(live_auth.as_deref())?;
            anyhow::ensure!(
                current.is_object(),
                "auth.json 必须是 JSON 对象，已保留本地登录存档。"
            );
            let local = login_is_local(&current);
            if !local {
                keep_previous_login(home, &stash, &current)?;
            }
            restore::restore_json(
                stash.before.as_deref(),
                live_auth.as_deref(),
                &auth_keys_to_restore(&stash.changed),
                |key, _, now| keep_auth_key(key, local, now),
            )?
        }
    } else {
        let current = restore::json_value(live_auth.as_deref())?;
        anyhow::ensure!(
            !current.get("tokens").is_some_and(chatgpt_compat::is_local_login_tokens),
            "本地登录认证存档缺失，已保留现有文件和其余存档。"
        );
        live_auth.clone()
    };
    for (path, live, restored) in [(&config_path, live_config, config), (&auth_path, live_auth, auth)] {
        if restored != live {
            anyhow::ensure!(
                restore::read_optional(path)? == live,
                "{} 已被其他程序修改，已保留本地登录存档，请重试。",
                path.display()
            );
            restore::write_or_remove(path, restored.as_deref())?;
            changes.push(RelayFileChange {
                path: path.clone(),
                before: live.map(String::into_bytes),
                written: restored.map(String::into_bytes),
            });
        }
    }
    for name in LOGIN_STASHES {
        let path = stash_path(name);
        let Some(before) = restore::read_optional(&path)? else { continue };
        std::fs::remove_file(&path)
            .with_context(|| format!("清理本地登录存档 {name} 失败，请重试"))?;
        changes.push(RelayFileChange { path, before: Some(before.into_bytes()), written: None });
    }
    let _ = crate::diagnostic_log::append_diagnostic_log("chatgpt_compat.disabled", json!({}));
    Ok(())
}

/// 按设置对齐：开着但还没写入时写入，关了但仍有存档时还原。
///
/// 当前生效的是内置 `openai` 供应商时（官方登录或 `auth.json` 里的 API Key），模型请求要用
/// `auth.json` 里的登录，换成假登录就发不出去：这时不写，已写的还原，并返回原因。
pub fn reconcile(home: &Path, enabled_in_settings: bool, codex_running: bool) -> anyhow::Result<()> {
    reconcile_with(home, enabled_in_settings, LoginMode::current(codex_running))
}

pub fn reconcile_with(home: &Path, enabled_in_settings: bool, mode: LoginMode) -> anyhow::Result<()> {
    if enabled_in_settings && !uses_custom_provider(home)? {
        if enabled() {
            disable(home)?;
        }
        anyhow::bail!(
            "当前用的是内置 OpenAI 供应商（官方登录或 auth.json 里的 API Key），换成本地登录后模型会连不上；先切到 API Key 供应商或本地服务再开"
        );
    }
    if enabled_in_settings {
        match mode {
            LoginMode::Memory => {
                if written() {
                    restore_written(home)?;
                }
                crate::codex_login_proxy::activate(home)
            }
            LoginMode::Files => {
                crate::codex_login_proxy::deactivate()?;
                enable(home)
            }
        }
    } else if enabled() {
        disable(home)
    } else {
        Ok(())
    }
}

/// 写 ChatGPT 账号登录之前先调：假登录还在 `auth.json` 里就按存档还原，
/// 免得两边写登录凭证时互相覆盖（真账号写进去后又被假登录盖掉，或假登录被当成旧登录保存）。
pub fn release(home: &Path) -> anyhow::Result<()> {
    if enabled() { disable(home) } else { Ok(()) }
}

/// 切换原生身份要先读到真实登录。选择失败时按实际写入版本恢复虚拟登录和存档，
/// 避免账号在预检后被删除或刷新时只恢复开关，留下已拆除的文件式登录。
pub fn with_released_login(
    home: &Path,
    select: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let _guard = crate::relay_config::reentrant_native_auth_selection_guard(home)?;
    let memory = crate::codex_login_proxy::active_for(home);
    let mut changes = Vec::new();
    let result = (|| {
        if memory {
            crate::codex_login_proxy::deactivate()?;
        }
        if written() {
            restore_written_tracking(home, &mut changes)?;
        }
        select()
    })();
    if let Err(error) = result {
        if !changes.is_empty() {
            let _home_guard = crate::relay_config::native_auth_write_guard(home)?;
            let _stash_guard = crate::relay_config::native_auth_write_guard(&stash_path(""))?;
            let mut failures = Vec::new();
            for change in changes.iter().rev() {
                if let Err(restore_error) = change.restore() {
                    failures.push(format!("{}：{restore_error}", change.path.display()));
                }
            }
            anyhow::ensure!(
                failures.is_empty(),
                "切换登录失败：{error}；恢复部分文件失败：{}",
                failures.join("；")
            );
        }
        if memory {
            crate::codex_login_proxy::activate(home).context("恢复内存登录失败")?;
        }
        return Err(error);
    }
    Ok(())
}

/// 换供应商后本地账号用不了了（切到官方登录 / 内置 OpenAI 供应商）：还原假登录，设置里的「本地账号」
/// 退回「不登录」，免得一直挂着一个生效不了的选择。返回是否退回了，调用方据此提示用户。
pub fn fall_back_when_blocked(home: &Path, store: &crate::settings::SettingsStore) -> anyhow::Result<bool> {
    let mut settings = store.load()?;
    if !settings.chatgpt_compat_enabled {
        return Ok(false);
    }
    let on_gateway = settings.active_relay_id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
        && crate::gateway::store::GatewayStore::default()
            .load()
            .ok()
            .and_then(|gateway| gateway.binding(&crate::tools::ToolId::Codex).map(|binding| binding.enabled))
            .unwrap_or(false);
    if local_login_blocker(home, on_gateway)?.is_none() {
        return Ok(false);
    }
    release(home)?;
    settings.chatgpt_compat_enabled = false;
    // 不是用户自己关的：之后切回纯 API 时照原样打开。
    settings.chatgpt_compat_restore = true;
    store.save(&settings)?;
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "chatgpt_compat.fell_back",
        json!({ "activeRelayId": settings.active_relay_id }),
    );
    Ok(true)
}

/// 「解锁更多入口」被关掉时给用户看的一句话。
pub const FELL_BACK_NOTICE: &str = "现在的供应商要用真实登录，「解锁更多入口」用不了，已自动关闭。";

/// 「虚拟账号」当前能不能用：经本地服务时总能用（不登录时网关供应商自带凭据）；
/// 直连时只有自带凭据的自定义供应商能用，内置 OpenAI / 官方登录供应商不行。
pub fn local_login_blocker(home: &Path, on_gateway: bool) -> anyhow::Result<Option<&'static str>> {
    if on_gateway || uses_custom_provider(home)? {
        return Ok(None);
    }
    Ok(Some("当前用的是官方登录或内置 OpenAI 供应商，模型请求要用真实登录；切到 API Key 供应商或本地服务后才能解锁更多入口"))
}

/// 供应商表是否通过 `http_headers` / `env_http_headers` 自带了鉴权请求头。
fn is_auth_header_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "authorization" | "x-api-key" | "api-key" | "x-goog-api-key"
    )
}

fn json_provider_has_own_key(table: &Value) -> bool {
    if ["experimental_bearer_token", "env_key"].iter().any(|key| {
        table
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    }) {
        return true;
    }
    ["http_headers", "env_http_headers"].iter().any(|section| {
        table
            .get(*section)
            .and_then(Value::as_object)
            .is_some_and(|headers| {
                headers.iter().any(|(name, value)| {
                    is_auth_header_name(name)
                        && value
                            .as_str()
                            .is_some_and(|text| !text.trim().is_empty())
                })
            })
    })
}

fn toml_provider_has_own_key(table: &toml_edit::Item) -> bool {
    if ["experimental_bearer_token", "env_key"].iter().any(|key| {
        table
            .get(*key)
            .and_then(toml_edit::Item::as_str)
            .is_some_and(|value| !value.trim().is_empty())
    }) {
        return true;
    }
    ["http_headers", "env_http_headers"].iter().any(|section| {
        table
            .get(*section)
            .and_then(toml_edit::Item::as_table_like)
            .is_some_and(|headers| {
                headers.iter().any(|(name, value)| {
                    is_auth_header_name(name)
                        && value
                            .as_str()
                            .is_some_and(|text| !text.trim().is_empty())
                })
            })
    })
}

/// 生效的 `model_provider` 是不是自带凭据的自定义供应商（不读 `auth.json` 里的登录发模型请求）。
///
/// `requires_openai_auth = true` 又没有 `experimental_bearer_token` / `env_key` / 鉴权请求头的供应商会拿
/// `auth.json` 的登录当凭据，换成假登录后同样发不出去，也算不上。
pub(crate) fn uses_custom_provider(home: &Path) -> anyhow::Result<bool> {
    let text = restore::read_optional(&home.join("config.toml"))?;
    uses_custom_provider_text(text.as_deref())
}

fn uses_custom_provider_text(text: Option<&str>) -> anyhow::Result<bool> {
    let value = restore::toml_value(text)?;
    let Some(provider) = value
        .get("model_provider")
        .and_then(Value::as_str)
        .filter(|provider| !provider.trim().is_empty() && *provider != "openai")
    else {
        return Ok(false);
    };
    let table = value
        .get("model_providers")
        .and_then(|providers| providers.get(provider));
    let needs_login = table
        .and_then(|table| table.get("requires_openai_auth"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_own_key = table.is_some_and(json_provider_has_own_key);
    Ok(!needs_login || has_own_key)
}

/// 目标 `config.toml` 文本是否允许叠加虚拟账号（非内置 `openai` 且自带凭据或无需 OpenAI 登录）。
pub(crate) fn config_supports_local_login(config_contents: &str) -> bool {
    uses_custom_provider_text(Some(config_contents)).unwrap_or(false)
}

/// `auth.json` 文本当前是否承载本地虚拟账号假登录。
pub(crate) fn auth_has_local_login(auth_contents: &str) -> bool {
    serde_json::from_str::<Value>(auth_contents)
        .ok()
        .is_some_and(|auth| {
            auth.get("tokens")
                .is_some_and(chatgpt_compat::is_local_login_tokens)
        })
}

/// 写入默认 `codex_home/config.toml` 前的虚拟账号投影（#3807）：
/// 虚拟账号已激活且目标配置支持虚拟账号时，在落盘前一次性叠加上 `chatgpt_base_url` 与
/// `requires_openai_auth = true`，避免网关刷新或直连切换先写出无虚拟账号的中间态触发 Codex 刷新掉登录。
pub(crate) fn project_config_contents(home: &Path, config_contents: &str) -> anyhow::Result<String> {
    if !written() || !config_supports_local_login(config_contents) {
        return Ok(config_contents.to_string());
    }
    let _stash_guard = crate::relay_config::native_auth_write_guard(&stash_path(""))?;
    let backups = LoginBackups::load(home, true)?;
    if backups.config.is_none() || backups.auth.is_none() {
        return Ok(config_contents.to_string());
    }
    let Ok(mut doc) = config_contents.parse::<DocumentMut>() else {
        return Ok(config_contents.to_string());
    };
    doc["chatgpt_base_url"] = toml_edit::value(backend_url());
    if let Some((provider, original)) = provider_needing_login_declaration(&doc) {
        save_provider_declaration(home, backups.provider.as_ref(), &provider, original)?;
        doc["model_providers"][provider.as_str()]["requires_openai_auth"] = toml_edit::value(true);
    }
    let mut rendered = doc.to_string();
    if config_contents.ends_with('\n') && !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    Ok(rendered)
}

/// 配置里自带凭据的供应商：声明成认登录后，模型请求仍带它自己的凭据。
pub(crate) fn providers_with_own_key(config_contents: &str) -> Vec<String> {
    let Ok(doc) = config_contents.parse::<DocumentMut>() else {
        return Vec::new();
    };
    doc.get("model_providers")
        .and_then(toml_edit::Item::as_table_like)
        .map(|providers| {
            providers
                .iter()
                .filter(|(id, table)| *id != "openai" && toml_provider_has_own_key(table))
                .map(|(id, _)| id.to_string())
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn backend_url() -> String {
    format!("https://localhost:{}/backend-api/", chatgpt_compat::PORT)
}

struct WriteConfigOutcome {
    provider: Option<String>,
    requires_openai_auth: Option<bool>,
    has_own_auth: bool,
    stash_ready: bool,
}

impl WriteConfigOutcome {
    fn from_doc(doc: &DocumentMut, stash_ready: bool) -> Self {
        let provider = doc
            .get("model_provider")
            .and_then(toml_edit::Item::as_str)
            .filter(|provider| !provider.trim().is_empty())
            .map(str::to_string);
        let table = provider.as_deref().and_then(|id| {
            doc.get("model_providers")
                .and_then(|providers| providers.get(id))
        });
        let requires_openai_auth = table
            .and_then(|table| table.get("requires_openai_auth"))
            .and_then(toml_edit::Item::as_bool);
        let has_own_auth = table.is_some_and(toml_provider_has_own_key);
        Self {
            provider,
            requires_openai_auth,
            has_own_auth,
            stash_ready,
        }
    }
}

fn write_config(
    home: &Path,
    existing: Option<FileStash>,
    declaration: Option<&ProviderDeclaration>,
) -> anyhow::Result<WriteConfigOutcome> {
    let path = home.join("config.toml");
    let live = restore::read_optional(&path)?;
    let mut doc = restore::parse_toml("config.toml", live.as_deref().unwrap_or(""))?;
    let base_url_written =
        doc.get("chatgpt_base_url").and_then(|item| item.as_str()) == Some(backend_url().as_str());
    let stash_file = stash_path(CONFIG_STASH);
    let stash_exists = existing.is_some();
    let declare = provider_needing_login_declaration(&doc);
    if base_url_written && stash_exists && declare.is_none() {
        return Ok(WriteConfigOutcome::from_doc(&doc, true));
    }
    if !base_url_written || !stash_exists {
        // 后端地址走两层存档，关掉时按存档还原；若 config.toml 已有地址但存档丢失
        // （例如缓存清理或跨目录恢复后残留），补建存档避免 enabled() 返回 false 导致启动环境变量被静默跳过。
        let stash_before = if base_url_written && !stash_exists {
            let mut cleaned = doc.clone();
            cleaned.remove("chatgpt_base_url");
            Some(cleaned.to_string())
        } else {
            live.clone()
        };
        doc["chatgpt_base_url"] = toml_edit::value(backend_url());
        let after = doc.to_string();
        let mut stash = existing.unwrap_or_else(|| FileStash::new(stash_before.clone()));
        stash.record_write(
            &restore::toml_value(stash_before.as_deref())?,
            &restore::toml_value(Some(&after))?,
        );
        // 先存档再写文件：写到一半退出时，还原仍知道接入前的原文。
        save_login_stash(home, CONFIG_STASH, &stash)?;
    }
    let need_write = !base_url_written || declare.is_some();
    if let Some((provider, original)) = declare {
        // 供应商声明要 OpenAI 登录：不另外存进两层存档（那会按 `model_providers.<id>` 整张表还原，
        // 把这期间网关改过的地址、token 一起退回去），原值单独记，关掉时只还原这一个键。
        save_provider_declaration(home, declaration, &provider, original)?;
        doc["model_providers"][provider.as_str()]["requires_openai_auth"] = toml_edit::value(true);
    }
    if need_write {
        let after = doc.to_string();
        anyhow::ensure!(restore::read_optional(&path)? == live, "config.toml 已被其他程序修改，请重试。");
        crate::settings::atomic_write_secret(&path, after.as_bytes())
            .with_context(|| format!("写 {} 失败", path.display()))?;
    }
    Ok(WriteConfigOutcome::from_doc(&doc, stash_file.exists()))
}

/// 生效的供应商没有声明要 OpenAI 登录、但自带凭据时，返回它的 id 和这一项原来的值。
///
/// Codex 只在供应商声明 `requires_openai_auth = true` 时才认 `auth.json` 里的登录
/// （`account/read` 才去问后端）；声明成 false 时一律当没登录，ChatGPT 专属入口不出来。
/// 自带 `experimental_bearer_token` / `env_key` 或鉴权请求头的供应商声明成 true 后，
/// 模型请求仍带它自己的凭据，所以只改这一项。没有自带凭据的不改：那样模型请求会改拿假登录发出去。
fn provider_needing_login_declaration(doc: &DocumentMut) -> Option<(String, Option<bool>)> {
    let provider = doc
        .get("model_provider")
        .and_then(toml_edit::Item::as_str)
        .filter(|provider| !provider.trim().is_empty() && *provider != "openai")?
        .to_string();
    let table = doc
        .get("model_providers")
        .and_then(|providers| providers.get(&provider))?;
    let has_own_key = toml_provider_has_own_key(table);
    let current = table
        .get("requires_openai_auth")
        .and_then(toml_edit::Item::as_bool);
    (has_own_key && current != Some(true)).then_some((provider, current))
}

/// 打开本地账号时改过的供应商声明：哪家供应商、`requires_openai_auth` 原来的值（没写过为 None）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct ProviderDeclaration {
    provider: String,
    original: Option<bool>,
}

fn save_provider_declaration(
    home: &Path,
    known: Option<&ProviderDeclaration>,
    provider: &str,
    original: Option<bool>,
) -> anyhow::Result<()> {
    // 同一家供应商已经记过原值：保留最早那份（中途被网关改回 false 再补写时，原值仍是接入前的）。
    if known.is_some_and(|known| known.provider == provider) {
        return Ok(());
    }
    save_login_stash(
        home,
        PROVIDER_STASH,
        &ProviderDeclaration {
            provider: provider.to_string(),
            original,
        },
    )
}

/// 关掉本地账号时还原供应商声明：还是那家供应商、值还是我们写的 true 时才改回原值；
/// 这期间换了供应商或被别处改过就不动。
fn restore_provider_declaration(
    config: &mut Option<String>,
    declaration: &ProviderDeclaration,
) -> anyhow::Result<()> {
    if let Some(live) = config {
        let mut doc = restore::parse_toml("config.toml", live)?;
        let still_ours = doc.get("model_provider").and_then(toml_edit::Item::as_str)
            == Some(declaration.provider.as_str())
            && doc
                .get("model_providers")
                .and_then(|providers| providers.get(&declaration.provider))
                .and_then(|table| table.get("requires_openai_auth"))
                .and_then(toml_edit::Item::as_bool)
                == Some(true);
        if still_ours {
            let table = &mut doc["model_providers"][declaration.provider.as_str()];
            match declaration.original {
                Some(original) => table["requires_openai_auth"] = toml_edit::value(original),
                None => {
                    if let Some(table) = table.as_table_like_mut() {
                        table.remove("requires_openai_auth");
                    }
                }
            }
            *live = doc.to_string();
        }
    }
    Ok(())
}

fn write_auth(
    home: &Path,
    existing: Option<FileStash>,
    live: Option<String>,
    live_value: Value,
) -> anyhow::Result<()> {
    let path = home.join("auth.json");
    anyhow::ensure!(
        restore::read_optional(&path)? == live,
        "auth.json 已被其他程序修改，请重试。"
    );
    if existing.is_some()
        && live_value.pointer("/tokens/account_id").and_then(Value::as_str) == Some(ACCOUNT_ID)
        && live_value.get("auth_mode").and_then(Value::as_str) == Some("chatgpt")
        && live_value
            .pointer("/tokens/id_token")
            .and_then(Value::as_str)
            .is_some_and(chatgpt_compat::token_matches_profile)
    {
        return Ok(());
    }
    let after = chatgpt_compat::fake_auth_json(live.as_deref());
    // 旧登录存档丢失时，虚拟身份本身不能当成待恢复的真实登录。
    let mut before = live_value;
    let mut original = live.clone();
    if existing.is_none() && before.get("tokens").is_some_and(chatgpt_compat::is_local_login_tokens) {
        if let Some(object) = before.as_object_mut() {
            for name in ["tokens", "auth_mode", "last_refresh"] {
                object.remove(name);
            }
        }
        original = Some(serde_json::to_string_pretty(&before)?);
    }
    // 虚拟登录期间 Codex 可能刚完成真实登录或刷新。必须先持久化这次登录，
    // 否则复用旧存档只会更新 changed，关闭时会把旧凭据盖回去。
    let mut stash = match existing {
        Some(stash) if login_is_local(&before) => stash,
        Some(stash) => {
            keep_previous_login(home, &stash, &before)?;
            FileStash::new(original)
        }
        None => FileStash::new(original),
    };
    stash.record_write(&before, &restore::json_value(Some(&after))?);
    save_login_stash(home, AUTH_STASH, &stash)?;
    anyhow::ensure!(
        restore::read_optional(&path)? == live,
        "auth.json 已被其他程序修改，请重试。"
    );
    crate::settings::atomic_write_secret(&path, after.as_bytes())
        .with_context(|| format!("写 {} 失败", path.display()))?;
    Ok(())
}

/// 两次真实登录之间发生了换号。用原目录的私有备份保留旧登录，只归档 OAuth 字段，
/// 避免把其他目录的账号导入主账号池，或把旧供应商的 Key 放进新登录。
fn keep_previous_login(home: &Path, stash: &FileStash, current: &Value) -> anyhow::Result<()> {
    let Some(previous) = stash.before.as_deref() else {
        return Ok(());
    };
    if crate::official_login::official_login_from_auth_contents(previous).is_none()
        || crate::native_auth::same_credential_generation(previous, &current.to_string())
    {
        return Ok(());
    }
    let login = crate::native_auth::merge_selected_auth("{}", Some(previous))?;
    crate::relay_config::create_live_backup(home, None, Some(login.as_bytes()))
        .context("保存原有 ChatGPT 登录失败，已保留本地登录存档")?;
    Ok(())
}

/// 登录相关的键按顶层整体还原：存档按两层记了 `tokens.access_token` 这样的子键，
/// 而 Codex 刷新 token 时会整块改写 `tokens`，逐个子键还原会留下半个登录。
fn auth_keys_to_restore(changed: &[restore::ChangedKey]) -> Vec<restore::ChangedKey> {
    let keys = ["tokens", "last_refresh", "auth_mode"];
    let mut out = changed
        .iter()
        .filter(|key| !key.path.first().is_some_and(|name| keys.contains(&name.as_str())))
        .cloned()
        .collect::<Vec<_>>();
    // Codex 刷新时也可能改写接入时碰巧相同的 auth_mode 等字段。
    out.extend(keys.map(|name| restore::ChangedKey {
        path: vec![name.to_string()],
        written: None,
    }));
    out
}

/// 还原 `auth.json` 时哪些键保留当前值。
///
/// 登录相关的键（`tokens` / `last_refresh` / `auth_mode`）看当前登录是不是还是本地假账号：
/// 开着期间 Codex 会自己刷新 token、改写这几项，不能当成用户改的；只有换成了真实登录才保留。
/// 其它键（如 API Key）开着期间被改过就保留。
fn keep_auth_key(key: &restore::ChangedKey, local: bool, current: &Value) -> bool {
    match key.path.first().map(String::as_str) {
        Some("tokens" | "last_refresh" | "auth_mode") => !local,
        _ => restore::value_at(current, &key.path) != key.written.as_ref(),
    }
}

/// 当前登录是不是本地假账号（或者已经没有登录）。
fn login_is_local(auth: &Value) -> bool {
    auth.get("tokens")
        .filter(|tokens| tokens.is_object())
        .is_none_or(|tokens| {
            tokens.as_object().is_some_and(|values| values.is_empty())
                || chatgpt_compat::is_local_login_tokens(tokens)
        })
}

fn stash_path(name: &str) -> std::path::PathBuf {
    crate::paths::default_app_state_dir()
        .join("backups")
        .join(name)
}

/// 假登录里的账号 id，给测试和诊断用。
pub fn account_id() -> &'static str {
    ACCOUNT_ID
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 存档落在状态目录，测试必须换一个临时目录，不能写到用户的真实目录。
    struct StateGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        _dir: tempfile::TempDir,
        previous: Option<std::ffi::OsString>,
    }

    impl StateGuard {
        fn new() -> Self {
            let lock = crate::paths::settings_path_test_guard();
            let dir = tempfile::tempdir().unwrap();
            let previous = std::env::var_os(crate::paths::STATE_DIR_ENV);
            unsafe { std::env::set_var(crate::paths::STATE_DIR_ENV, dir.path()) };
            Self { _lock: lock, _dir: dir, previous }
        }
    }

    impl Drop for StateGuard {
        fn drop(&mut self) {
            unsafe {
                match self.previous.take() {
                    Some(previous) => std::env::set_var(crate::paths::STATE_DIR_ENV, previous),
                    None => std::env::remove_var(crate::paths::STATE_DIR_ENV),
                }
            }
        }
    }

    fn home() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    const SAVED_AUTH: &str = r#"{"auth_mode":"chatgpt","tokens":{"account_id":"saved"},"last_refresh":"before"}"#;

    fn enable_files(home: &Path) {
        std::fs::write(home.join("config.toml"), "model_provider = 'custom'\n").unwrap();
        std::fs::write(home.join("auth.json"), SAVED_AUTH).unwrap();
        reconcile_with(home, true, LoginMode::Files).unwrap();
    }

    #[test]
    fn file_login_cannot_be_applied_or_restored_across_homes() {
        let _state = StateGuard::new();
        let original = home();
        let other = home();
        enable_files(original.path());
        assert!(disable(other.path()).is_err());
        assert!(enable(other.path()).is_err());
        assert!(!written_for(other.path()));
        assert!(!other.path().join("auth.json").exists());
        assert!(!other.path().join("config.toml").exists());
        assert!(written_for(original.path()));
        disable(&original.path().join(".")).unwrap();
        assert_eq!(
            std::fs::read_to_string(original.path().join("auth.json")).unwrap(),
            SAVED_AUTH
        );
        assert!(!written());
    }

    #[test]
    fn unbound_legacy_auth_stash_is_only_restored_over_a_local_login() {
        let _state = StateGuard::new();
        let original = home();
        let other = home();
        enable_files(original.path());
        std::fs::remove_file(stash_path(CONFIG_STASH)).unwrap();
        let legacy = restore::load_stash::<FileStash>(&stash_path(AUTH_STASH)).unwrap();
        restore::save_stash(&stash_path(AUTH_STASH), &legacy).unwrap();
        assert!(written());
        assert!(release(other.path()).is_err());
        assert!(!other.path().join("auth.json").exists());
        assert!(written());
        std::fs::write(original.path().join("config.toml"), "model_provider = 'custom'\n").unwrap();
        release(original.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(original.path().join("auth.json")).unwrap(),
            SAVED_AUTH
        );
        assert!(!written());
    }

    #[test]
    fn missing_config_stash_keeps_managed_files_and_can_be_retried() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        enable_files(home);
        let auth = std::fs::read(home.join("auth.json")).unwrap();
        let config = std::fs::read(home.join("config.toml")).unwrap();
        let auth_stash = std::fs::read(stash_path(AUTH_STASH)).unwrap();
        let config_stash = std::fs::read(stash_path(CONFIG_STASH)).unwrap();
        std::fs::remove_file(stash_path(CONFIG_STASH)).unwrap();
        let error = reconcile_with(home, false, LoginMode::Files).unwrap_err();
        assert!(error.is::<MissingManagedConfigBackup>());
        assert_eq!(std::fs::read(home.join("auth.json")).unwrap(), auth);
        assert_eq!(std::fs::read(home.join("config.toml")).unwrap(), config);
        assert_eq!(std::fs::read(stash_path(AUTH_STASH)).unwrap(), auth_stash);
        std::fs::write(stash_path(CONFIG_STASH), config_stash).unwrap();
        disable(home).unwrap();
        assert!(!written());
        assert_eq!(std::fs::read_to_string(home.join("auth.json")).unwrap(), SAVED_AUTH);
        let restored = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(!restored.contains("chatgpt_base_url"));
    }

    #[test]
    fn failed_selection_restores_file_login_and_all_recovery_points() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        std::fs::write(
            home.join("config.toml"),
            "model_provider = 'custom'\n[model_providers.custom]\nenv_key = 'FIXTURE'\nrequires_openai_auth = false\n",
        ).unwrap();
        std::fs::write(home.join("auth.json"), SAVED_AUTH).unwrap();
        enable(home).unwrap();
        let paths = [
            home.join("auth.json"),
            home.join("config.toml"),
            stash_path(AUTH_STASH),
            stash_path(CONFIG_STASH),
            stash_path(PROVIDER_STASH),
        ];
        let snapshot = || paths.each_ref().map(|path| std::fs::read(path).unwrap());
        let before = snapshot();
        let error = with_released_login(home, || {
            assert!(!written());
            assert_eq!(std::fs::read_to_string(home.join("auth.json"))?, SAVED_AUTH);
            anyhow::bail!("账号在选择前已被移除")
        }).unwrap_err();
        assert!(error.to_string().contains("已被移除"));
        assert!(written_for(home));
        assert!(snapshot() == before);

        let newer = r#"{"tokens":{"account_id":"new","access_token":"new-generation"}}"#;
        let error = with_released_login(home, || {
            std::fs::write(home.join("auth.json"), newer)?;
            anyhow::bail!("登录已变化")
        }).unwrap_err();
        assert!(error.to_string().contains("恢复部分文件失败"));
        assert_eq!(std::fs::read_to_string(home.join("auth.json")).unwrap(), newer);
        assert_eq!(std::fs::read(home.join("config.toml")).unwrap(), before[1]);
        disable(home).unwrap();
        assert_eq!(std::fs::read_to_string(home.join("auth.json")).unwrap(), newer);
    }

    #[test]
    fn legacy_stashes_require_the_recorded_identity_and_status_never_claims_them() {
        let _state = StateGuard::new();
        let original = home();
        let other = home();
        enable_files(original.path());
        for name in [CONFIG_STASH, AUTH_STASH] {
            let legacy = restore::load_stash::<FileStash>(&stash_path(name)).unwrap();
            restore::save_stash(&stash_path(name), &legacy).unwrap();
        }
        let auth_stash = std::fs::read(stash_path(AUTH_STASH)).unwrap();
        let different = json!({"tokens": {"account_id": ACCOUNT_ID, "access_token": "another"}});
        std::fs::write(other.path().join("auth.json"), different.to_string()).unwrap();
        assert!(!written_for(other.path()));
        assert!(release(other.path()).is_err());
        assert!(written_for(original.path()));
        assert_eq!(std::fs::read(stash_path(AUTH_STASH)).unwrap(), auth_stash);
        assert!(!other.path().join("config.toml").exists());
        release(original.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(original.path().join("auth.json")).unwrap(),
            SAVED_AUTH
        );
    }

    #[test]
    fn legacy_stashes_accept_a_rotated_local_token() {
        let _state = StateGuard::new();
        let original = home();
        enable_files(original.path());
        for name in [CONFIG_STASH, AUTH_STASH] {
            let legacy = restore::load_stash::<FileStash>(&stash_path(name)).unwrap();
            restore::save_stash(&stash_path(name), &legacy).unwrap();
        }

        let auth_path = original.path().join("auth.json");
        let mut current: Value =
            serde_json::from_str(&std::fs::read_to_string(&auth_path).unwrap()).unwrap();
        let tokens = current["tokens"].as_object_mut().unwrap();
        // Codex 的本地刷新可能同时轮换 token 并省略 account_id。JWT 中的本地账号 id
        // 仍然足以确认这份旧存档属于当前 CODEX_HOME。
        tokens.remove("account_id");
        for field in ["id_token", "access_token"] {
            let token = tokens[field].as_str().unwrap();
            tokens.insert(field.to_string(), Value::String(format!("{token}.rotated")));
        }
        std::fs::write(&auth_path, current.to_string()).unwrap();

        release(original.path()).unwrap();
        assert_eq!(std::fs::read_to_string(auth_path).unwrap(), SAVED_AUTH);
        assert!(!written());
    }

    #[test]
    fn incomplete_or_mixed_home_backups_block_writes_and_projection() {
        let _state = StateGuard::new();
        let first = home();
        let second = home();
        enable_files(first.path());
        let first_config = std::fs::read(first.path().join("config.toml")).unwrap();
        let auth = restore::load_stash::<FileStash>(&stash_path(AUTH_STASH)).unwrap();
        save_login_stash(second.path(), AUTH_STASH, &auth).unwrap();
        assert!(disable(first.path()).is_err());
        assert!(enable(first.path()).is_err());
        assert!(project_config_contents(first.path(), "model_provider = 'new'").is_err());
        std::fs::remove_file(stash_path(AUTH_STASH)).unwrap();
        assert!(disable(first.path()).is_err());
        assert!(stash_path(CONFIG_STASH).is_file());
        assert_eq!(
            std::fs::read(first.path().join("config.toml")).unwrap(),
            first_config
        );
    }

    #[test]
    fn failed_auth_restore_keeps_all_stashes_for_retry() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        enable_files(home);
        let auth = home.join("auth.json");
        let fake = std::fs::read(&auth).unwrap();
        std::fs::remove_file(&auth).unwrap();
        std::fs::create_dir(&auth).unwrap();
        assert!(disable(home).is_err());
        assert!(stash_path(CONFIG_STASH).is_file() && stash_path(AUTH_STASH).is_file());
        std::fs::remove_dir(&auth).unwrap();
        std::fs::write(&auth, fake).unwrap();
        disable(home).unwrap();
        assert_eq!(std::fs::read_to_string(&auth).unwrap(), SAVED_AUTH);
        assert!(!written());
    }

    #[test]
    fn invalid_auth_stash_prevents_partial_restore_and_replacement() {
        let _state = StateGuard::new();
        let dir = home();
        enable_files(dir.path());
        let config = dir.path().join("config.toml");
        let managed = std::fs::read(&config).unwrap();
        for invalid in [
            "{",
            "{}",
            r#"{"before":null,"changed":[]}"#,
            r#"{"before":null,"changed":[{"path":["tokens"]}]}"#,
        ] {
            std::fs::write(stash_path(AUTH_STASH), invalid).unwrap();
            assert!(disable(dir.path()).is_err());
            assert!(enable(dir.path()).is_err());
            assert_eq!(std::fs::read(&config).unwrap(), managed);
            assert!(stash_path(CONFIG_STASH).is_file());
            assert_eq!(std::fs::read_to_string(stash_path(AUTH_STASH)).unwrap(), invalid);
        }
    }

    #[cfg(unix)]
    #[test]
    fn recreated_auth_and_login_backups_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let _state = StateGuard::new();
        let dir = home();
        let auth = dir.path().join("auth.json");
        let mut original: Value = serde_json::from_str(SAVED_AUTH).unwrap();
        original["retained"] = json!(true);
        std::fs::write(&auth, original.to_string()).unwrap();
        enable(dir.path()).unwrap();
        let mode = |path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(stash_path(AUTH_STASH)), 0o600);
        assert_eq!(mode(stash_path(CONFIG_STASH)), 0o600);
        std::fs::remove_file(&auth).unwrap();
        disable(dir.path()).unwrap();
        assert_eq!(mode(auth.clone()), 0o600);
        let restored = restore::json_value(restore::read_optional(&auth).unwrap().as_deref()).unwrap();
        assert_eq!(restored, original);
    }

    #[test]
    fn enable_only_adds_backend_url_and_keeps_the_provider() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        std::fs::write(
            home.join("config.toml"),
            "model = \"gpt-5\"\nmodel_provider = \"magpie\"\n",
        )
        .unwrap();
        std::fs::write(home.join("auth.json"), r#"{"OPENAI_API_KEY":"sk-real"}"#).unwrap();

        enable(home).unwrap();
        let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(config.contains("chatgpt_base_url"));
        assert!(config.contains("localhost:8000"));
        assert!(config.contains("model_provider = \"magpie\""));
        assert!(config.contains("model = \"gpt-5\""));
        assert!(!config.contains("model_providers.codex-plus"));
        let auth: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["OPENAI_API_KEY"], "sk-real");
        assert_eq!(auth["auth_mode"], "chatgpt");
        assert!(enabled());
    }

    /// 网关这类自带 token 的供应商声明的是 `requires_openai_auth = false`：Codex 这时把登录当没有，
    /// 打开本地账号要把它改成 true；关掉时只还原这一个键，期间网关换过的地址、token 保留。
    #[test]
    fn enable_declares_login_on_a_provider_with_its_own_key_and_disable_restores_only_that() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        std::fs::write(
            home.join("config.toml"),
            "model_provider = \"custom\"\n\n[model_providers.custom]\nbase_url = \"http://127.0.0.1:1/gw/codex/v1\"\nexperimental_bearer_token = \"gw-1\"\nrequires_openai_auth = false\n",
        )
        .unwrap();
        std::fs::write(home.join("auth.json"), "{}").unwrap();

        enable(home).unwrap();
        let config: toml::Value = std::fs::read_to_string(home.join("config.toml")).unwrap().parse().unwrap();
        assert_eq!(config["model_providers"]["custom"]["requires_openai_auth"].as_bool(), Some(true));
        assert_eq!(config["model_providers"]["custom"]["experimental_bearer_token"].as_str(), Some("gw-1"));

        // 开着期间网关重写了供应商（新 token、声明改回 false）：再对齐一次又补成 true。
        std::fs::write(
            home.join("config.toml"),
            "model_provider = \"custom\"\nchatgpt_base_url = \"https://localhost:8000/backend-api/\"\n\n[model_providers.custom]\nbase_url = \"http://127.0.0.1:2/gw/codex/v1\"\nexperimental_bearer_token = \"gw-2\"\nrequires_openai_auth = false\n",
        )
        .unwrap();
        enable(home).unwrap();
        let config: toml::Value = std::fs::read_to_string(home.join("config.toml")).unwrap().parse().unwrap();
        assert_eq!(config["model_providers"]["custom"]["requires_openai_auth"].as_bool(), Some(true));

        disable(home).unwrap();
        let config: toml::Value = std::fs::read_to_string(home.join("config.toml")).unwrap().parse().unwrap();
        assert!(config.get("chatgpt_base_url").is_none());
        let provider = &config["model_providers"]["custom"];
        assert_eq!(provider["requires_openai_auth"].as_bool(), Some(false));
        assert_eq!(provider["experimental_bearer_token"].as_str(), Some("gw-2"), "网关期间写的 token 要保留");
        assert_eq!(provider["base_url"].as_str(), Some("http://127.0.0.1:2/gw/codex/v1"));
    }

    /// 没有自带凭据的供应商不改声明：改成 true 后模型请求会拿假登录发出去。
    #[test]
    fn enable_leaves_providers_without_their_own_key_alone() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        let original = "model_provider = \"p\"\n\n[model_providers.p]\nbase_url = \"http://x/v1\"\n";
        std::fs::write(home.join("config.toml"), original).unwrap();
        enable(home).unwrap();
        let config: toml::Value = std::fs::read_to_string(home.join("config.toml")).unwrap().parse().unwrap();
        assert!(config["model_providers"]["p"].get("requires_openai_auth").is_none());
        disable(home).unwrap();
        assert_eq!(std::fs::read_to_string(home.join("config.toml")).unwrap().trim(), original.trim());
    }

    #[test]
    fn enable_then_disable_restores_both_files() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        std::fs::write(home.join("config.toml"), "model = \"gpt-5\"\n").unwrap();
        std::fs::write(home.join("auth.json"), r#"{"OPENAI_API_KEY":"sk-real"}"#).unwrap();

        enable(home).unwrap();
        disable(home).unwrap();
        let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert_eq!(config.trim(), "model = \"gpt-5\"");
        let auth = std::fs::read_to_string(home.join("auth.json")).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&auth).unwrap()["OPENAI_API_KEY"],
            "sk-real"
        );
        assert!(serde_json::from_str::<Value>(&auth).unwrap().get("auth_mode").is_none());
        assert!(!enabled());
    }

    #[test]
    fn disable_keeps_changes_made_while_enabled() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        std::fs::write(home.join("config.toml"), "").unwrap();
        enable(home).unwrap();
        let mut config = std::fs::read_to_string(home.join("config.toml")).unwrap();
        config.push_str("\n[projects.\"/tmp/x\"]\ntrust_level = \"trusted\"\n");
        std::fs::write(home.join("config.toml"), &config).unwrap();

        disable(home).unwrap();
        let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(!config.contains("chatgpt_base_url"));
        assert!(config.contains("trust_level"));
    }

    #[test]
    fn local_login_is_not_an_official_login_and_release_restores_the_real_one() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        std::fs::write(home.join("config.toml"), "model_provider = \"custom\"\n").unwrap();
        let real = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"real","account_id":"acc-real"}}"#;
        std::fs::write(home.join("auth.json"), real).unwrap();
        assert!(crate::official_login::official_login_from_auth_contents(real).is_some());

        enable(home).unwrap();
        // 假登录不能被当成 ChatGPT 账号保存或借出。
        let fake = std::fs::read_to_string(home.join("auth.json")).unwrap();
        assert!(crate::official_login::official_login_from_auth_contents(&fake).is_none());

        // 选 ChatGPT 账号前先 release：auth.json 回到接入前的真实登录。
        release(home).unwrap();
        assert!(!enabled());
        let restored: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
        assert_eq!(restored["tokens"]["access_token"], "real");
        // 没开着时 release 什么也不做。
        release(home).unwrap();
    }

    #[test]
    fn local_login_blocker_follows_the_active_provider() {
        let dir = home();
        let home = dir.path();
        std::fs::write(home.join("config.toml"), "model = \"gpt-5\"\n").unwrap();
        assert!(local_login_blocker(home, false).unwrap().is_some());
        // 经本地服务时不登录，网关供应商自带凭据，总能用。
        assert!(local_login_blocker(home, true).unwrap().is_none());
        std::fs::write(home.join("config.toml"), "model_provider = \"custom\"\n").unwrap();
        assert!(local_login_blocker(home, false).unwrap().is_none());
    }

    #[test]
    fn fall_back_when_blocked_resets_local_login_after_switching_to_builtin_openai() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        let store = crate::settings::SettingsStore::new(home.join("settings.json"));
        let mut settings = store.load().unwrap();
        settings.chatgpt_compat_enabled = true;
        store.save(&settings).unwrap();
        std::fs::write(home.join("config.toml"), "model_provider = \"custom\"\n").unwrap();
        reconcile_with(home, true, LoginMode::Files).unwrap();
        // 还是自定义供应商：不动。
        assert!(!fall_back_when_blocked(home, &store).unwrap());
        assert!(enabled());
        // 换成内置 OpenAI：还原假登录，设置退回「不登录」。
        std::fs::write(home.join("config.toml"), "model = \"gpt-5\"\n").unwrap();
        assert!(fall_back_when_blocked(home, &store).unwrap());
        assert!(!enabled());
        assert!(!store.load().unwrap().chatgpt_compat_enabled);
        assert!(store.load().unwrap().chatgpt_compat_restore, "不是用户自己关的，切回纯 API 时要能恢复");
        // 已退回过，再调不重复提示。
        assert!(!fall_back_when_blocked(home, &store).unwrap());
    }

    #[test]
    fn memory_login_never_touches_the_users_files() {
        let _state = StateGuard::new();
        let home = home();
        let home = home.path();
        std::fs::write(
            home.join("config.toml"),
            "model_provider = \"custom\"\n[model_providers.custom]\nbase_url = \"https://relay.example/v1\"\nexperimental_bearer_token = \"sk-x\"\n",
        )
        .unwrap();
        std::fs::write(home.join("auth.json"), "{\"OPENAI_API_KEY\":\"sk-old\"}\n").unwrap();
        let before = std::fs::read_to_string(home.join("config.toml")).unwrap();
        let auth_before = std::fs::read(home.join("auth.json")).ok();

        reconcile_with(home, true, LoginMode::Memory).unwrap();
        assert!(enabled() && !written());
        assert!(crate::codex_login_proxy::active_for(home));
        assert!(!crate::codex_login_proxy::active_for(Path::new("/other/home")));
        assert_eq!(std::fs::read_to_string(home.join("config.toml")).unwrap(), before);
        assert_eq!(std::fs::read(home.join("auth.json")).ok(), auth_before);
        // 别处重写 config.toml 时不会叠加虚拟账号的内容。
        assert_eq!(project_config_contents(home, &before).unwrap(), before);

        let result = with_released_login(home, || {
            assert!(!crate::codex_login_proxy::active_for(home));
            anyhow::bail!("账号发生变化")
        });
        assert!(result.is_err());
        assert!(crate::codex_login_proxy::active_for(home));
        assert!(!written());

        reconcile_with(home, false, LoginMode::Memory).unwrap();
        assert!(!enabled());
        assert_eq!(std::fs::read_to_string(home.join("config.toml")).unwrap(), before);
        assert_eq!(std::fs::read(home.join("auth.json")).ok(), auth_before);
    }

    #[test]
    fn moving_to_memory_login_cleans_up_what_was_written() {
        let _state = StateGuard::new();
        let home = home();
        let home = home.path();
        std::fs::write(
            home.join("config.toml"),
            "model_provider = \"custom\"\n[model_providers.custom]\nbase_url = \"https://relay.example/v1\"\nexperimental_bearer_token = \"sk-x\"\n",
        )
        .unwrap();
        std::fs::write(home.join("auth.json"), "{\"OPENAI_API_KEY\":\"sk-old\"}\n").unwrap();
        let before = std::fs::read_to_string(home.join("config.toml")).unwrap();
        reconcile_with(home, true, LoginMode::Files).unwrap();
        assert!(written());

        reconcile_with(home, true, LoginMode::Memory).unwrap();
        assert!(enabled() && !written());
        assert_eq!(std::fs::read_to_string(home.join("config.toml")).unwrap(), before);
        let auth = std::fs::read_to_string(home.join("auth.json")).unwrap_or_default();
        assert!(!auth_has_local_login(&auth), "{auth}");

        // 反过来换回写文件时，两种办法不会同时开着。
        reconcile_with(home, true, LoginMode::Files).unwrap();
        assert!(written() && !crate::codex_login_proxy::active());
    }

    #[test]
    fn virtual_account_always_starts_in_work() {
        // Codex 自己算出来的身份编号（实测），算法变了这里要跟着改。
        const SCOPE: &str = "electron-owner-atoms:c72348f102cd5a14e8e07918d6a5b278b3823d1d24029a1d33734ef6484b8a6c";
        let home = tempfile::tempdir().unwrap();
        prefer_work_home(home.path()).unwrap();
        let path = home.path().join(".codex-global-state.sqlite");
        assert!(!path.exists(), "不替 Codex 建库");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE settings (scope TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (scope, key)) WITHOUT ROWID").unwrap();
        let rows = || {
            let mut query = db.prepare("SELECT scope, key, value FROM settings").unwrap();
            query.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap().collect::<Result<Vec<(String, String, String)>, _>>().unwrap()
        };
        prefer_work_home(home.path()).unwrap();
        assert_eq!(rows(), [(SCOPE.to_string(), "home-composer-mode-v1".to_string(), "\"work\"".to_string())]);
        db.execute("UPDATE settings SET value = '\"chat\"'", []).unwrap();
        prefer_work_home(home.path()).unwrap();
        assert_eq!(rows().len(), 1);
        assert_eq!(rows()[0].2, "\"work\"", "切换已隐藏，以前选过「聊天」的也要回到「工作」");
    }

    #[test]
    fn written_login_stays_while_codex_is_open() {
        let _state = StateGuard::new();
        let home = home();
        let home = home.path();
        std::fs::write(
            home.join("config.toml"),
            "model_provider = \"custom\"\n[model_providers.custom]\nbase_url = \"https://relay.example/v1\"\nexperimental_bearer_token = \"sk-x\"\n",
        )
        .unwrap();
        std::fs::write(home.join("auth.json"), "{\"OPENAI_API_KEY\":\"sk-old\"}\n").unwrap();
        reconcile_with(home, true, LoginMode::Files).unwrap();
        assert_eq!(LoginMode::current(true), LoginMode::Files, "开着的界面还靠文件里的登录");
        let idle = if crate::codex_login_proxy::supported() { LoginMode::Memory } else { LoginMode::Files };
        assert_eq!(LoginMode::current(false), idle);
    }

    #[test]
    fn reconcile_is_idempotent() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        let custom = "model_provider = \"custom\"\n";
        std::fs::write(home.join("config.toml"), custom).unwrap();
        reconcile_with(home, true, LoginMode::Files).unwrap();
        reconcile_with(home, true, LoginMode::Files).unwrap();
        assert!(enabled());
        reconcile_with(home, false, LoginMode::Files).unwrap();
        assert!(!enabled());
        assert_eq!(std::fs::read_to_string(home.join("config.toml")).unwrap(), custom);
        // 原来没有 auth.json，还原后也不留下。
        assert!(!home.join("auth.json").exists());
    }

    #[test]
    fn reconcile_refuses_with_builtin_openai_provider() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        let real = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"real"}}"#;
        std::fs::write(home.join("auth.json"), real).unwrap();
        // 没写 model_provider 就是内置 openai。
        std::fs::write(home.join("config.toml"), "model = \"gpt-5\"\n").unwrap();
        assert!(reconcile_with(home, true, LoginMode::Files).is_err());
        assert!(!enabled());
        assert_eq!(std::fs::read_to_string(home.join("auth.json")).unwrap(), real);
    }

    #[test]
    fn reconcile_refuses_provider_that_borrows_the_login() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        let borrowing = "model_provider = \"p\"\n[model_providers.p]\nbase_url = \"http://x/v1\"\nrequires_openai_auth = true\n";
        std::fs::write(home.join("config.toml"), borrowing).unwrap();
        assert!(reconcile_with(home, true, LoginMode::Files).is_err());
        let with_key = format!("{borrowing}experimental_bearer_token = \"k\"\n");
        std::fs::write(home.join("config.toml"), &with_key).unwrap();
        reconcile_with(home, true, LoginMode::Files).unwrap();
        assert!(enabled());
    }

    #[test]
    fn enable_reapplies_backend_url_after_a_provider_switch_strips_it() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        std::fs::write(home.join("config.toml"), "model_provider = \"custom\"\n").unwrap();
        enable(home).unwrap();
        // 切供应商重写了整个文件，后端地址没了。
        std::fs::write(home.join("config.toml"), "model_provider = \"other\"\n").unwrap();
        enable(home).unwrap();
        let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(config.contains("chatgpt_base_url"));
        assert!(config.contains("model_provider = \"other\""));
        disable(home).unwrap();
        let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(!config.contains("chatgpt_base_url"));
        assert!(config.contains("model_provider = \"other\""));
    }

    #[test]
    fn disable_removes_tokens_that_codex_refreshed_while_enabled() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        std::fs::write(home.join("auth.json"), r#"{"OPENAI_API_KEY":"sk"}"#).unwrap();
        enable(home).unwrap();
        // Codex 用本地签发的 token 刷新后改写：没有 account_id，last_refresh 也变了。
        let mut auth: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
        let token = auth["tokens"]["access_token"].clone();
        auth["tokens"] = json!({ "access_token": token, "id_token": token });
        auth["last_refresh"] = json!("2030-01-01T00:00:00Z");
        for field in ["id_token", "access_token"] {
            let mut refreshed = auth.clone();
            refreshed["tokens"].as_object_mut().unwrap().remove(field);
            let text = refreshed.to_string();
            assert!(auth_has_local_login(&text));
            assert!(crate::official_login::official_login_from_auth_contents(&text).is_none());
            assert!(crate::native_auth::current_login_revision(&text).is_none());
            assert!(!crate::native_auth::can_select_native_login(&text));
        }
        std::fs::write(home.join("auth.json"), auth.to_string()).unwrap();

        disable(home).unwrap();
        let auth: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
        assert_eq!(auth, json!({ "OPENAI_API_KEY": "sk" }));
    }

    #[test]
    fn disable_keeps_a_real_login_made_while_enabled() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        std::fs::write(home.join("auth.json"), r#"{"OPENAI_API_KEY":"sk"}"#).unwrap();
        enable(home).unwrap();
        let real = json!({ "OPENAI_API_KEY": "sk", "auth_mode": "chatgpt",
            "tokens": { "access_token": "a.b.c", "account_id": "acc-real" } });
        std::fs::write(home.join("auth.json"), real.to_string()).unwrap();
        disable(home).unwrap();
        let auth: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
        assert_eq!(auth["tokens"]["account_id"], "acc-real");
        assert_eq!(auth["auth_mode"], "chatgpt");
    }

    #[test]
    fn empty_login_object_and_desktop_fields_survive_file_login() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        let auth_path = home.join("auth.json");
        let original = json!({"tokens": {}, "auth_mode": "apikey", "desktop_extra": {"keep": true}});
        std::fs::write(&auth_path, original.to_string()).unwrap();
        enable(home).unwrap();
        disable(home).unwrap();
        let restored: Value = serde_json::from_slice(&std::fs::read(auth_path).unwrap()).unwrap();
        assert_eq!(restored, original);
    }

    #[test]
    fn file_reconciliation_keeps_new_desktop_login_and_previous_account_recoverable() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        let auth_path = home.join("auth.json");
        let first = json!({
            "tokens": {"account_id": "first", "access_token": "first-access", "refresh_token": "first-refresh"},
            "OPENAI_API_KEY": "previous-provider", "desktop_extra": "first-extra"
        });
        std::fs::write(home.join("config.toml"), "model_provider = 'custom'\n").unwrap();
        std::fs::write(&auth_path, first.to_string()).unwrap();
        reconcile_with(home, true, LoginMode::Files).unwrap();
        let later = json!({
            "auth_mode": "chatgpt", "last_refresh": "2026-06-01T04:00:00Z",
            "tokens": {"account_id": "second", "access_token": "second-access", "refresh_token": "second-refresh"},
            "OPENAI_API_KEY": "new-provider", "desktop_extra": {"keep": true}
        });
        std::fs::write(&auth_path, later.to_string()).unwrap();
        for _ in 0..2 {
            reconcile_with(home, true, LoginMode::Files).unwrap();
            assert!(auth_has_local_login(&std::fs::read_to_string(&auth_path).unwrap()));
        }
        disable(home).unwrap();
        assert_eq!(restore::json_value(restore::read_optional(&auth_path).unwrap().as_deref()).unwrap(), later);
        assert!(!written());
        let backup = std::fs::read_dir(home.join("backups")).unwrap()
            .next().unwrap().unwrap().path().join("auth.json");
        let older: Value = serde_json::from_slice(&std::fs::read(backup).unwrap()).unwrap();
        assert_eq!(older["tokens"], first["tokens"]);
        assert!(older.get("OPENAI_API_KEY").is_none());
        assert!(older.get("desktop_extra").is_none());
    }

    #[test]
    fn disable_keeps_an_api_key_written_while_enabled() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        std::fs::write(home.join("auth.json"), r#"{"OPENAI_API_KEY":"sk-old"}"#).unwrap();
        enable(home).unwrap();
        let mut auth: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
        auth["OPENAI_API_KEY"] = json!("sk-new");
        std::fs::write(home.join("auth.json"), auth.to_string()).unwrap();
        disable(home).unwrap();
        let auth: Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap()).unwrap();
        assert_eq!(auth["OPENAI_API_KEY"], "sk-new");
        assert!(auth.get("tokens").is_none(), "{auth}");
    }

    #[test]
    fn enable_rebuilds_missing_config_stash_when_base_url_already_present() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        std::fs::write(
            home.join("config.toml"),
            format!(
                "model_provider = \"custom\"\nchatgpt_base_url = \"{}\"\n\n[model_providers.custom]\nbase_url = \"https://example.com/v1\"\nexperimental_bearer_token = \"sk-demo\"\nrequires_openai_auth = true\n",
                backend_url()
            ),
        )
        .unwrap();
        assert!(!enabled(), "前提：存档丢失时 enabled() 初始为 false");

        enable(home).unwrap();
        assert!(
            enabled(),
            "即使 config.toml 已有 chatgpt_base_url，enable() 也必须补建存档让启动环境变量生效"
        );

        disable(home).unwrap();
        let config = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(!config.contains("chatgpt_base_url"), "{config}");
        assert!(config.contains("model_provider = \"custom\""), "{config}");
    }

    #[test]
    fn http_header_auth_provider_receives_and_restores_requires_openai_auth() {
        let _state = StateGuard::new();
        let dir = home();
        let home = dir.path();
        std::fs::write(
            home.join("config.toml"),
            "model_provider = \"custom\"\n\n[model_providers.custom]\nbase_url = \"https://example.com/v1\"\nrequires_openai_auth = false\nhttp_headers = { Authorization = \"Bearer sk-header\" }\n",
        )
        .unwrap();

        reconcile_with(home, true, LoginMode::Files).unwrap();
        let enabled_cfg = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(enabled_cfg.contains("chatgpt_base_url"), "{enabled_cfg}");
        assert!(
            enabled_cfg.contains("requires_openai_auth = true"),
            "自带 Authorization 请求头的供应商应写入 requires_openai_auth = true：{enabled_cfg}"
        );

        reconcile_with(home, false, LoginMode::Files).unwrap();
        let disabled_cfg = std::fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(!disabled_cfg.contains("chatgpt_base_url"), "{disabled_cfg}");
        assert!(disabled_cfg.contains("requires_openai_auth = false"), "{disabled_cfg}");
    }

    #[test]
    fn uses_custom_provider_handles_slash_and_tilde_in_provider_id() {
        for id in ["org/relay", "team~official", "a/b~c"] {
            let borrowing = format!(
                "model_provider = \"{id}\"\n[model_providers.\"{id}\"]\nbase_url = \"https://example.com/v1\"\nrequires_openai_auth = true\n"
            );
            assert!(
                !uses_custom_provider_text(Some(&borrowing)).unwrap(),
                "供应商 ID 含 `/` 或 `~` 且依赖真实登录时不应误判为自带凭据：{id}"
            );
            let with_key = format!("{borrowing}experimental_bearer_token = \"sk-own\"\n");
            assert!(
                uses_custom_provider_text(Some(&with_key)).unwrap(),
                "供应商 ID 含 `/` 或 `~` 但自带凭据时应允许：{id}"
            );
        }
    }
}
