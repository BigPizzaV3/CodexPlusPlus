//! 官方登录（ChatGPT OAuth）成员的凭据解析与刷新。
//!
//! 聚合代理选中官方登录成员时，请求要带着该账号的 OAuth access token 发往
//! chatgpt.com 后端（而不是供应商 API Key）。凭据保存在供应商快照的
//! `authContents`（auth.json 的 tokens 段）里；access token 即将过期时用
//! refresh_token 走 auth.openai.com 刷新，刷新结果写回快照，避免每个请求都重新刷新。
//!
//! 与 CC Switch 的 CodexOAuthManager 对齐：同一个 token 端点与公开 client_id，
//! 并优先采纳 live auth.json 里同一账号的更新凭据——用户同时在直连使用该账号时，
//! refresh token 可能已被 Codex 客户端轮换，旧代际刷新会直接失败。

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde_json::{Value, json};

use crate::settings::{RelayMode, RelayProfile, SettingsStore};

/// 官方登录的接入地址（relay_config 的官方测试兜底与此共用）。
pub const OFFICIAL_LOGIN_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
/// ChatGPT/Codex OAuth 的 token 端点与公开 client_id（与 Codex CLI 一致）。
pub const OFFICIAL_OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const OFFICIAL_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// access token 到期前的刷新缓冲：提前 5 分钟刷新，避免请求在途中失效。
const REFRESH_AHEAD_MS: i64 = 5 * 60 * 1000;
/// 刷新失败后的负缓存窗口：避免每个请求都为同一个失效登录反复发起刷新。
const REFRESH_FAILURE_COOLDOWN_MS: u128 = 5 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfficialLogin {
    pub access_token: String,
    pub refresh_token: String,
    pub account_id: String,
}

/// 一次上游请求实际要用的凭据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfficialCredential {
    pub access_token: String,
    pub account_id: String,
    /// 本次实际凭据的稳定身份；信息不完整时不允许跨 token 代际复用 WS。
    pub(crate) account_scope: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RefreshedTokens {
    access_token: String,
    refresh_token: String,
    account_id: String,
    id_token: String,
}

/// 纯官方登录 profile（官方混合 API Key 走普通 API 通道，不算在这里）。
pub fn is_official_login_profile(profile: &RelayProfile) -> bool {
    profile.relay_mode == RelayMode::Official && !profile.official_mix_api_key
}

/// 官方登录接入地址；`CODEX_PLUS_OFFICIAL_BASE_URL` 仅供测试/诊断覆盖。
pub fn official_base_url() -> String {
    env_override("CODEX_PLUS_OFFICIAL_BASE_URL")
        .unwrap_or_else(|| OFFICIAL_LOGIN_BASE_URL.to_string())
}

fn oauth_token_url() -> String {
    env_override("CODEX_PLUS_OFFICIAL_TOKEN_URL")
        .unwrap_or_else(|| OFFICIAL_OAUTH_TOKEN_URL.to_string())
}

fn env_override(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 从 auth.json 文本解析 ChatGPT 登录；没有 tokens 段或全为空时返回 None。
pub fn official_login_from_auth_contents(contents: &str) -> Option<OfficialLogin> {
    let value: Value = serde_json::from_str(contents).ok()?;
    official_login_from_auth_value(&value)
}

fn official_login_from_auth_value(value: &Value) -> Option<OfficialLogin> {
    let tokens = value.get("tokens")?;
    let access_token = string_field(tokens, "access_token");
    let refresh_token = string_field(tokens, "refresh_token");
    if access_token.is_empty() && refresh_token.is_empty() {
        return None;
    }
    // 「本地账号」（API Key 解锁 ChatGPT 入口）写进 auth.json 的是假登录，不是 ChatGPT 账号：
    // 不能被当成官方登录保存、借给供应商，或让网关改走官方会话身份。
    if crate::chatgpt_compat::is_local_login_tokens(tokens) {
        return None;
    }
    Some(OfficialLogin {
        access_token,
        refresh_token,
        account_id: account_id_from_tokens(tokens),
    })
}

/// 快照里是否具备可用的官方登录凭据（同步、不联网）。刷新是否成功由请求路径决定。
pub fn official_login_available(profile: &RelayProfile) -> bool {
    is_official_login_profile(profile)
        && crate::native_auth::resolve_profile_credentials(profile)
            .ok()
            .is_some_and(|resolved| {
                official_login_from_auth_contents(&resolved.auth_contents).is_some()
            })
}

/// 该 profile 的上游请求是否应走官方登录通道：纯官方 profile（归一化后没有
/// URL/Key）且快照里有登录凭据。带 URL/Key 的官方模式旧数据继续按 API 通道处理，
/// 保持与历史行为兼容。
pub fn member_uses_official_login_transport(profile: &RelayProfile) -> bool {
    if !is_official_login_profile(profile) {
        return false;
    }
    // 官方后端只认 Responses 协议；挂到 chat/completions 的异常 profile 不走官方通道。
    if profile.protocol != crate::settings::RelayProtocol::Responses {
        return false;
    }
    let has_api_transport = !profile.base_url.trim().is_empty()
        && (!profile.api_key.trim().is_empty() || profile.uses_no_auth());
    if has_api_transport {
        return false;
    }
    official_login_available(profile)
}

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// account id 是 chatgpt-account-id 请求头的值；优先 tokens.account_id，
/// 缺失时从 id_token / access_token 的 claims 取（旧版 auth.json 没有顶层字段）。
fn account_id_from_tokens(tokens: &Value) -> String {
    let direct = string_field(tokens, "account_id");
    if !direct.is_empty() {
        return direct;
    }
    for key in ["id_token", "access_token"] {
        let token = string_field(tokens, key);
        if token.is_empty() {
            continue;
        }
        if let Some(id) = jwt_account_id(&token) {
            return id;
        }
    }
    String::new()
}

pub(crate) fn jwt_account_id(token: &str) -> Option<String> {
    jwt_claims(token.trim())?
        .get("https://api.openai.com/auth")?
        .get("chatgpt_account_id")?
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

fn jwt_claims(token: &str) -> Option<Value> {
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
    serde_json::from_slice(&decoded).ok()
}

/// access token 的签发时间（JWT `iat`，Unix 秒）。
fn jwt_iat_secs(token: &str) -> Option<u64> {
    jwt_claims(token)?.get("iat")?.as_u64()
}

fn has_last_refresh(object: &serde_json::Map<String, Value>) -> bool {
    object
        .get("last_refresh")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
}

/// `last_refresh` 的 RFC 3339 时间戳：给了签发时间用它，否则用现在。
pub(crate) fn last_refresh_stamp(issued_at_secs: Option<u64>) -> String {
    match issued_at_secs {
        Some(secs) => crate::extension_curation::utc_iso(secs),
        None => crate::extension_curation::now_iso(),
    }
}

/// 旧版本保存的聚合登录可能缺少标记。保留已知类型以外的登录模式，不替用户转换。
pub(crate) fn chatgpt_auth_metadata_needs_repair(auth: &Value) -> bool {
    let Some(object) = auth.as_object() else { return false };
    if official_login_from_auth_value(auth).is_none() {
        return false;
    }
    match object.get("auth_mode") {
        None | Some(Value::Null) => true,
        Some(Value::String(mode)) if matches!(mode.as_str(), "" | "apikey" | "api_key") => true,
        Some(Value::String(mode)) if mode == "chatgpt" => !has_last_refresh(object),
        _ => false,
    }
}

/// 当 `auth.json` 已写入真实 ChatGPT OAuth `tokens` 时，确保 `auth_mode` 为 `"chatgpt"`
/// 且存在非空 `last_refresh`：聚合/代理模式下文件里同时带有 `OPENAI_API_KEY`，缺失或残留
/// `auth_mode = "apikey"` 会被 Codex app-server 判为 API Key 登录态，导致原生远程控制
///（`remoteControl/enable`）等需要 ChatGPT OAuth 的能力报错（#3852）；缺少 `last_refresh`
/// 亦会让 Codex 26.1029+ 判为未登录（#2890）。
pub(crate) fn ensure_chatgpt_auth_metadata(object: &mut serde_json::Map<String, Value>) {
    object.insert("auth_mode".to_string(), json!("chatgpt"));
    if !has_last_refresh(object) {
        let issued_at = object
            .get("tokens")
            .and_then(|tokens| tokens.get("access_token"))
            .and_then(Value::as_str)
            .and_then(jwt_iat_secs);
        object.insert(
            "last_refresh".to_string(),
            json!(last_refresh_stamp(issued_at)),
        );
    }
}

fn jwt_exp_ms(token: &str) -> Option<i64> {
    jwt_claims(token)?
        .get("exp")?
        .as_i64()
        .map(|exp| exp.saturating_mul(1000))
}

/// access token 缺失、或 JWT exp 已进入刷新缓冲窗口时为 true。
/// 解析不出 exp 的 token 一律视为有效，交给上游 401 触发强制刷新。
fn token_needs_refresh(access_token: &str) -> bool {
    if access_token.trim().is_empty() {
        return true;
    }
    let Some(exp_ms) = jwt_exp_ms(access_token) else {
        return false;
    };
    exp_ms - now_ms() < REFRESH_AHEAD_MS
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// 读取 live auth.json 里同一账号的登录凭据（仅 chatgpt 登录态）。
pub fn live_chatgpt_login() -> Option<OfficialLogin> {
    live_chatgpt_login_from(&crate::codex_home::default_codex_home_dir())
}

fn live_chatgpt_login_from(home: &Path) -> Option<OfficialLogin> {
    let contents = std::fs::read_to_string(home.join("auth.json")).ok()?;
    let value: Value = serde_json::from_str(&contents).ok()?;
    let is_chatgpt = value
        .get("auth_mode")
        .and_then(Value::as_str)
        .map(|mode| mode.eq_ignore_ascii_case("chatgpt"))
        .unwrap_or(false);
    if !is_chatgpt {
        return None;
    }
    official_login_from_auth_value(&value)
}

/// 凭据里带这个标记的是网关自己登录的账号：token 存在 gateway.json，刷新也写回那里，
/// 且不采纳 Codex 的 live 登录（两边是各自独立的登录，代际不能混用）。
pub const GATEWAY_OWNED_MARKER: &str = "codex_plus_gateway";
/// Explicitly preserved native sessions are backups, not independently refreshable gateway logins.
pub const NATIVE_OWNED_MARKER: &str = "codex_plus_native_owned";

/// 网关的账号正借给 Codex 登录（Codex 接入网关、自己没登录时）：这期间 token 以 Codex 的
/// auth.json 为准（Codex 自己会刷新），网关刷新后也同时写回 auth.json，两边始终是同一代。
pub const LENT_TO_CODEX_MARKER: &str = "codex_plus_lent_to_codex";

fn auth_flag(profile: &RelayProfile, key: &str) -> bool {
    serde_json::from_str::<Value>(&profile.auth_contents)
        .ok()
        .and_then(|value| value.get(key).and_then(Value::as_bool))
        .unwrap_or(false)
}

fn gateway_owned(profile: &RelayProfile) -> bool {
    auth_flag(profile, GATEWAY_OWNED_MARKER)
}

/// 网关自己登录的 ChatGPT 账号（不是从直连模式复制来的）。
pub fn is_gateway_owned_login(profile: &RelayProfile) -> bool {
    gateway_owned(profile) && !is_native_owned_login(profile)
        && member_uses_official_login_transport(profile)
}

pub fn is_native_owned_login(profile: &RelayProfile) -> bool {
    auth_flag(profile, NATIVE_OWNED_MARKER)
}

/// 网关的这个账号是否正借给 Codex 登录。
pub fn is_lent_to_codex(profile: &RelayProfile) -> bool {
    gateway_owned(profile) && auth_flag(profile, LENT_TO_CODEX_MARKER)
}

/// 同一账号时优先使用 live 凭据：Codex 客户端每次使用都会刷新并轮换
/// refresh token，live 代际比快照新。账号不一致或 live 缺少 refresh token
/// 而快照有时，保留快照。
fn prefer_live_auth(stored: &str, live: Option<&str>) -> String {
    let Some(live) = live else {
        return stored.to_string();
    };
    if !crate::native_auth::same_account(stored, live) {
        return stored.to_string();
    }
    let Some(stored_login) = official_login_from_auth_contents(stored) else {
        return stored.to_string();
    };
    let Some(live_login) = official_login_from_auth_contents(live) else {
        return stored.to_string();
    };
    if live_login.refresh_token.is_empty() && !stored_login.refresh_token.is_empty() {
        return stored.to_string();
    }
    crate::native_auth::merge_selected_auth(stored, Some(live))
        .unwrap_or_else(|_| stored.to_string())
}

fn same_credential_generation(current: &str, expected: &str) -> bool {
    crate::native_auth::same_credential_generation(current, expected)
}

fn credential(login: OfficialLogin, auth_contents: &str) -> OfficialCredential {
    OfficialCredential {
        access_token: login.access_token,
        account_id: login.account_id,
        account_scope: crate::native_auth::account_scope(auth_contents),
    }
}

/// 从 auth.json 文本里取 ChatGPT 账号 id；没有登录态时为空串。
pub fn chatgpt_account_id_from_auth_contents(contents: &str) -> String {
    official_login_from_auth_contents(contents)
        .map(|login| login.account_id)
        .unwrap_or_default()
}

/// 把「默认成员的 ChatGPT 凭据 + 当前 live auth.json + 代理 Key」合并成最终要写的
/// auth.json 文本。
///
/// 入参 `base_auth_contents` 是已经写好代理 Key 的那份 auth.json（来自 live 优先的合并）。
/// `member_auth_contents` 是默认成员的登录快照。
///
/// 去留规则：
///   - **同账号**：用 live 里更新的一代 `tokens`（Codex 运行时刷新并轮换 refresh token，
///     live 代际比快照新），成员快照只在 live 缺字段时补齐；
///   - live 里是**另一个账号**（用户刚在 Codex 换了账号）或压根没有登录态：以成员快照为准；
///   - 成员快照没有可用凭据：移除 `tokens` / `auth_mode`，不留一个已经离开聚合的账号。
///
/// `clear_when_missing`：成员没有凭据时是否清掉 live 里残留的登录态。同步开关关着的
/// 调用方应传 `false`——那种情况下根本不该碰用户现有的登录。
pub fn auth_contents_with_member_login(
    base_auth_contents: &str,
    member_auth_contents: &str,
    clear_when_missing: bool,
) -> Option<String> {
    let value: Value = serde_json::from_str(base_auth_contents).ok()?;
    let mut object = value.as_object()?.clone();

    let member = official_login_from_auth_contents(member_auth_contents);
    if member.is_none() {
        if !clear_when_missing {
            return None;
        }
        object.remove("tokens");
        object.remove("auth_mode");
        return Some(format!(
            "{}\n",
            serde_json::to_string_pretty(&Value::Object(object)).ok()?
        ));
    }

    let live_login = official_login_from_auth_contents(base_auth_contents);
    let member_login = member.expect("已判定存在");
    let mut login = member_login.clone();
    let live_is_same_account =
        crate::native_auth::same_account(base_auth_contents, member_auth_contents);
    if live_login.is_some() && !live_is_same_account {
        // 同工作区的其他成员也不能覆盖，更不能拼接两个人的 token。
        return None;
    }
    // live 与成员是同一账号时，access/refresh 取 live 里更新的一代；否则以成员快照为准。
    if live_is_same_account && let Some(live) = live_login.as_ref() {
        if !live.access_token.is_empty() {
            login.access_token = live.access_token.clone();
        }
        if !live.refresh_token.is_empty() {
            login.refresh_token = live.refresh_token.clone();
        }
    } else {
        if login.access_token.is_empty()
            && let Some(live) = live_login.as_ref()
        {
            login.access_token = live.access_token.clone();
        }
        if login.refresh_token.is_empty()
            && let Some(live) = live_login.as_ref()
        {
            login.refresh_token = live.refresh_token.clone();
        }
    }
    if login.access_token.is_empty() && login.refresh_token.is_empty() {
        return None;
    }

    let mut tokens = object
        .get("tokens")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // 成员的其它 token 字段（`id_token` 等）：Codex 解析登录态时 `id_token` 是**必填**，
    // 只写 access/refresh 会让它报 `missing field id_token`，界面上依然显示未登录。
    if let Some(member_object) = serde_json::from_str::<Value>(member_auth_contents)
        .ok()
        .and_then(|value| value.get("tokens").and_then(Value::as_object).cloned())
    {
        for (key, value) in member_object {
            if value.is_null() || tokens.contains_key(&key) {
                continue;
            }
            tokens.insert(key, value);
        }
    }
    if !login.access_token.is_empty() {
        tokens.insert("access_token".to_string(), json!(login.access_token));
    }
    if !login.refresh_token.is_empty() {
        tokens.insert("refresh_token".to_string(), json!(login.refresh_token));
    }
    if !login.account_id.is_empty() {
        tokens.insert("account_id".to_string(), json!(login.account_id));
    }
    object.insert("tokens".to_string(), Value::Object(tokens));
    // 刷新时间戳也带上：成员快照里的 `last_refresh` 是它最后刷新的时间。已存在（live 里的）不覆盖。
    if !has_last_refresh(&object)
        && let Some(last_refresh) = serde_json::from_str::<Value>(member_auth_contents)
            .ok()
            .and_then(|value| value.get("last_refresh").cloned())
        && !last_refresh.is_null()
    {
        object.insert("last_refresh".to_string(), last_refresh);
    }
    // Codex 靠 `auth_mode: chatgpt` 与 `last_refresh` 判定有效 ChatGPT 登录态（#2890、#3852）。
    ensure_chatgpt_auth_metadata(&mut object);
    Some(format!(
        "{}\n",
        serde_json::to_string_pretty(&Value::Object(object)).ok()?
    ))
}

fn refresh_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

pub(crate) fn native_auth_write_guard(
    home: &Path,
) -> anyhow::Result<Option<NativeAuthWriteGuard>> {
    if !crate::native_auth::is_default_home(home) {
        return Ok(None);
    }
    let publication = native_auth_publication_lock();
    let refresh = if SettingsStore::default().load()?.native_auth_selection.is_some() {
        Some(try_native_auth_refresh_guard()?)
    } else {
        None
    };
    Ok(Some(NativeAuthWriteGuard { _publication: publication, _refresh: refresh }))
}

pub(crate) struct NativeAuthWriteGuard {
    _refresh: Option<tokio::sync::MutexGuard<'static, ()>>,
    _publication: std::sync::MutexGuard<'static, ()>,
}

// 短发布锁与慢网络刷新分开；首次显式选择不能被已开始的旧模式写入覆盖。
fn native_auth_publication_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(Mutex::default).lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn native_auth_selection_write_guard(
) -> anyhow::Result<NativeAuthWriteGuard> {
    let publication = native_auth_publication_lock();
    let refresh = try_native_auth_refresh_guard()?;
    Ok(NativeAuthWriteGuard { _publication: publication, _refresh: Some(refresh) })
}

#[derive(Debug, thiserror::Error)]
#[error("官方凭据正在刷新，暂未切换原生登录，请稍后重试")]
pub(crate) struct NativeAuthRefreshInProgress;

fn try_native_auth_refresh_guard(
) -> anyhow::Result<tokio::sync::MutexGuard<'static, ()>> {
    refresh_lock().try_lock()
        .map_err(|_| NativeAuthRefreshInProgress.into())
}

fn refresh_failures() -> &'static Mutex<HashMap<String, u128>> {
    static FAILURES: OnceLock<Mutex<HashMap<String, u128>>> = OnceLock::new();
    FAILURES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn refresh_in_cooldown(account_id: &str) -> bool {
    if account_id.trim().is_empty() {
        return false;
    }
    let mut failures = refresh_failures()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(&failed_at) = failures.get(account_id) else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    if now.saturating_sub(failed_at) >= REFRESH_FAILURE_COOLDOWN_MS {
        failures.remove(account_id);
        return false;
    }
    true
}

fn mark_refresh_failure(account_id: &str) {
    if account_id.trim().is_empty() {
        return;
    }
    let mut failures = refresh_failures()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    failures.insert(account_id.to_string(), now);
}

fn clear_refresh_failure(account_id: &str) {
    if account_id.trim().is_empty() {
        return;
    }
    refresh_failures()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(account_id);
}

/// 解析出可用于上游请求的官方凭据；access token 过期（或 `force_refresh`）
/// 时先刷新再返回。刷新结果写回供应商快照。
pub async fn resolve_official_credential(
    profile: &RelayProfile,
    force_refresh: bool,
) -> anyhow::Result<OfficialCredential> {
    resolve_official_credential_with(
        profile,
        force_refresh,
        &SettingsStore::default(),
        &crate::codex_home::default_codex_home_dir(),
        None,
    )
    .await
}

/// Usage polling must not rotate a session currently owned by the native client.
pub async fn resolve_official_credential_for_quota(
    profile: &RelayProfile,
) -> anyhow::Result<OfficialCredential> {
    resolve_official_credential_mode(
        profile, false, &SettingsStore::default(),
        &crate::codex_home::default_codex_home_dir(), None, true,
    ).await
}

async fn resolve_official_credential_with(
    profile: &RelayProfile,
    force_refresh: bool,
    store: &SettingsStore,
    codex_home: &Path,
    token_url_override: Option<&str>,
) -> anyhow::Result<OfficialCredential> {
    resolve_official_credential_mode(
        profile, force_refresh, store, codex_home, token_url_override, false,
    ).await
}

async fn resolve_official_credential_mode(
    profile: &RelayProfile,
    force_refresh: bool,
    store: &SettingsStore,
    codex_home: &Path,
    token_url_override: Option<&str>,
    quota_read: bool,
) -> anyhow::Result<OfficialCredential> {
    // 一家里登录的其余账号按 `<供应商 id>~<账号 id>` 找凭据、写回，第一个账号照旧按供应商 id。
    let credential_ref = profile.credential_ref();
    let settings = store.load()?;
    let native_explicit = crate::native_auth::is_default_home(codex_home)
        && settings.native_auth_selection.is_some();
    let native_selected = native_explicit
        && crate::native_auth::selection_account_ref(&settings)
            == Some(if profile.official_account_ref.trim().is_empty() {
                credential_ref.as_str()
            } else {
                profile.official_account_ref.trim()
            });
    let mut resolved = crate::native_auth::resolve_profile_credentials(profile)?;
    if gateway_owned(profile) && profile.official_account_ref.trim().is_empty()
        && let Some(auth) = crate::native_auth::gateway_auth_optional(&credential_ref)?
    {
        let mut canonical = resolved.clone();
        canonical.auth_contents = auth;
        if is_native_owned_login(&canonical) {
            resolved = canonical;
        }
    }
    if let Some(result) = native_read_only_credential(
        &resolved, native_selected, native_explicit, codex_home, quota_read, force_refresh,
    ) {
        return result;
    }
    let profile = &resolved;
    if !is_official_login_profile(profile) {
        anyhow::bail!("供应商「{}」不是官方登录模式", profile.name);
    }
    official_login_from_auth_contents(&profile.auth_contents).ok_or_else(|| {
        anyhow::anyhow!(
            "官方登录成员「{}」缺少 ChatGPT 登录凭据，请先在管理器中完成或导入官方登录",
            profile.name
        )
    })?;
    let mut expected_auth = if native_selected {
        profile.auth_contents.clone()
    } else {
        prefer_live_auth(&profile.auth_contents, live_auth_for_profile(profile, codex_home, native_selected, native_explicit).as_deref())
    };
    let initial_auth = expected_auth.clone();
    let login =
        official_login_from_auth_contents(&expected_auth).context("官方登录凭据格式无效")?;
    if !native_selected && !force_refresh && !token_needs_refresh(&login.access_token) {
        return Ok(credential(login, &expected_auth));
    }

    // 串行刷新：并发请求只发一次刷新，其余等锁后直接用新凭据。
    let _guard = refresh_lock().lock().await;
    let settings = store.load()?;
    let native_explicit = crate::native_auth::is_default_home(codex_home)
        && settings.native_auth_selection.is_some();
    let selected_now = native_explicit
        && crate::native_auth::selection_account_ref(&settings)
            == Some(if profile.official_account_ref.trim().is_empty() {
                credential_ref.as_str()
            } else {
                profile.official_account_ref.trim()
            });
    let mut latest = profile.clone();
    if (gateway_owned(profile) || !profile.official_account_ref.trim().is_empty())
        && let Some(auth) = crate::native_auth::gateway_auth_optional(
        if profile.official_account_ref.trim().is_empty() { &credential_ref } else { &profile.official_account_ref },
    )? {
        latest.auth_contents = auth;
    }
    if let Some(result) = native_read_only_credential(
        &latest, selected_now, native_explicit, codex_home, quota_read, force_refresh,
    ) {
        return result;
    }
    let profile = &latest;
    let native_selected = selected_now;
    let owned_by_gateway = gateway_owned(profile);
    let lent_to_codex = is_lent_to_codex(profile) && !native_explicit;
    if native_selected {
        crate::native_auth::preserve_live_auth(codex_home)?;
    }
    let current = if !profile.official_account_ref.trim().is_empty() {
        Some(crate::native_auth::resolve_profile_credentials(profile)?.auth_contents)
    } else if owned_by_gateway {
        crate::gateway::store::GatewayStore::default()
            .load()?
            .credential(&credential_ref)
            .map(|latest| latest.auth_contents)
    } else {
        current_auth_contents(store, &profile.id)
    };
    let stored_auth = current.unwrap_or_else(|| expected_auth.clone());
    let stored_generation = stored_auth.clone();
    expected_auth = if native_selected {
        stored_auth.clone()
    } else {
        prefer_live_auth(&stored_auth, live_auth_for_profile(profile, codex_home, native_selected, native_explicit).as_deref())
    };
    if native_selected
        && let Ok(contents) = std::fs::read_to_string(codex_home.join("auth.json"))
        && crate::native_auth::same_account(&contents, &expected_auth)
        && !same_credential_generation(&contents, &expected_auth)
    {
        persist_live_login(codex_home, &contents, &expected_auth, None);
    }
    let login =
        official_login_from_auth_contents(&expected_auth).context("官方登录凭据格式无效")?;
    if (!force_refresh || !same_credential_generation(&initial_auth, &expected_auth))
        && !token_needs_refresh(&login.access_token)
    {
        return Ok(credential(login, &expected_auth));
    }
    if login.refresh_token.trim().is_empty() {
        anyhow::bail!(
            "官方登录成员「{}」的 access token 已过期且没有 refresh token，请重新登录该官方账号",
            profile.name
        );
    }
    let account_key = format!("{}:{}", login.account_id,
        if profile.official_account_ref.trim().is_empty() { &profile.id } else { &profile.official_account_ref });
    if refresh_in_cooldown(&account_key) {
        anyhow::bail!(
            "官方登录凭据刷新刚失败过，暂时跳过（登录可能已在别处失效），请稍后重试或重新登录该官方账号"
        );
    }

    let token_url = token_url_override
        .map(str::to_string)
        .unwrap_or_else(oauth_token_url);
    let proxy = token_refresh_proxy(profile);
    let proxy = crate::http_client::RelayProxy::Address {
        url: proxy.as_deref(),
        no_proxy: profile.gateway_proxy_no_proxy.as_deref(),
    };
    let refreshed = match refresh_codex_tokens(&token_url, &login.refresh_token, proxy).await {
        Ok(tokens) => tokens,
        Err(error) => {
            // live 里可能是更新一代的 refresh token：换它再试一次。
            let retry_auth = live_auth_for_profile(profile, codex_home, native_selected, native_explicit).filter(|contents| {
                crate::native_auth::same_account(&expected_auth, contents)
                    && official_login_from_auth_contents(contents).is_some_and(|live| {
                        !live.refresh_token.is_empty() && live.refresh_token != login.refresh_token
                    })
            });
            match retry_auth {
                Some(contents) => {
                    if native_selected {
                        crate::native_auth::preserve_live_auth(codex_home)?;
                    }
                    let live = official_login_from_auth_contents(&contents)
                        .context("官方登录凭据格式无效")?;
                    match refresh_codex_tokens(&token_url, &live.refresh_token, proxy).await {
                        Ok(tokens) => {
                            expected_auth = crate::native_auth::merge_selected_auth(
                                &expected_auth,
                                Some(&contents),
                            )?;
                            tokens
                        }
                        Err(retry_error) => {
                            mark_refresh_failure(&account_key);
                            return Err(retry_error);
                        }
                    }
                }
                _ => {
                    mark_refresh_failure(&account_key);
                    return Err(error);
                }
            }
        }
    };
    clear_refresh_failure(&account_key);
    let account_id = if refreshed.account_id.trim().is_empty() {
        login.account_id.clone()
    } else {
        refreshed.account_id.clone()
    };
    if !login.account_id.is_empty() && account_id != login.account_id {
        anyhow::bail!("官方登录刷新返回了不同的工作区，未覆盖原凭据");
    }
    let mut updated_auth = auth_with_tokens(
        &expected_auth,
        &refreshed.access_token,
        &refreshed.refresh_token,
        &account_id,
    )?;
    if !refreshed.id_token.is_empty() {
        let mut auth: Value = serde_json::from_str(&updated_auth)?;
        auth["tokens"]["id_token"] = json!(refreshed.id_token);
        updated_auth = serde_json::to_string_pretty(&auth)?;
        if let Some(expected_scope) = crate::native_auth::account_scope(&expected_auth)
            && crate::native_auth::account_scope(&updated_auth).as_deref()
                != Some(expected_scope.as_str())
        {
            anyhow::bail!("官方登录刷新返回了不同的账号身份，未覆盖原凭据");
        }
    }
    if !profile.official_account_ref.trim().is_empty() {
        let written = crate::native_auth::persist_gateway_rotation(
            &profile.official_account_ref,
            if native_selected {
                &expected_auth
            } else {
                &stored_generation
            },
            &updated_auth,
        )?;
        if !written {
            anyhow::bail!("官方登录凭据已被其他操作更新，未覆盖新凭据，请重试");
        }
        if native_selected {
            persist_live_login(codex_home, &expected_auth, &updated_auth, None);
        }
    } else if owned_by_gateway {
        let written = persist_gateway_login(
            &crate::gateway::store::GatewayStore::default(),
            &credential_ref,
            if native_selected {
                &expected_auth
            } else {
                &stored_generation
            },
            &updated_auth,
        )?;
        if !written {
            anyhow::bail!("官方登录凭据已被其他操作更新，未覆盖新凭据，请重试");
        }
        if lent_to_codex || native_selected {
            persist_live_login(
                codex_home, &expected_auth, &updated_auth,
                lent_to_codex.then_some(credential_ref.as_str()),
            );
        }
    } else {
        let written =
            persist_refreshed_login(store, &profile.id, &stored_generation, &updated_auth)?;
        if !written {
            anyhow::bail!("官方登录凭据已被其他操作更新，未覆盖新凭据，请重试");
        }
        if native_selected {
            persist_live_login(codex_home, &expected_auth, &updated_auth, None);
        }
    }
    Ok(OfficialCredential {
        access_token: refreshed.access_token,
        account_id,
        account_scope: crate::native_auth::account_scope(&updated_auth),
    })
}

fn live_auth_for_profile(
    profile: &RelayProfile, home: &Path, native_selected: bool, native_explicit: bool,
) -> Option<String> {
    if native_explicit && !native_selected {
        return None;
    }
    if (gateway_owned(profile) || !profile.official_account_ref.trim().is_empty())
        && !is_lent_to_codex(profile) && !native_selected
    {
        return None;
    }
    std::fs::read_to_string(home.join("auth.json")).ok().filter(|contents| {
        serde_json::from_str::<Value>(contents).ok().is_some_and(|auth| {
            auth.get("auth_mode").and_then(Value::as_str) == Some("chatgpt")
        })
    })
}

fn native_read_only_credential(
    profile: &RelayProfile,
    native_selected: bool,
    native_explicit: bool,
    home: &Path,
    quota_read: bool,
    force_refresh: bool,
) -> Option<anyhow::Result<OfficialCredential>> {
    let live = std::fs::read_to_string(home.join("auth.json")).ok();
    let lent_to_codex = is_lent_to_codex(profile) && !native_explicit;
    let native_session = native_selected || lent_to_codex || !gateway_owned(profile)
        || live.as_deref().is_some_and(|live| {
            crate::native_auth::same_credential_generation(live, &profile.auth_contents)
        });
    let native_owned = is_native_owned_login(profile);
    if !native_owned && !(quota_read && native_session) {
        return None;
    }
    Some((|| {
        let auth = if native_selected
            || (quota_read && native_owned)
            || (!native_explicit && (lent_to_codex || !gateway_owned(profile)))
        {
            prefer_live_auth(&profile.auth_contents, live.as_deref())
        } else {
            profile.auth_contents.clone()
        };
        let login = official_login_from_auth_contents(&auth).context("官方登录凭据格式无效")?;
        if force_refresh || token_needs_refresh(&login.access_token) {
            anyhow::bail!("原生登录凭据需由 Codex 刷新或重新登录；额度查询不会轮换此凭据");
        }
        Ok(credential(login, &auth))
    })())
}

fn current_auth_contents(store: &SettingsStore, profile_id: &str) -> Option<String> {
    let settings = store.load().ok()?;
    settings
        .relay_profiles
        .iter()
        .find(|profile| profile.id == profile_id)
        .map(|profile| profile.auth_contents.clone())
}

/// 官方登录 token 刷新用的代理。网关供应商（`gateway_proxy` 为 Some）的刷新属于这个供应商，
/// 按它自己的代理设置发，没开系统代理时也能刷新（#2775）。直连模式的纯官方登录不走独立代理
/// （与 [`RelayProfile::uses_independent_proxy`] 一致），不读残留的按 id 代理表或
/// `CODEX_PLUS_PROXY`，保持原来的 reqwest 默认行为（系统代理 / 代理环境变量）。
fn token_refresh_proxy(profile: &RelayProfile) -> Option<String> {
    profile.gateway_proxy.as_ref()?;
    crate::relay_proxy::proxy_for_relay(profile)
}

async fn refresh_codex_tokens(
    token_url: &str,
    refresh_token: &str,
    proxy: crate::http_client::RelayProxy<'_>,
) -> anyhow::Result<RefreshedTokens> {
    const TOKEN_RESPONSE_LIMIT: usize = 1024 * 1024;
    let client = crate::http_client::build_with_relay_proxy(
        reqwest::Client::builder()
            .user_agent(format!("CodexPlusPlus/{}", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(30)),
        proxy,
    )?;
    let response = client
        .post(token_url)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", OFFICIAL_OAUTH_CLIENT_ID),
            ("scope", "openid profile email"),
        ])
        .send()
        .await
        .context("官方登录 token 刷新请求失败")?;
    let status = response.status();
    let text = crate::http_client::read_response_text_limited(response, TOKEN_RESPONSE_LIMIT)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let code = extract_error_code(&text);
        if status == reqwest::StatusCode::UNAUTHORIZED
            || status == reqwest::StatusCode::FORBIDDEN
            || matches!(
                code.as_str(),
                "refresh_token_expired" | "refresh_token_reused" | "refresh_token_invalidated"
            )
        {
            anyhow::bail!(
                "官方登录 refresh token 已失效（{}），请在管理器中重新登录该官方账号",
                if code.is_empty() {
                    status.to_string()
                } else {
                    code
                }
            );
        }
        anyhow::bail!("官方登录 token 刷新失败：{status} {text}");
    }
    let value: Value = serde_json::from_str(&text).context("官方登录 token 响应解析失败")?;
    let access_token = string_field(&value, "access_token");
    if access_token.is_empty() {
        anyhow::bail!("官方登录 token 响应缺少 access_token");
    }
    let rotated = string_field(&value, "refresh_token");
    let refresh_token = if rotated.is_empty() {
        refresh_token.to_string()
    } else {
        rotated
    };
    let account_id = value
        .get("id_token")
        .and_then(Value::as_str)
        .and_then(|token| {
            let tokens = serde_json::json!({ "id_token": token });
            Some(account_id_from_tokens(&tokens))
        })
        .unwrap_or_default();
    Ok(RefreshedTokens {
        access_token,
        refresh_token,
        account_id,
        id_token: string_field(&value, "id_token"),
    })
}

fn extract_error_code(text: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return String::new();
    };
    for pointer in ["/error/code", "/error", "/code"] {
        if let Some(code) = value.pointer(pointer).and_then(Value::as_str) {
            let code = code.trim();
            if !code.is_empty() {
                return code.to_string();
            }
        }
    }
    String::new()
}

/// 把刷新后的 tokens 写回供应商快照的 authContents。写失败只记录日志：
/// 当前请求仍用新 token，下一次请求会再刷新。
/// 把 tokens 写进 auth.json 结构（保留其它字段）。
fn auth_with_tokens(
    auth_contents: &str,
    access_token: &str,
    refresh_token: &str,
    account_id: &str,
) -> anyhow::Result<String> {
    let mut value: Value = serde_json::from_str(auth_contents)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| serde_json::json!({ "auth_mode": "chatgpt" }));
    if !value.get("tokens").is_some_and(Value::is_object) {
        value["tokens"] = serde_json::json!({});
    }
    value["tokens"]["access_token"] = serde_json::json!(access_token);
    value["tokens"]["refresh_token"] = serde_json::json!(refresh_token);
    if !account_id.trim().is_empty() {
        value["tokens"]["account_id"] = serde_json::json!(account_id);
    }
    // 刚刷新过：同步刷新时间戳，Codex 据此判断登录态是否可用（#2890）。
    value["last_refresh"] = serde_json::json!(last_refresh_stamp(None));
    Ok(serde_json::to_string_pretty(&value)?)
}

/// 借给 Codex 的账号由网关刷新后，新一代 token 也写回 Codex 的 auth.json（只在仍是同一账号时）。
fn persist_live_login(
    codex_home: &Path,
    expected_auth: &str,
    updated_auth: &str,
    lent_account_ref: Option<&str>,
) {
    let _publication = native_auth_publication_lock();
    let path = codex_home.join("auth.json");
    let result = (|| -> anyhow::Result<()> {
        let contents = std::fs::read_to_string(&path)?;
        if !same_credential_generation(&contents, expected_auth)
            || !crate::native_auth::native_write_allowed(codex_home, updated_auth)
        {
            return Ok(());
        }
        let merged = crate::native_auth::merge_selected_auth(&contents, Some(updated_auth))?;
        let settings = SettingsStore::default().load()?;
        let account_ref = crate::native_auth::selection_account_ref(&settings).or(lent_account_ref);
        crate::native_auth::write_projected_auth(codex_home, account_ref, Some(&contents), &merged)
    })();
    if let Err(error) = result {
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "official_login.lent_refresh_persist_failed",
            serde_json::json!({ "error": error.to_string() }),
        );
    }
}

/// 网关自己登录的账号：刷新结果写回 gateway.json 里同 id 的供应商。
pub(crate) fn persist_gateway_login(
    store: &crate::gateway::store::GatewayStore,
    provider_id: &str,
    expected_auth: &str,
    updated_auth: &str,
) -> anyhow::Result<bool> {
    // 带锁读改写：界面命令同时改 gateway.json 时不会拿旧状态整体覆盖，也不会被它覆盖。
    // `provider_id` 也可以是 `<供应商 id>~<账号 id>`（一家里登录的其余账号）。
    let (_, written) = store.update(|gateway| {
        let Some(current) = gateway.credential(provider_id) else {
            return Ok(false);
        };
        if !same_credential_generation(&current.auth_contents, expected_auth) {
            return Ok(false);
        }
        Ok(gateway.set_credential_auth(provider_id, updated_auth.to_string()))
    })?;
    Ok(written)
}

fn persist_refreshed_login(
    store: &SettingsStore,
    profile_id: &str,
    expected_auth: &str,
    updated_auth: &str,
) -> anyhow::Result<bool> {
    (|| -> anyhow::Result<bool> {
        let mut settings = store.load()?;
        let Some(profile) = settings
            .relay_profiles
            .iter_mut()
            .find(|profile| profile.id == profile_id)
        else {
            return Ok(false);
        };
        if !is_official_login_profile(profile)
            || !profile.official_account_ref.trim().is_empty()
            || !same_credential_generation(&profile.auth_contents, expected_auth)
        {
            return Ok(false);
        }
        profile.auth_contents = updated_auth.to_string();
        store.save(&settings)?;
        Ok(true)
    })()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn legacy_writes_bypass_refresh_lock_but_first_explicit_selection_does_not() {
        let _settings_guard = crate::paths::settings_path_test_guard();
        let temp = tempfile::tempdir().unwrap();
        struct RestoreSettingsPath(Option<std::path::PathBuf>);
        impl Drop for RestoreSettingsPath {
            fn drop(&mut self) {
                crate::paths::set_settings_path_for_tests(self.0.take());
            }
        }
        let settings_path = temp.path().join("settings.json");
        let _restore = RestoreSettingsPath(crate::paths::set_settings_path_for_tests(
            Some(settings_path.clone()),
        ));
        let store = SettingsStore::default();
        let mut settings = crate::settings::BackendSettings::default();
        store.save(&settings).unwrap();
        let before = std::fs::read(&settings_path).unwrap();
        let _refresh = refresh_lock().lock().await;
        let home = crate::codex_home::default_codex_home_dir();
        assert!(native_auth_write_guard(&home).unwrap().is_some());
        for account in [Some("first-explicit-account"), None] {
            assert!(crate::native_auth::set_native_auth_selection(account).is_err());
            assert_eq!(std::fs::read(&settings_path).unwrap(), before);
        }
        settings = store.load().unwrap();
        settings.native_auth_selection = Some(crate::settings::NativeAuthSelection::None);
        store.save(&settings).unwrap();
        assert!(native_auth_write_guard(&home).is_err());
        settings = store.load().unwrap();
        settings.native_auth_selection = Some(crate::settings::NativeAuthSelection::Account {
            account_ref: "explicit-account".into(),
        });
        store.save(&settings).unwrap();
        assert!(native_auth_write_guard(&home).is_err());
        assert!(native_auth_write_guard(temp.path()).unwrap().is_none());
    }

    #[tokio::test]
    async fn first_native_selection_waits_until_a_legacy_publication_finishes() {
        let _refresh = refresh_lock().lock().await;
        let legacy = native_auth_publication_lock();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            finished_tx.send(native_auth_selection_write_guard().is_err()).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(finished_rx.recv_timeout(std::time::Duration::from_millis(50)).is_err());
        drop(legacy);
        assert!(finished_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap());
        worker.join().unwrap();
    }

    #[tokio::test]
    async fn quota_for_native_subscription_reads_fresh_live_token_only_for_same_account() {
        let temp = tempfile::tempdir().unwrap();
        let settings_path = temp.path().join("settings.json");
        let store = SettingsStore::new(settings_path.clone());
        store.save(&crate::settings::BackendSettings::default()).unwrap();
        let auth = |subject, exp| json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "account_id": "test-workspace",
                "access_token": fake_jwt(json!({"sub": subject, "exp": exp})),
                "refresh_token": "test-refresh"
            }
        });
        let mut stored = auth("subscriber", 1);
        stored[GATEWAY_OWNED_MARKER] = json!(true);
        stored[NATIVE_OWNED_MARKER] = json!(true);
        let profile = official_profile(&stored.to_string());
        let auth_path = temp.path().join("auth.json");
        let settings_before = std::fs::read(&settings_path).unwrap();

        for subject in ["other-subscriber", "subscriber"] {
            let live = auth(subject, now_ms() / 1000 + 3600);
            std::fs::write(&auth_path, live.to_string()).unwrap();
            let result = resolve_official_credential_mode(
                &profile, false, &store, temp.path(), None, true,
            ).await;
            if subject == "subscriber" {
                assert_eq!(
                    result.unwrap().access_token,
                    live["tokens"]["access_token"].as_str().unwrap(),
                );
            } else {
                assert!(result.unwrap_err().to_string().contains("不会轮换"));
            }
            assert_eq!(std::fs::read_to_string(&auth_path).unwrap(), live.to_string());
            assert_eq!(std::fs::read(&settings_path).unwrap(), settings_before);
        }
    }

    #[tokio::test]
    async fn usage_reads_and_native_backups_never_rotate_native_tokens() {
        for kind in ["native-backup", "lent", "direct"] {
            let temp = tempfile::tempdir().unwrap();
            let store = SettingsStore::new(temp.path().join("settings.json"));
            let mut auth = json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "account_id": "native-workspace",
                    "access_token": fake_jwt(json!({"exp": 1, "sub": "native-user"})),
                    "refresh_token": "native-refresh-must-not-be-used"
                }
            });
            if kind != "direct" {
                auth[GATEWAY_OWNED_MARKER] = json!(true);
            }
            if kind == "native-backup" {
                auth[NATIVE_OWNED_MARKER] = json!(true);
            } else if kind == "lent" {
                auth[LENT_TO_CODEX_MARKER] = json!(true);
            }
            let original = auth.to_string();
            std::fs::write(temp.path().join("auth.json"), &original).unwrap();
            let profile = official_profile(&original);
            let settings = crate::settings::BackendSettings {
                relay_profiles: vec![profile.clone()],
                ..Default::default()
            };
            store.save(&settings).unwrap();
            let persisted_auth = store.load().unwrap().relay_profiles[0].auth_contents.clone();
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let token_url = format!("http://{}/oauth/token", listener.local_addr().unwrap());
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                resolve_official_credential_mode(
                    &profile, false, &store, temp.path(), Some(&token_url), kind != "native-backup",
                ),
            ).await.expect("native-owned reads must not wait for a refresh response");
            assert!(result.unwrap_err().to_string().contains("不会轮换"), "{kind}");
            assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
            assert_eq!(std::fs::read_to_string(temp.path().join("auth.json")).unwrap(), original);
            assert_eq!(
                store.load().unwrap().relay_profiles[0].auth_contents,
                persisted_auth
            );
        }
    }

    fn fake_jwt(payload: Value) -> String {
        use base64::Engine;
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = engine.encode(br#"{"alg":"none"}"#);
        let body = engine.encode(serde_json::to_vec(&payload).unwrap());
        format!("{header}.{body}.")
    }

    fn official_profile(auth_contents: &str) -> RelayProfile {
        RelayProfile {
            id: "official".to_string(),
            name: "官方登录".to_string(),
            relay_mode: RelayMode::Official,
            auth_contents: auth_contents.to_string(),
            ..RelayProfile::default()
        }
    }

    /// 直连模式的纯官方登录：即使按 id 代理表里残留了这个供应商的代理，token 刷新也不套用；
    /// 网关供应商才按它自己的代理设置（含「直连」）刷新。
    #[test]
    fn token_refresh_proxy_applies_only_to_gateway_providers() {
        let temp = tempfile::tempdir().unwrap();
        let _scope = crate::relay_proxy::ProxyPathTestScope::new(temp.path());
        crate::relay_proxy::set_proxy_for_profile("official", "http://127.0.0.1:9").unwrap();
        let mut profile = official_profile("{}");
        assert_eq!(
            crate::relay_proxy::configured_proxy_for_profile("official").as_deref(),
            Some("http://127.0.0.1:9")
        );
        assert!(!profile.uses_independent_proxy());
        assert_eq!(token_refresh_proxy(&profile), None);

        profile.gateway_proxy = Some("http://127.0.0.1:8".to_string());
        assert_eq!(
            token_refresh_proxy(&profile).as_deref(),
            Some("http://127.0.0.1:8")
        );
        profile.gateway_proxy = Some(crate::relay_proxy::DIRECT_PROXY.to_string());
        assert_eq!(
            token_refresh_proxy(&profile).as_deref(),
            Some(crate::relay_proxy::DIRECT_PROXY)
        );
    }

    /// #2890：网关自己登录的账号快照没有 `last_refresh`，借给 Codex 时要补上，
    /// 否则 Codex 26.1029 报 `Token data is not available`、启动即弹登录页。
    #[test]
    fn lending_member_without_last_refresh_backfills_it_from_token_iat() {
        let access = fake_jwt(json!({ "iat": 1_793_750_400u64, "exp": 1_794_614_400u64 }));
        let member = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": "id",
                "access_token": access,
                "refresh_token": "r",
                "account_id": "acct-1"
            }
        })
        .to_string();
        let merged =
            auth_contents_with_member_login(r#"{"OPENAI_API_KEY":"cpx-gw"}"#, &member, false)
                .expect("成员有凭据时应写出 auth.json");
        let auth: Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(auth["last_refresh"], "2026-11-04T00:00:00.000Z", "{auth}");
        assert_eq!(auth["auth_mode"], "chatgpt");
        assert_eq!(auth["OPENAI_API_KEY"], "cpx-gw");
    }

    #[test]
    fn member_last_refresh_is_kept_when_present() {
        let member = json!({
            "tokens": { "access_token": "a", "refresh_token": "r", "account_id": "acct-1" },
            "last_refresh": "2026-10-01T00:00:00Z"
        })
        .to_string();
        let merged = auth_contents_with_member_login("{}", &member, false).unwrap();
        let auth: Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(auth["last_refresh"], "2026-10-01T00:00:00Z");
    }

    #[test]
    fn refreshed_tokens_stamp_last_refresh() {
        let updated = auth_with_tokens(
            r#"{"auth_mode":"chatgpt","tokens":{}}"#,
            "a2",
            "r2",
            "acct-1",
        )
        .unwrap();
        let auth: Value = serde_json::from_str(&updated).unwrap();
        assert!(
            auth["last_refresh"]
                .as_str()
                .is_some_and(|stamp| stamp.ends_with('Z')),
            "{auth}"
        );
    }

    #[test]
    fn parses_login_from_auth_contents() {
        let login = official_login_from_auth_contents(
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"a","refresh_token":"r","account_id":"acct-1"}}"#,
        )
        .unwrap();
        assert_eq!(login.access_token, "a");
        assert_eq!(login.refresh_token, "r");
        assert_eq!(login.account_id, "acct-1");
    }

    #[test]
    fn rejects_auth_without_tokens() {
        assert!(official_login_from_auth_contents(r#"{"OPENAI_API_KEY":"sk-x"}"#).is_none());
        assert!(
            official_login_from_auth_contents(
                r#"{"tokens":{"access_token":"","refresh_token":""}}"#
            )
            .is_none()
        );
    }

    #[test]
    fn derives_account_id_from_id_token_claims() {
        let id_token = fake_jwt(json!({
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct-claims" }
        }));
        let contents = json!({
            "auth_mode": "chatgpt",
            "tokens": { "access_token": "a", "refresh_token": "r", "id_token": id_token }
        })
        .to_string();
        let login = official_login_from_auth_contents(&contents).unwrap();
        assert_eq!(login.account_id, "acct-claims");
    }

    #[test]
    fn treats_expired_access_token_as_needing_refresh() {
        let expired = fake_jwt(json!({ "exp": now_ms() / 1000 - 60 }));
        let fresh = fake_jwt(json!({ "exp": now_ms() / 1000 + 3600 }));
        assert!(token_needs_refresh(&expired));
        assert!(!token_needs_refresh(&fresh));
        // 无法解析 exp 的 token 不主动刷新，交给 401 触发。
        assert!(!token_needs_refresh("not-a-jwt"));
        assert!(token_needs_refresh(""));
    }

    #[test]
    fn prefers_live_login_for_same_account() {
        let id_token = fake_jwt(json!({"sub":"person-1","iss":"https://auth.openai.com"}));
        let stored_auth = json!({"tokens":{"id_token":id_token,"access_token":"old","refresh_token":"old-refresh","account_id":"acct-1"}}).to_string();
        let live_auth = json!({"tokens":{"id_token":id_token,"access_token":"new","refresh_token":"new-refresh","account_id":"acct-1"}}).to_string();
        let picked =
            official_login_from_auth_contents(&prefer_live_auth(&stored_auth, Some(&live_auth)))
                .unwrap();
        assert_eq!(picked.access_token, "new");

        let other_auth = json!({"tokens":{"access_token":"other","refresh_token":"other-refresh","account_id":"acct-2"}}).to_string();
        assert_eq!(
            official_login_from_auth_contents(&prefer_live_auth(&stored_auth, Some(&other_auth),))
                .unwrap()
                .access_token,
            "old"
        );

        let live_without_refresh =
            json!({"tokens":{"id_token":id_token,"access_token":"new","account_id":"acct-1"}})
                .to_string();
        assert_eq!(
            official_login_from_auth_contents(&prefer_live_auth(
                &stored_auth,
                Some(&live_without_refresh),
            ))
            .unwrap()
            .access_token,
            "old"
        );
        assert_eq!(prefer_live_auth(&stored_auth, None), stored_auth);
    }

    #[test]
    fn extracts_refresh_error_code() {
        assert_eq!(
            extract_error_code(r#"{"error":{"code":"refresh_token_reused"}}"#),
            "refresh_token_reused"
        );
        assert_eq!(
            extract_error_code(r#"{"error":"invalid_grant"}"#),
            "invalid_grant"
        );
        assert_eq!(extract_error_code("plain text"), "");
    }

    #[tokio::test]
    async fn resolve_refreshes_expired_token_and_persists_rotation() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // 本地 token 端点：返回轮换后的 access/refresh token。
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 8192];
            let mut request = Vec::new();
            loop {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n")
                    && String::from_utf8_lossy(&request).contains("grant_type=refresh_token")
                {
                    break;
                }
            }
            let body = r#"{"access_token":"fresh-access","refresh_token":"fresh-refresh"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&request).to_string()
        });

        let temp = tempfile::tempdir().unwrap();
        let settings_path = temp.path().join("settings.json");
        let store = SettingsStore::new(settings_path.clone());
        let expired = fake_jwt(json!({ "exp": now_ms() / 1000 - 60 }));
        let profile = official_profile(&json!({
            "auth_mode": "chatgpt",
            "tokens": { "access_token": expired, "refresh_token": "old-refresh", "account_id": "acct-1" }
        })
        .to_string());
        let mut settings = crate::settings::BackendSettings::default();
        settings.relay_profiles = vec![profile.clone()];
        store.save(&settings).unwrap();

        let credential = resolve_official_credential_with(
            &profile,
            false,
            &store,
            temp.path(),
            Some(&format!("http://{address}/oauth/token")),
        )
        .await
        .unwrap();
        assert_eq!(credential.access_token, "fresh-access");
        assert_eq!(credential.account_id, "acct-1");

        let request = server.join().unwrap();
        assert!(
            request.contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"),
            "{request}"
        );
        assert!(request.contains("refresh_token=old-refresh"), "{request}");

        // 刷新结果（含轮换后的 refresh token）写回快照。
        let persisted = SettingsStore::new(settings_path)
            .load()
            .unwrap()
            .relay_profiles
            .into_iter()
            .find(|profile| profile.id == "official")
            .unwrap();
        let login = official_login_from_auth_contents(&persisted.auth_contents).unwrap();
        assert_eq!(login.access_token, "fresh-access");
        assert_eq!(login.refresh_token, "fresh-refresh");
    }

    /// #2775：供应商单独填了（带用户名密码的）HTTP 代理时，官方登录的 token 刷新要经过它，
    /// 不能只看系统代理，否则没开系统代理时刷新直连 OpenAI 失败。
    #[tokio::test]
    async fn token_refresh_goes_through_the_relays_own_proxy() {
        use base64::Engine;
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // 本地「代理」：收下第一条请求原样记录，再替上游回刷新结果。
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let proxy = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 8192];
            let mut request = Vec::new();
            loop {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n")
                    && String::from_utf8_lossy(&request).contains("grant_type=refresh_token")
                {
                    break;
                }
            }
            let body = r#"{"access_token":"proxied-access","refresh_token":"proxied-refresh"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&request).to_string()
        });

        let temp = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(temp.path().join("settings.json"));
        let expired = fake_jwt(json!({ "exp": now_ms() / 1000 - 60 }));
        let mut profile = official_profile(
            &json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": expired,
                    "refresh_token": "proxy-refresh",
                    "account_id": "acct-proxy-2775"
                }
            })
            .to_string(),
        );
        // 密码里的 @ 按 URL 规则写成 %40，代理认证时要还原。
        profile.gateway_proxy = Some(format!("http://user-2775:p%40ss@{address}"));
        let mut settings = crate::settings::BackendSettings::default();
        settings.relay_profiles = vec![profile.clone()];
        store.save(&settings).unwrap();

        // 上游是个解析不了的域名：不经过代理就到不了。
        let credential = resolve_official_credential_with(
            &profile,
            false,
            &store,
            temp.path(),
            Some("http://auth.codex-plus-2775.invalid/oauth/token"),
        )
        .await
        .unwrap();
        assert_eq!(credential.access_token, "proxied-access");

        let request = proxy.join().unwrap();
        assert!(
            request.starts_with("POST http://auth.codex-plus-2775.invalid/oauth/token "),
            "{request}"
        );
        let expected_auth = format!(
            "basic {}",
            base64::engine::general_purpose::STANDARD.encode("user-2775:p@ss")
        );
        assert!(
            request.lines().any(|line| {
                line.split_once(':').is_some_and(|(name, value)| {
                    name.eq_ignore_ascii_case("proxy-authorization")
                        && value.trim().eq_ignore_ascii_case(&expected_auth)
                })
            }),
            "{request}"
        );
        assert!(request.contains("refresh_token=proxy-refresh"), "{request}");
    }
}
