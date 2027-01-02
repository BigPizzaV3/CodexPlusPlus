use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use codex_plus_core::models::{DeleteResult, SessionRef};
use codex_plus_core::relay_environment::RelayEnvironmentReport;
use codex_plus_core::script_market::{self, MarketScript, ScriptMarketManifest};
use codex_plus_core::session_retention::SessionRetentionPolicy;
use codex_plus_core::session_sources::{
    SessionSourceRule, session_source_rules_revision, validate_session_source_rules,
    validate_source_group_key,
};
use codex_plus_core::settings::{
    BackendSettings, RelayMode, RelayProfile, RelayProtocol, RelaySessionProvider, SettingsStore,
    normalize_provider_sync_provider_list,
};
use codex_plus_core::status::{LaunchStatus, StatusStore};
use codex_plus_core::user_scripts::UserScriptManager;
use codex_plus_data::{RetentionStateStore, UndoInspection, UndoPartInspection, UndoStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri::Emitter;

use crate::install::{self, InstallActionResult};
use crate::gateway_commands;
use crate::session_retention::{self, SessionRetentionStatusPayload};

// 扫描快照仅驻留后端内存，不接受前端指定磁盘路径，不开放给扩展路由。
static AGENT_CACHE_PLAN: OnceLock<Mutex<Option<codex_plus_core::agent_cache::CachePlan>>> =
    OnceLock::new();

#[tauri::command]
pub fn dictation_local_model_status() -> Value {
    codex_plus_core::dictation::local_model_status()
}

/// 听写当前用着（或配好了 Key 的）远程服务：换成本地 SenseVoice 会覆盖它的地址和模型，要先问用户。
fn dictation_has_remote_setup(dictation: &codex_plus_core::settings::DictationSettings) -> bool {
    dictation.provider != codex_plus_core::settings::DictationProvider::SenseVoice
        && (dictation.enabled
            || !dictation.api_key.trim().is_empty()
            || !dictation.api_key_env.trim().is_empty())
}

/// 在 Claude Desktop 页面内启用共享的离线语音服务；只更新听写字段，不覆盖其它设置。
/// 已在用远程语音服务时不直接覆盖：返回 `needsReplaceConfirm`，用户确认后带 `replaceRemote` 再调。
#[tauri::command]
pub fn enable_local_sensevoice_for_claude(replace_remote: Option<bool>) -> CommandResult<Value> {
    match SettingsStore::default().load() {
        Ok(settings) if !settings.enhancements_enabled => {
            return failed(
                "请先在 Codex++ 设置中启用增强总开关，再准备共享语音服务。",
                json!({}),
            );
        }
        Ok(settings)
            if dictation_has_remote_setup(&settings.dictation) && replace_remote != Some(true) =>
        {
            return failed(
                "语音识别当前用的是远程服务，换成本地 SenseVoice 会替换它的地址和模型。",
                json!({ "needsReplaceConfirm": true, "model": settings.dictation.model }),
            );
        }
        Ok(_) => {}
        Err(error) => return failed(&format!("读取 Codex++ 设置失败：{error}"), json!({})),
    }
    match SettingsStore::default().update(json!({
        "dictation": {
            "enabled": true,
            "provider": "sensevoice",
            "baseUrl": "local://sensevoice",
            "model": "SenseVoiceSmall (INT8)",
        }
    })) {
        Ok(settings) => {
            codex_plus_core::settings::notify_external_settings_change();
            sync_resident_helper();
            ok(
                "已启用本地 SenseVoice 语音服务。",
                json!({
                    "enabled": settings.dictation.enabled,
                    "provider": settings.dictation.provider,
                    "baseUrl": settings.dictation.base_url,
                    "model": settings.dictation.model,
                }),
            )
        }
        Err(error) => failed(&format!("启用本地 SenseVoice 失败：{error}"), json!({})),
    }
}

/// 只注册为管理器命令，不开放给用户脚本或公开 HTTP 路由。
#[tauri::command]
pub async fn download_dictation_local_model() -> CommandResult<Value> {
    match codex_plus_core::dictation::prepare_local_model().await {
        Ok(state) => ok("本地 SenseVoice 模型下载并校验完成。", state),
        Err(error) => failed(&error.message, json!({})),
    }
}

#[tauri::command]
pub fn load_global_dictation_hotkey() -> CommandResult<Value> {
    ok(
        "全局听写热键设置已读取。",
        serde_json::to_value(codex_plus_core::global_dictation::load_config())
            .unwrap_or_else(|_| json!({})),
    )
}

#[tauri::command]
pub fn set_global_dictation_hotkey(enabled: bool, hotkey: String) -> CommandResult<Value> {
    let config = codex_plus_core::global_dictation::GlobalDictationConfig {
        enabled,
        hotkey: hotkey.trim().to_string(),
    };
    match crate::global_dictation::save_and_apply_config(&config) {
        Ok(()) => ok(
            if enabled {
                "全局听写热键已开启。"
            } else {
                "全局听写热键已关闭。"
            },
            serde_json::to_value(config).unwrap_or_else(|_| json!({})),
        ),
        Err(error) => failed(
            &format!("更新全局听写热键失败：{error:#}"),
            serde_json::to_value(codex_plus_core::global_dictation::load_config())
                .unwrap_or_else(|_| json!({})),
        ),
    }
}

#[tauri::command]
pub async fn claude_local_status() -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(codex_plus_core::claude_local_backend::status).await {
        Ok(Ok(status)) => ok(
            "Claude 原版本地模式状态已读取。",
            serde_json::to_value(status).unwrap_or_else(|_| json!({})),
        ),
        Ok(Err(error)) => failed(&error.to_string(), json!({})),
        Err(error) => failed(&format!("Claude 状态读取失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_local_configure(
    config: codex_plus_core::settings::ClaudeLocalSettings,
) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || {
        let status = codex_plus_core::claude_local_backend::configure(config)?;
        sync_resident_helper();
        Ok::<_, anyhow::Error>(status)
    })
    .await
    {
        Ok(Ok(status)) => ok(
            "Claude 本地模式设置已保存。",
            serde_json::to_value(status).unwrap_or_else(|_| json!({})),
        ),
        Ok(Err(error)) => failed(&error.to_string(), json!({})),
        Err(error) => failed(&format!("Claude 设置失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_local_action(action: String) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || {
        codex_plus_core::claude_local_backend::perform(&action)
    })
    .await
    {
        Ok(Ok(payload)) => ok(
            &payload.message,
            serde_json::to_value(payload.status).unwrap_or_else(|_| json!({})),
        ),
        Ok(Err(error)) => failed(&error.to_string(), json!({})),
        Err(error) => failed(&format!("Claude 本地模式操作失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_localization_status() -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(codex_plus_core::claude_localization::status).await {
        Ok(Ok(status)) => ok(
            "补丁 Desktop 状态已读取。",
            serde_json::to_value(status).unwrap_or_else(|_| json!({})),
        ),
        Ok(Err(error)) => failed(&error.to_string(), json!({})),
        Err(error) => failed(&format!("Claude 检测失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_localization_bash_timeout_status() -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(codex_plus_core::claude_localization::bash_timeout_status).await {
        Ok(status) => ok("Claude Bash 加载状态已读取。", serde_json::to_value(status).unwrap_or_else(|_| json!({}))),
        Err(error) => failed(&format!("Claude Bash 状态读取失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_localization_action(
    app: tauri::AppHandle,
    action: String,
) -> CommandResult<Value> {
    use tauri::Emitter;
    let result = tauri::async_runtime::spawn_blocking(move || {
        let result = codex_plus_core::claude_localization::perform_with_progress(
            &action,
            &move |percent, message| {
                let _ = app.emit(
                    "claude-localization-progress",
                    json!({ "percent": percent, "message": message }),
                );
            },
        );
        // 刚制作好副本或刚启动副本时，语音入口需要 helper 在线（见 sync_resident_helper）。
        if result.is_ok() {
            sync_resident_helper();
        }
        result
    })
    .await;
    match result {
        Ok(Ok(payload)) => ok(
            &payload.message,
            serde_json::to_value(payload.status).unwrap_or_else(|_| json!({})),
        ),
        Ok(Err(error)) => failed(&error.to_string(), json!({})),
        Err(error) => failed(&format!("补丁 Desktop 操作失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_localization_set_voice_input(enabled: bool) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || {
        let status = codex_plus_core::claude_localization::set_voice_input(enabled);
        // 打开时立即拉起 helper；关闭时不停，helper 可能还在给协议代理用。
        if enabled && status.is_ok() {
            sync_resident_helper();
        }
        status
    })
    .await
    {
        Ok(Ok(status)) => ok(
            if enabled {
                "语音输入已开启。"
            } else {
                "语音输入已关闭。"
            },
            serde_json::to_value(status).unwrap_or_else(|_| json!({})),
        ),
        Ok(Err(error)) => failed(&error.to_string(), json!({})),
        Err(error) => failed(&format!("Claude 设置失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_localization_set_extensions(enabled: bool) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || {
        codex_plus_core::claude_localization::set_extensions_enabled(enabled)
    })
    .await
    {
        Ok(Ok(status)) => ok(
            if enabled {
                "Claude 拓展已开启，重启补丁版后应用。"
            } else {
                "Claude 拓展已关闭，重启补丁版后应用。"
            },
            serde_json::to_value(status).unwrap_or_else(|_| json!({})),
        ),
        Ok(Err(error)) => failed(&error.to_string(), json!({})),
        Err(error) => failed(&format!("Claude 设置失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_localization_set_localization(enabled: bool) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || {
        codex_plus_core::claude_localization::set_localization(enabled)
    })
    .await
    {
        Ok(Ok(status)) => ok(
            if enabled {
                "界面汉化已开启。"
            } else {
                "界面汉化已关闭。"
            },
            serde_json::to_value(status).unwrap_or_else(|_| json!({})),
        ),
        Ok(Err(error)) => failed(&error.to_string(), json!({})),
        Err(error) => failed(&format!("Claude 设置失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_localization_set_computer_use(enabled: bool) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || {
        codex_plus_core::claude_localization::set_computer_use(enabled)
    })
    .await
    {
        Ok(Ok(status)) => ok(
            if enabled {
                "Computer Use 已勾选；重新准备副本后生效。"
            } else {
                "Computer Use 已关闭；重新准备副本后移除。"
            },
            serde_json::to_value(status).unwrap_or_else(|_| json!({})),
        ),
        Ok(Err(error)) => failed(&error.to_string(), json!({})),
        Err(error) => failed(&format!("Claude 设置失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_localization_set_bash_timeout(
    timeout: codex_plus_core::settings::ClaudeBashTimeoutSettings,
) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || {
        codex_plus_core::claude_localization::set_bash_timeout(timeout)
    }).await {
        Ok(Ok(status)) => ok(
            "Bash 时间限制设置已保存；重启补丁版后生效。",
            serde_json::to_value(status).unwrap_or_else(|_| json!({})),
        ),
        Ok(Err(error)) => failed(&error.to_string(), json!({})),
        Err(error) => failed(&format!("Claude 设置失败：{error}"), json!({})),
    }
}

/// Claude 增强的轻量状态：生效方式和两种方式共用的设置。不探测副本和进程，切页面时随便读。
fn claude_enhance_payload() -> anyhow::Result<Value> {
    let settings = codex_plus_core::settings::SettingsStore::default().load()?;
    Ok(json!({
        "delivery": codex_plus_core::claude_localization::enhance_delivery(&settings),
        "bashTimeout": settings.claude_app_bash_timeout,
        "claudeExtensions": settings.claude_app_extensions,
    }))
}

fn claude_enhance_result(message: &str, result: anyhow::Result<Value>) -> CommandResult<Value> {
    match result {
        Ok(payload) => ok(message, payload),
        Err(error) => failed(&format!("{error:#}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_enhance_status() -> CommandResult<Value> {
    claude_enhance_result("Claude 增强状态已读取。", claude_enhance_payload())
}

#[tauri::command]
pub async fn claude_enhance_set_delivery(mode: String) -> CommandResult<Value> {
    let result = codex_plus_core::claude_localization::set_enhance_delivery(&mode)
        .and_then(|_| claude_enhance_payload());
    claude_enhance_result("生效方式已保存。", result)
}

/// 只存设置、不探测副本：完整功能模式页改 Bash 时限用（副本页仍走 claude_localization_set_bash_timeout）。
#[tauri::command]
pub async fn claude_enhance_set_bash_timeout(
    mut timeout: codex_plus_core::settings::ClaudeBashTimeoutSettings,
) -> CommandResult<Value> {
    let result = (|| {
        timeout.normalize();
        let store = codex_plus_core::settings::SettingsStore::default();
        let mut settings = store.load()?;
        settings.claude_app_bash_timeout = timeout;
        store.save(&settings)?;
        claude_enhance_payload()
    })();
    claude_enhance_result("Bash 时间限制已保存，重新启动 Claude 后生效。", result)
}

/// claude-local 读取列表时已刷新完整功能模式的注入计划，再把补丁副本那份也换成新的。
fn page_extensions_payload(extensions: Vec<codex_plus_core::claude_local_backend::PageExtensionInfo>) -> Value {
    codex_plus_core::claude_localization::refresh_page_injection();
    // pageStatus：Claude 页面回报的各拓展加载结果，按脚本 key；「万物皆拓展」里 Codex++ 拓展目录的那几行也用它。
    json!({ "extensions": extensions, "pageStatus": codex_plus_core::claude_local_backend::page_status() })
}

async fn page_extensions_result(message: &str) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(|| {
        codex_plus_core::claude_local_backend::try_page_extensions().map(page_extensions_payload)
    }).await {
        Ok(Ok(payload)) => ok(message, payload),
        Ok(Err(error)) => failed(&format!("读取页面扩展失败：{error:#}"), json!({})),
        Err(error) => failed(&format!("读取页面扩展失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_page_extensions() -> CommandResult<Value> {
    page_extensions_result("页面扩展已读取。").await
}

#[tauri::command]
pub async fn claude_page_extension_enable(id: String, enabled: bool) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || {
        codex_plus_core::claude_local_backend::set_page_extension_enabled(&id, enabled)
    })
    .await
    {
        Ok(Ok(list)) => ok(
            if enabled { "扩展已启用，刷新 Claude 页面后生效。" } else { "扩展已停用，刷新 Claude 页面后生效。" },
            page_extensions_payload(list),
        ),
        Ok(Err(error)) => failed(&format!("{error:#}"), json!({})),
        Err(error) => failed(&format!("设置扩展失败：{error}"), json!({})),
    }
}

/// 宿主在同一事务内完成新装和启用，更新保留原开关。
fn page_install_message(imported: &codex_plus_core::claude_local_backend::PageExtensionImported) -> String {
    let manifest = &imported.manifest;
    match &imported.replaced {
        Some(old) => format!("「{}」已从 {old} 更新到 {}。", manifest.name, manifest.version),
        None => format!("「{}」已安装并启用，刷新 Claude 页面后生效。", manifest.name),
    }
}

#[tauri::command]
pub async fn claude_page_extension_import(
    window: tauri::WebviewWindow,
    path: String,
) -> CommandResult<Value> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed("请从管理器主窗口操作。", json!({}));
    }
    match tauri::async_runtime::spawn_blocking(move || {
        codex_plus_core::claude_local_backend::import_page_extension(std::path::Path::new(&path))
    })
    .await
    {
        Ok(Ok(imported)) => page_extensions_result(&page_install_message(&imported)).await,
        Ok(Err(error)) => failed(&format!("{error:#}"), json!({})),
        Err(error) => failed(&format!("导入扩展失败：{error}"), json!({})),
    }
}

/// 保存一个装在 Claude 页面扩展目录里的拓展包（codexpp.json）的配置。
#[tauri::command]
pub async fn claude_page_extension_config(id: String, values: serde_json::Map<String, Value>) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || codex_plus_core::claude_local_backend::set_page_extension_config(&id, &values)).await {
        Ok(Ok(list)) => ok("设置已保存，刷新 Claude 页面后生效。", page_extensions_payload(list)),
        Ok(Err(error)) => failed(&format!("{error:#}"), json!({})),
        Err(error) => failed(&format!("保存设置失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_page_extension_remove(id: String) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || codex_plus_core::claude_local_backend::remove_page_extension(&id)).await {
        Ok(Ok(name)) => page_extensions_result(&format!("「{name}」已删除。")).await,
        Ok(Err(error)) => failed(&format!("{error:#}"), json!({})),
        Err(error) => failed(&format!("删除扩展失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_page_extension_open_folder() -> CommandResult<Value> {
    match codex_plus_core::claude_local_backend::open_page_extension_folder() {
        Ok(()) => ok("已打开扩展文件夹。", json!({})),
        Err(error) => failed(&format!("{error:#}"), json!({})),
    }
}

#[tauri::command]
pub async fn claude_page_extension_market() -> CommandResult<Value> {
    match codex_plus_core::claude_page_market::fetch().await {
        Ok(entries) => ok("扩展市场已读取。", json!({ "entries": entries })),
        Err(error) => failed(&format!("{error:#}"), json!({ "entries": [] })),
    }
}

#[tauri::command]
pub async fn claude_page_extension_install(
    entry: codex_plus_core::claude_page_market::MarketEntry,
    confirmed_downgrade: Option<codex_plus_core::claude_local_backend::PageExtensionDowngrade>,
) -> CommandResult<Value> {
    match codex_plus_core::claude_page_market::install_with_confirmation(&entry, confirmed_downgrade).await {
        Ok(imported) => page_extensions_result(&page_install_message(&imported)).await,
        Err(error) => {
            let downgrade = error.downcast_ref::<codex_plus_core::claude_local_backend::PageExtensionDowngrade>();
            failed(&format!("{error:#}"), json!({ "downgrade": downgrade }))
        }
    }
}

#[tauri::command]
pub async fn scan_agent_cache() -> CommandResult<Value> {
    let result = tauri::async_runtime::spawn_blocking(|| -> anyhow::Result<Value> {
        let mut slot = AGENT_CACHE_PLAN
            .get_or_init(|| Mutex::new(None))
            .lock()
            .map_err(|_| anyhow::anyhow!("缓存扫描状态不可用"))?;
        *slot = None;
        let plan = codex_plus_core::agent_cache::scan_default_with_backups(
            codex_plus_data::BackupStore::visit_expired_backups,
        )?;
        let report = serde_json::to_value(&plan.report)?;
        *slot = Some(plan);
        Ok(json!({ "report": report }))
    })
    .await;
    match result {
        Ok(Ok(payload)) => ok("缓存扫描完成。", payload),
        Ok(Err(error)) => failed(&error.to_string(), json!({})),
        Err(error) => failed(&format!("缓存扫描失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn clean_agent_cache(
    scan_id: String,
    group_ids: Vec<String>,
    confirmed: bool,
) -> CommandResult<Value> {
    let result = tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<Value> {
        anyhow::ensure!(confirmed, "尚未确认清理。");
        let mut slot = AGENT_CACHE_PLAN
            .get_or_init(|| Mutex::new(None))
            .lock()
            .map_err(|_| anyhow::anyhow!("缓存扫描状态不可用"))?;
        let plan = slot
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("请先扫描缓存。"))?;
        plan.validate_selection(&scan_id, &group_ids, SystemTime::now())?;
        // 持锁消费快照，阻止并行扫描/清理和重复执行。
        let plan = slot
            .take()
            .ok_or_else(|| anyhow::anyhow!("请先扫描缓存。"))?;
        let result = plan.clean(&scan_id, &group_ids, confirmed)?;
        Ok(json!({ "result": result }))
    })
    .await;
    match result {
        Ok(Ok(payload)) => ok("缓存清理完成。", payload),
        Ok(Err(error)) => failed(&error.to_string(), json!({})),
        Err(error) => failed(&format!("缓存清理失败：{error}"), json!({})),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandResult<T>
where
    T: Serialize,
{
    pub status: String,
    pub message: String,
    #[serde(flatten)]
    pub payload: T,
}

#[derive(Debug, Clone, Serialize)]
pub struct VersionPayload {
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PathState {
    pub status: String,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OverviewPayload {
    pub codex_app: PathState,
    pub codex_version: Option<String>,
    pub silent_shortcut: PathState,
    pub management_shortcut: PathState,
    pub latest_launch: Option<LaunchStatus>,
    pub runtime_health: crate::runtime_health::RuntimeHealth,
    pub current_version: String,
    pub update_status: String,
    pub settings_path: String,
    pub logs_path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingsPayload {
    pub revision: String,
    pub settings: BackendSettings,
    pub settings_path: String,
    pub user_scripts: Value,
}

/// 托盘快捷面板需要的设置摘要。这里不能复用 `SettingsPayload`，因为完整设置包含 API Key、登录快照和自定义请求头。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrayRelayProfile {
    pub id: String,
    pub name: String,
    pub model: String,
    pub base_url: String,
    pub protocol: RelayProtocol,
    pub relay_mode: codex_plus_core::settings::RelayMode,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraySettingsPayload {
    pub relay_profiles_enabled: bool,
    pub active_relay_id: String,
    pub relay_profiles: Vec<TrayRelayProfile>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WeixinQrPayload {
    pub qr_generation: u64,
    pub qr_status: String,
    pub qr_content: String,
    pub qr_svg: String,
    pub account_id: String,
    pub linked_user_id: String,
    pub has_token: bool,
}

#[derive(Default)]
struct WeixinQrState {
    generation: u64,
    session: Option<WeixinQrSession>,
}

#[derive(Clone)]
struct WeixinQrSession {
    base_url: String,
    route_tag: String,
    qr_code: String,
    qr_content: String,
    qr_svg: String,
}

struct WeixinRuntime {
    stop: Arc<AtomicBool>,
    codex_path: codex_plus_core::connect::WeixinCodexPath,
    outbound: codex_plus_core::connect::outbound::OutboundPolicy,
    finished: tokio::sync::watch::Receiver<bool>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DreamSkinRuntimeRequest {
    pub debug_port: u16,
    #[serde(default = "default_dream_skin_helper_port")]
    pub helper_port: u16,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DreamSkinThemeActivationRequest {
    pub draft: codex_plus_core::dream_skin_library::DreamSkinThemeDraft,
    pub debug_port: u16,
    #[serde(default = "default_dream_skin_helper_port")]
    pub helper_port: u16,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DreamSkinThemeActivationPayload {
    pub library: codex_plus_core::dream_skin_library::DreamSkinThemeLibrary,
    pub runtime: codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus,
    pub saved_for_next_launch: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DreamSkinMarketPayload {
    pub schema_version: u8,
    pub updated_at: String,
    pub repository_url: String,
    pub cached: bool,
    pub warning: String,
    pub themes: Vec<codex_plus_core::dream_skin_market::DreamSkinMarketTheme>,
}

pub type DreamSkinCommunityPayload =
    codex_plus_core::dream_skin_community::DreamSkinCommunityCatalog;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingDreamSkinCommunityPayload {
    pub version_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CcsProviderEntry {
    pub source_id: String,
    pub name: String,
    pub base_url: String,
    pub protocol: codex_plus_core::settings::RelayProtocol,
    pub has_key: bool,
}

#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CcsProvidersPayload {
    pub db_path: String,
    pub configured_db_path: String,
    pub fallback_reason: Option<String>,
    pub preview_revision: String,
    pub skipped: usize,
    pub providers: Vec<CcsProviderEntry>,
    /// 已经导入过的条目（`sourceId`），导入对话框里标「已导入」、默认不勾。
    pub imported: Vec<String>,
}

/// 「从第三方导入」里 Magpie 的一条供应商。不带 Key：列表只用来勾选，导入时后端再读一次。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MagpieProviderEntry {
    pub source_id: String,
    pub name: String,
    pub base_url: String,
    pub protocol: codex_plus_core::settings::RelayProtocol,
    /// 在 Magpie 里关掉了。
    pub disabled: bool,
    pub has_key: bool,
    pub imported: bool,
}

/// 「把 Magpie 当作一个上游」那一条：指向 Magpie 本地网关的地址。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MagpieGatewayEntry {
    pub source_id: String,
    pub base_url: String,
    pub imported: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MagpieProvidersPayload {
    /// 实际读的 `providers.json`。
    pub path: String,
    /// 这个文件在不在（不在就是没装 Magpie，或还没在里面加过供应商）。
    pub found: bool,
    /// 可以复制过来的各家供应商。
    pub providers: Vec<MagpieProviderEntry>,
    /// 把 Magpie 本身当作一个上游；没装 Magpie 时没有。
    pub gateway: Option<MagpieGatewayEntry>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingProviderImportPayload {
    pub pending: Option<codex_plus_core::provider_import::ProviderImportRequest>,
    /// pending 文件内容的指纹：确认 / 取消时带回，后端比对一致才动手。
    pub fingerprint: Option<String>,
}

impl PendingProviderImportPayload {
    fn empty() -> Self {
        Self {
            pending: None,
            fingerprint: None,
        }
    }

    fn from_pending(pending: Option<codex_plus_core::provider_import::PendingProviderImport>) -> Self {
        match pending {
            Some(pending) => Self {
                pending: Some(pending.request),
                fingerprint: Some(pending.fingerprint),
            },
            None => Self::empty(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSessionsPayload {
    pub db_path: String,
    pub db_paths: Vec<String>,
    pub sessions: Vec<codex_plus_data::LocalSession>,
    pub offset: usize,
    pub limit: usize,
    pub has_more: bool,
    /// 筛选后的会话总数。
    pub total_count: usize,
    /// 筛选结果里每个项目的会话数（不受分页影响），按项目分组时显示整个项目的数量。
    pub projects: Vec<LocalSessionProjectCount>,
    pub source_groups: Vec<codex_plus_data::SessionSourceGroupSummary>,
    pub source_group_key: Option<String>,
    pub source_rules_revision: String,
    /// 本页对应的搜索词和归档筛选，界面据此判断结果是不是当前条件的。
    pub query: String,
    pub archived: Option<bool>,
}

impl LocalSessionsPayload {
    fn empty(offset: usize, limit: usize) -> Self {
        Self {
            db_path: String::new(),
            db_paths: Vec::new(),
            sessions: Vec::new(),
            offset,
            limit,
            has_more: false,
            total_count: 0,
            projects: Vec::new(),
            source_groups: Vec::new(),
            source_group_key: None,
            source_rules_revision: String::new(),
            query: String::new(),
            archived: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSessionProjectCount {
    pub path: String,
    pub count: usize,
}

const DEFAULT_LOCAL_SESSIONS_PAGE_SIZE: usize = 50;
const MAX_LOCAL_SESSIONS_PAGE_SIZE: usize = 100;

fn default_local_sessions_page_size() -> usize {
    DEFAULT_LOCAL_SESSIONS_PAGE_SIZE
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListLocalSessionsRequest {
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_local_sessions_page_size")]
    pub limit: usize,
    /// 搜索词：标题、目录、会话 ID、供应商里每个词都出现才算命中。在全部会话里搜，不只是当前页。
    #[serde(default)]
    pub query: String,
    /// 只看某个项目目录下的会话。
    #[serde(default)]
    pub cwd: Option<String>,
    /// `true` 只看已归档，`false` 只看未归档，不传看全部。
    #[serde(default)]
    pub archived: Option<bool>,
    #[serde(default)]
    pub source_group_key: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSourceGroupSessionsRequest {
    pub source_group_key: String,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub archived: Option<bool>,
    #[serde(default)]
    pub expected_source_rules_revision: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSessionSourceRulesRequest {
    pub rules: Vec<SessionSourceRule>,
    #[serde(default)]
    pub expected_revision: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSessionSourceRulesPayload {
    pub rules: Vec<SessionSourceRule>,
    pub source_rules_revision: String,
    pub settings_revision: String,
    #[serde(default)]
    pub disabled_policy_group_keys: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SaveSessionRetentionPolicyRequest {
    pub policy: SessionRetentionPolicy,
    #[serde(default)]
    pub expected_revision: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSessionRetentionPolicyPayload {
    pub policies: Vec<SessionRetentionPolicy>,
    pub settings_revision: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRetentionOperationRequest {
    pub operation_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionRetentionUndoPayload {
    #[serde(flatten, with = "UndoInspectionWire")]
    inspection: UndoInspection,
}

// CommandResult owns the top-level `status`; keep the undo status distinct on the wire.
#[derive(Serialize)]
#[serde(remote = "UndoInspection", rename_all = "camelCase")]
struct UndoInspectionWire {
    operation_id: String,
    thread_id: String,
    #[serde(rename = "undoStatus")]
    status: UndoStatus,
    parts: Vec<UndoPartInspection>,
    can_undo: bool,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListProjectSessionsRequest {
    #[serde(default)]
    pub cwd: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteLocalSessionRequest {
    pub session_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub db_path: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteLocalSessionsRequest {
    #[serde(default)]
    pub sessions: Vec<DeleteLocalSessionRequest>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletedLocalSession {
    pub session_id: String,
    pub title: String,
    pub deleted: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteLocalSessionsPayload {
    pub results: Vec<DeletedLocalSession>,
    pub succeeded: usize,
    pub failed: usize,
    /// 这次删除的全部备份，交给 `undo_delete_local_sessions` 一次恢复；没有可恢复的备份时为空。
    pub undo_token: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveLocalSessionsRequest {
    #[serde(default)]
    pub sessions: Vec<codex_plus_data::LocalSession>,
    #[serde(default)]
    pub archived: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayPayload {
    pub authenticated: bool,
    pub auth_source: String,
    pub account_label: Option<String>,
    pub config_path: String,
    pub configured: bool,
    pub requires_openai_auth: bool,
    pub has_bearer_token: bool,
    pub backup_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayFilesPayload {
    pub config_path: String,
    pub auth_path: String,
    pub config_contents: String,
    pub auth_contents: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelaySwitchPayload {
    pub settings: BackendSettings,
    pub relay: RelayPayload,
    pub settings_path: String,
    pub user_scripts: Value,
    /// 实时配置 endpoint 被外部改过而停下时才有，前端据此弹窗让用户选择（#2666）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_conflict: Option<LiveConflictPayload>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveConflictPayload {
    pub profile_id: String,
    pub profile_name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsBackfillPayload {
    pub settings: BackendSettings,
    /// 回填因实时 endpoint 被外部改过而停下（#2666）；随后的切换会弹窗处理，前端不必再提示一次。
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub live_conflict: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextEntriesPayload {
    pub settings: BackendSettings,
    pub entries: codex_plus_core::relay_config::CodexContextEntries,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveContextEntriesPayload {
    pub entries: codex_plus_core::relay_config::CodexContextEntries,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractRelayCommonConfigPayload {
    pub common_config_contents: String,
    pub profile_config_contents: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayProfileTestPayload {
    pub http_status: u16,
    pub endpoint: String,
    pub response_preview: String,
    pub protocol_valid: bool,
    pub completion_status: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepwiseTestPayload {
    pub item_count: usize,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayProfileModelsPayload {
    pub models: Vec<String>,
    pub endpoint: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDoctorCheck {
    pub id: String,
    pub title: String,
    pub status: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDoctorPayload {
    pub profile_name: String,
    pub model: String,
    pub summary: String,
    pub recommendation: String,
    pub checks: Vec<ProviderDoctorCheck>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvConflictsPayload {
    pub conflicts: Vec<codex_plus_core::env_conflicts::EnvConflict>,
    /// 本机回环中转地址遇上 Codex 的 SSH 远端连接时的转发提示（issue #1195）。
    pub ssh_remote_loopback: Option<codex_plus_core::ssh_remote_loopback::SshRemoteLoopbackNotice>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveEnvConflictsRequest {
    pub names: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveEnvConflictsPayload {
    pub removed: Vec<codex_plus_core::env_conflicts::EnvConflictRemoval>,
    pub backup_path: Option<String>,
    pub remaining: Vec<codex_plus_core::env_conflicts::EnvConflict>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveRelayFileRequest {
    pub kind: String,
    pub contents: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackfillRelayProfileRequest {
    pub settings: BackendSettings,
    pub profile_id: String,
    #[serde(default)]
    pub adopt_provider_identity: bool,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextSettingsRequest {
    pub settings: BackendSettings,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextEntryRequest {
    pub settings: BackendSettings,
    pub kind: String,
    pub id: String,
    pub toml_body: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextDeleteRequest {
    pub settings: BackendSettings,
    pub kind: String,
    pub id: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractRelayCommonConfigRequest {
    pub config_contents: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchRequest {
    #[serde(default)]
    pub app_path: String,
    #[serde(default = "default_debug_port")]
    pub debug_port: u16,
    #[serde(default = "default_helper_port")]
    pub helper_port: u16,
    #[serde(default)]
    pub sync_active_relay: bool,
}

/// 启动一个与管理器当前实例完全隔离的 Codex Desktop 实例。
///
/// 这个入口故意不复用 `launch_codex_plus`：后者只管理默认 CODEX_HOME，且
/// launcher/helper 的生命周期是单例。多开实例通过隐藏 worker 进程复用完整的
/// Codex++ launcher/injection 链，并给每个供应商分配独立的 CODEX_HOME、SQLite、
/// Electron user-data-dir 和 CDP/helper 端口。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMultiLaunchRequest {
    /// 前端当前设置快照。省略时读取磁盘上的设置；API key 等不可序列化字段
    /// 会从磁盘中同 id 的 profile 补回。
    #[serde(default)]
    pub settings: Option<BackendSettings>,
    #[serde(default)]
    pub profile_id: String,
    /// 同一身份再次点击会复用这个目录，默认使用 profile id。
    #[serde(default)]
    pub instance_id: String,
    #[serde(default)]
    pub app_path: String,
    /// 为 0 时按 instance id 选择一个可用端口。
    #[serde(default)]
    pub debug_port: u16,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMultiWorkerOptions {
    #[serde(default)]
    pub instance_id: String,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub user_data_dir: String,
    pub app_path: String,
    pub debug_port: u16,
    pub helper_port: u16,
    /// 实例自己的 Codex++ 状态目录。
    ///
    /// 多开隔离原先靠给 worker 换 `HOME`，但这只在 Unix 成立：`directories` 在
    /// Windows 上用 `SHGetKnownFolderPath(FOLDERID_Profile)`，完全不读 `HOME`，
    /// 于是 worker 会读写主实例的 `settings.json` / `latest-status.json`，
    /// 多开专用设置（含 `--user-data-dir`）从未被读取。这里改成 worker 自己以
    /// 显式路径为准（同时仍设置 `CODEX_PLUS_STATE_DIR` 覆盖子进程）。
    #[serde(default)]
    pub state_dir: String,
}

/// 一个已经由「Codex 多开」创建过的实例。记录文件放在实例自己的隔离目录，
/// 因此管理器重启后仍然可以找回它，不依赖当前进程内存。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMultiInstance {
    pub instance_id: String,
    #[serde(default)]
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<codex_plus_core::multi_worker::CodexInstanceIdentity>,
    pub profile_id: String,
    pub profile_name: String,
    pub pid: Option<u32>,
    /// Windows worker 的进程创建身份；旧清单缺失时不按 PID 强制终止。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_birth_id: Option<u64>,
    pub debug_port: u16,
    pub helper_port: u16,
    pub status: String,
    pub running: bool,
    pub started_at_ms: u64,
    pub is_main: bool,
    pub app_path: Option<String>,
    pub codex_home: Option<String>,
    pub sqlite_home: Option<String>,
    pub user_data_dir: Option<String>,
    /// 该实例是否启用纯 API 下的 Local 登录兼容层。
    #[serde(default)]
    pub chatgpt_compat_enabled: bool,
    /// worker 写入的启动结果，用于把「起不来」如实反映到界面。
    ///
    /// 旧版 manifest 没有这个字段，`serde(default)` 保证升级后仍能读出来。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_result: Option<CodexMultiLaunchResult>,
}

/// 多开 worker 的启动结果（落盘在实例目录，父进程按需读取）。
///
/// 多开的 worker 是独立进程，stdout/stderr 被丢弃，父进程只能靠这个文件知道
/// 「实例到底起没起来」，否则界面会在窗口根本没出现时显示「运行中」。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMultiLaunchResult {
    #[serde(default)]
    pub instance_id: String,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub helper_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<codex_plus_core::multi_worker::CodexInstanceIdentity>,
    /// 成功或失败都写一条；`failed` 表示激活/就绪校验没过。
    pub status: String,
    pub message: String,
    #[serde(default)]
    pub finished_at_ms: u64,
    #[serde(default)]
    pub debug_port: Option<u16>,
    #[serde(default)]
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMultiInstancesPayload {
    pub instances: Vec<CodexMultiInstance>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMultiInstanceRequest {
    pub instance_id: String,
    pub generation: u64,
    pub started_at_ms: u64,
    pub pid: Option<u32>,
}

impl CodexMultiInstanceRequest {
    // 只把客户端提供的旧快照用于核对，实际停止目标始终取自锁内重新加载的清单。
    fn matches(&self, current: &CodexMultiInstance) -> bool {
        !current.is_main
            && self.instance_id == current.instance_id
            && self.generation == current.generation
            && self.started_at_ms == current.started_at_ms
            && self.pid == current.pid
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreCodexWindowRequest {
    pub instance_id: String,
    pub is_main: bool,
    pub generation: u64,
    pub started_at_ms: u64,
    pub debug_port: u16,
    pub window_id: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogRequest {
    #[serde(default = "default_log_lines")]
    pub lines: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogsPayload {
    pub path: String,
    pub text: String,
    pub lines: usize,
    pub truncated: bool,
    pub file_size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticsPayload {
    pub report: String,
}

const SETTINGS_BACKUP_SCHEMA: u8 = 1;
// 导出文档多一层缩进和时间戳。内部设置仍须通过与落盘相同的大小检查。
const MAX_SETTINGS_BACKUP_BYTES: usize = 2 * codex_plus_core::settings::MAX_SETTINGS_FILE_BYTES;

#[derive(Debug, Serialize, Deserialize)]
struct SettingsExportDocument {
    schema: u8,
    exported_at_ms: u64,
    settings: BackendSettings,
}

#[derive(Debug, Clone, Serialize)]
pub struct WatcherPayload {
    pub enabled: bool,
    pub disabled_flag: String,
    pub start_minimized: bool,
    pub start_codex: bool,
    pub start_codex_on_open: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdsPayload {
    pub version: u64,
    pub ads: Vec<Value>,
    /// 单条兼容字段，保留给仍使用旧格式的管理端消费者。
    #[serde(rename = "topAd", skip_serializing_if = "Option::is_none")]
    pub top_ad: Option<Value>,
    /// 独立于推荐池的置顶赞助位，支持概览横幅轮播。
    #[serde(rename = "topAds", skip_serializing_if = "Vec::is_empty")]
    pub top_ads: Vec<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScriptMarketPayload {
    pub market: Value,
    pub user_scripts: Value,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillsPayload {
    pub skills: Vec<codex_plus_core::skills::SkillEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scoped_id: Option<String>,
    pub overview_only: bool,
    pub inventory_ok: bool,
    pub repos: Vec<codex_plus_core::skills::SkillRepo>,
    pub repository_skills: Vec<codex_plus_core::skills::SkillEntry>,
    pub repo_counts: std::collections::BTreeMap<String, usize>,
    pub backups: Vec<codex_plus_core::skills::SkillBackup>,
    pub backups_ok: bool,
    /// 单个仓库拉取失败不该让整块面板空掉，把错误单独带回前端提示。
    pub repo_errors: Vec<String>,
    pub skills_dir: String,
    pub codex_skills_dir: String,
    pub shared_skills_dir: Option<PathBuf>,
    /// Codex 之外各 Agent 的 skills 目录（Agent id → 目录），前端用来标列头的提示。
    pub agent_skills_dirs: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartupPayload {
    pub show_update: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolEntry {
    /// 工具的稳定标识，如 `codex` / `grok`。
    pub id: String,
    pub name: String,
    /// 该工具的配置根目录，UI 上作为副标题展示。
    pub home_dir: String,
    /// 供应商 profile 的写盘能力是否已接好；未接好的工具在 UI 上显示为不可切。
    pub switchable: bool,
    pub active: bool,
    /// 该工具当前选中的供应商名，没配置时为 None。
    pub active_relay_name: Option<String>,
    /// 该工具名下已保存的供应商数量。
    pub relay_count: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsPayload {
    pub tools: Vec<ToolEntry>,
    pub active_tool: String,
}

/// 列出所有已注册的工具及其当前状态，供顶栏切换条渲染。
///
/// 注意：这里只读，不写盘。切换「当前聚焦的工具」由 save_settings 负责，
/// 因为那只是 UI 状态，不该触发任何配置文件写入。
#[tauri::command]
pub fn list_tools() -> CommandResult<ToolsPayload> {
    let settings = SettingsStore::default().load().unwrap_or_default();
    let tools = codex_plus_core::tools::tool_specs()
        .into_iter()
        .map(|spec| {
            let (active_relay_name, relay_count) = tool_provider_summary(&settings, &spec.id);
            ToolEntry {
                id: spec.id.as_str().to_string(),
                name: spec.name,
                home_dir: spec.home_dir,
                switchable: spec.switchable,
                active: settings.active_tool == spec.id,
                active_relay_name,
                relay_count,
            }
        })
        .collect();

    let payload = ToolsPayload {
        tools,
        active_tool: settings.active_tool.as_str().to_string(),
    };
    ok("工具列表已加载。", payload)
}

/// 工具栏提示里的「当前供应商 / 供应商数」。Claude 的供应商存在独立文件里。
fn tool_provider_summary(
    settings: &BackendSettings,
    id: &codex_plus_core::tools::ToolId,
) -> (Option<String>, usize) {
    use codex_plus_core::tools::{ToolId, claude};
    if *id == ToolId::Claude {
        return claude::load(&claude::ClaudeContext::default_paths())
            .map(|payload| {
                let name = payload
                    .providers
                    .iter()
                    .find(|provider| provider.id == payload.current_id)
                    .map(|provider| provider.name.clone());
                (name, payload.providers.len())
            })
            .unwrap_or((None, 0));
    }
    let config = settings.tool_config(id);
    let active_relay_name = config
        .relay_profiles
        .iter()
        .find(|profile| profile.id == config.active_relay_id)
        .map(|profile| profile.name.clone());
    (active_relay_name, config.relay_profiles.len())
}

#[tauri::command]
pub fn backend_version() -> CommandResult<VersionPayload> {
    ok(
        "后端版本已读取。",
        VersionPayload {
            version: codex_plus_core::version::VERSION.to_string(),
        },
    )
}

#[tauri::command]
pub fn startup_options() -> CommandResult<StartupPayload> {
    ok(
        "启动参数已读取。",
        StartupPayload {
            show_update: startup_should_show_update(),
        },
    )
}

#[tauri::command]
pub fn consume_pending_manager_navigation()
-> Result<Option<codex_plus_core::manager_navigation::ManagerNavigationIntent>, String> {
    // 轻量模式可能要重建 WebView，保留意图直到主窗口拿到它。
    if crate::PENDING_CODEX_WINDOWS.swap(false, std::sync::atomic::Ordering::AcqRel) {
        return Ok(Some(codex_plus_core::manager_navigation::ManagerNavigationIntent {
            page: "multiLaunch".into(),
            section: None,
        }));
    }
    codex_plus_core::manager_navigation::consume_pending_manager_navigation()
        .map_err(|error| error.to_string())
}

pub fn startup_should_show_update() -> bool {
    should_show_update(
        std::env::args(),
        std::env::var("CODEX_PLUS_SHOW_UPDATE").ok().as_deref(),
    )
}

fn should_show_update<I, S>(args: I, env_value: Option<&str>) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter().any(|arg| arg.as_ref() == "--show-update") || env_value == Some("1")
}

/// 只查 Codex 桌面端进程还在不在，给前端定期轻量轮询用（#2778：在 Codex 自己的窗口里
/// 退出后，侧栏和顶栏仍显示「运行中 / 停止 Codex」）。不读设置、不探测端口，状态变了
/// 前端再走完整的 `load_overview`。后台任务失败返回 None，前端忽略这一轮。
#[tauri::command]
pub async fn codex_app_running() -> Option<bool> {
    tauri::async_runtime::spawn_blocking(|| {
        !codex_plus_core::watcher::find_codex_processes().is_empty()
    })
    .await
    .ok()
}

#[tauri::command]
pub async fn load_overview() -> CommandResult<OverviewPayload> {
    let payload = tauri::async_runtime::spawn_blocking(load_overview_payload).await;
    let Ok((codex_app_path, entrypoints, latest_launch, runtime_health)) = payload else {
        return failed(
            "概览后台任务失败。",
            OverviewPayload {
                codex_app: path_state(None),
                codex_version: None,
                silent_shortcut: path_state(None),
                management_shortcut: path_state(None),
                latest_launch: None,
                runtime_health: crate::runtime_health::RuntimeHealth::unavailable(),
                current_version: codex_plus_core::version::VERSION.to_string(),
                update_status: "not_checked".to_string(),
                settings_path: codex_plus_core::paths::default_settings_path()
                    .to_string_lossy()
                    .to_string(),
                logs_path: codex_plus_core::paths::default_diagnostic_log_path()
                    .to_string_lossy()
                    .to_string(),
            },
        );
    };
    ok(
        "概览已加载。",
        OverviewPayload {
            codex_version: codex_app_path
                .as_deref()
                .and_then(codex_plus_core::app_paths::codex_app_version),
            codex_app: path_state(codex_app_path),
            silent_shortcut: shortcut_state(entrypoints.silent_shortcut),
            management_shortcut: shortcut_state(entrypoints.management_shortcut),
            latest_launch,
            runtime_health,
            current_version: codex_plus_core::version::VERSION.to_string(),
            update_status: "not_checked".to_string(),
            settings_path: codex_plus_core::paths::default_settings_path()
                .to_string_lossy()
                .to_string(),
            logs_path: codex_plus_core::paths::default_diagnostic_log_path()
                .to_string_lossy()
                .to_string(),
        },
    )
}

#[tauri::command]
pub async fn launch_codex_plus(request: LaunchRequest) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || {
        let _guard = match try_acquire_launch_guard() {
            Ok(guard) => guard,
            Err(message) => return failed(message, json!({})),
        };
        spawn_codex_plus_launch(request, "启动任务已在后台开始，可稍后查看概览状态。")
    })
    .await
    {
        Ok(result) => result,
        Err(error) => failed(&format!("启动后台任务失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn launch_codex_multi_instance(request: CodexMultiLaunchRequest) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || {
        launch_codex_multi_instance_blocking(request)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => failed(&format!("启动 Codex 多开实例失败：{error}"), json!({})),
    }
}

fn launch_codex_multi_instance_blocking(request: CodexMultiLaunchRequest) -> CommandResult<Value> {
    let _operation = multi_instance_mutation_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    launch_codex_multi_instance_locked(request, None)
}

fn multi_instance_launch_profile(
    settings: &BackendSettings,
    stored: &BackendSettings,
    profile_id: &str,
) -> anyhow::Result<RelayProfile> {
    let mut profile = settings.relay_profiles.iter()
        .find(|profile| profile.id == profile_id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("供应商身份不存在：{profile_id}"))?;
    anyhow::ensure!(
        profile.relay_mode != RelayMode::Aggregate,
        "Codex 多开暂不支持需要共享本地聚合代理的供应商，请选择纯 API 或官方身份。"
    );
    anyhow::ensure!(
        !profile.model_routes.iter().any(|route| {
            !route.model.trim().is_empty() || !route.target_relay_id.trim().is_empty()
        }),
        "Codex 多开暂不支持模型路由，请选择单一上游供应商。"
    );
    anyhow::ensure!(
        matches!(
            profile.protocol,
            codex_plus_core::settings::RelayProtocol::Responses
                | codex_plus_core::settings::RelayProtocol::ChatCompletions
        ),
        "此供应商的协议暂不支持多开。"
    );
    // 前端传来的设置会省略密钥，只能从相同供应商补回。
    if let Some(saved) = stored.relay_profiles.iter().find(|saved| saved.id == profile_id) {
        if profile.api_key.trim().is_empty() {
            profile.api_key = saved.api_key.clone();
        }
        if profile.auth_contents.trim().is_empty() {
            profile.auth_contents = saved.auth_contents.clone();
        }
    }
    Ok(profile)
}

fn launch_codex_multi_instance_locked(
    request: CodexMultiLaunchRequest,
    restart: Option<&CodexMultiInstance>,
) -> CommandResult<Value> {
    let stored_settings = match SettingsStore::default().load() {
        Ok(settings) => settings,
        Err(error) => return failed(&format!("读取供应商设置失败：{error}"), json!({})),
    };
    let settings = request.settings.as_ref().unwrap_or(&stored_settings);
    let profile_id = if request.profile_id.trim().is_empty() {
        settings.active_relay_id.clone()
    } else {
        request.profile_id.trim().to_string()
    };
    let profile = match multi_instance_launch_profile(settings, &stored_settings, &profile_id) {
        Ok(profile) => profile,
        Err(error) => return failed(&error.to_string(), json!({ "profileId": profile_id })),
    };

    let instance_id = if request.instance_id.trim().is_empty() {
        profile_id.clone()
    } else {
        request.instance_id.trim().to_string()
    };
    let fail_preflight = |error: anyhow::Error| {
        failed(
            &format!("多开实例启动检查失败：{error:#}"),
            json!({"instanceId": instance_id, "profileId": profile_id}),
        )
    };
    let root = match multi_instance_root(&instance_id) {
        Ok(root) => root,
        Err(error) => return fail_preflight(error),
    };
    let codex_home = root.join("codex-home");
    let sqlite_home = root.join("sqlite-home");
    let worker_home = root.join("worker-home");
    let worker_state_dir = worker_home.join(".codex-session-delete");
    let default_home = codex_plus_core::relay_config::default_codex_home_dir();
    let common_config = if settings.relay_profiles_enabled {
        settings.relay_common_config_contents.as_str()
    } else {
        ""
    };
    let preflight = (|| -> anyhow::Result<_> {
        let manifest = read_multi_instance_manifest(&root)?;
        if let Some(existing) = &manifest {
            anyhow::ensure!(
                !existing.is_main && existing.instance_id == instance_id,
                "该实例目录已属于另一个身份，请使用不同的实例名称。"
            );
        }
        let options = load_multi_instance_options(&root, &instance_id)?;
        let slug = root.file_name().and_then(|name| name.to_str())
            .ok_or_else(|| anyhow::anyhow!("多开实例目录无效"))?;
        let user_data_dir = std::path::absolute(multi_instance_user_data_dir(slug))?;
        for dir in [&root, &worker_home, &worker_state_dir, &codex_home, &sqlite_home, &user_data_dir] {
            anyhow::ensure!(
                !dir.is_symlink() && (!dir.try_exists()? || dir.is_dir()),
                "多开实例工作目录无效：{}", dir.display()
            );
        }
        let app_dir = codex_plus_core::app_paths::resolve_codex_app_dir_with_saved(
            (!request.app_path.trim().is_empty()).then(|| Path::new(request.app_path.trim())),
            Some(settings.codex_app_path.as_str()),
        ).ok_or_else(|| anyhow::anyhow!("未找到 Codex Desktop，请先设置应用路径。"))?;
        let app_dir = std::path::absolute(app_dir)?;
        let executable = codex_plus_core::app_paths::build_codex_executable(&app_dir);
        // WindowsApps 的 ACL 可能不允许枚举包内 exe，包目录存在时由激活流程最终确认。
        anyhow::ensure!(
            executable.is_file() || (cfg!(windows) && app_dir.is_dir()),
            "Codex 可执行文件不存在：{}", executable.display()
        );
        check_multi_instance_profile(&codex_home, &default_home, &profile, common_config)?;
        if let Some(bytes) = read_multi_instance_file(&codex_home.join("config.toml"))? {
            let config = std::str::from_utf8(&bytes)?;
            if options.disable_windows_sandbox {
                multi_instance_sandbox_config(config, true)?;
            } else {
                codex_plus_core::relay_config::parse_isolated_instance_config(config)?;
            }
        }
        read_multi_instance_state(&codex_home)?;
        SettingsStore::new(worker_state_dir.join("settings.json")).load()?;
        if let Some(target) = restart {
            let current = manifest.as_ref().ok_or_else(|| anyhow::anyhow!("多开实例清单缺失"))?;
            anyhow::ensure!(
                current.generation == target.generation
                    && current.started_at_ms == target.started_at_ms
                    && current.profile_id == target.profile_id
                    && current.pid == target.pid
                    && current.identity == target.identity,
                "实例已换代，请刷新后重试。"
            );
            stop_multi_instance_lifecycle(&root, target)?;
        }
        let previous = manifest.map(|_| load_multi_instance_manifest(&root)).transpose()?;
        Ok((previous, user_data_dir, app_dir, executable))
    })();
    let (previous, user_data_dir, app_dir, executable) = match preflight {
        Ok(prepared) => prepared,
        Err(error) => return fail_preflight(error),
    };
    if previous.as_ref().is_some_and(|previous| {
        !multi_instance_is_running(previous)
            && previous.pid.is_some_and(|pid| {
                matches!(
                    codex_plus_core::watcher::inspect_process_instance(pid),
                    codex_plus_core::watcher::ProcessInstanceState::Running { .. }
                )
            })
    }) {
        return failed(
            "已有多开 worker 尚未退出，请等待其退出后重试。",
            json!({"instanceId": instance_id}),
        );
    }
    if previous.as_ref().is_some_and(|instance| {
        instance.identity.is_none()
            && (codex_plus_core::cdp::endpoint_available(instance.debug_port)
                || instance.pid.is_some_and(|pid| {
                    matches!(
                        codex_plus_core::watcher::inspect_process_instance(pid),
                        codex_plus_core::watcher::ProcessInstanceState::Running { .. }
                    )
                }))
    }) {
        return failed(
            "旧多开清单无法确认进程身份，请手动关闭该实例后重新启动。",
            json!({"instanceId": instance_id}),
        );
    }
    let generation = current_timestamp_ms().max(
        previous
            .as_ref()
            .map_or(1, |instance| instance.generation.saturating_add(1)),
    );
    if let Some(existing) = &previous {
        if multi_instance_is_running(existing) {
            // 运行中的实例不会重新写入供应商配置（#2754：改了 Key 再点「启动」仍用旧配置），
            // 明确告诉用户要点「重启」，前端据 alreadyRunning 直接展示这句提示。
            return ok(
                "Codex 多开实例已经在运行；如刚修改过供应商或 API Key，请在「当前运行实例」中点「重启」使新配置生效。",
                json!({
                    "alreadyRunning": true,
                    "instanceId": existing.instance_id,
                    "generation": existing.generation,
                    "startedAtMs": existing.started_at_ms,
                    "profileId": existing.profile_id,
                    "pid": existing.pid,
                    "debugPort": existing.debug_port,
                    "helperPort": existing.helper_port,
                    "codexHome": existing.codex_home,
                    "sqliteHome": existing.sqlite_home,
                    "userDataDir": existing.user_data_dir,
                    "appPath": existing.app_path
                }),
            );
        }
        if !multi_instance_relaunch_is_safe_with(existing, stale_multi_instance_is_absent) {
            return failed(
                "旧实例的进程或数据目录仍在使用，或暂时无法确认已释放；请关闭旧实例后重试。",
                json!({"instanceId": instance_id}),
            );
        }
    }
    // 先分配端口，再生成 config.toml。Chat Completions 通过实例专属协议代理
    // 转换，配置里的本地 base_url 必须与这个 helper 端口一致。
    let debug_port = select_multi_instance_port(request.debug_port, &instance_id);
    let helper_port = select_multi_instance_port(
        debug_port.saturating_add(1),
        &format!("{instance_id}-helper"),
    );
    // 生成配置、登录及 worker 快照之前复核代次，并一直锁到启动清单发布完成。
    let _lifecycle = match std::fs::create_dir_all(&root)
        .map_err(anyhow::Error::from)
        .and_then(|_| codex_plus_core::multi_worker::lock_instance_lifecycle(&root))
    {
        Ok(lock) => lock,
        Err(error) => return fail_preflight(error),
    };
    let current = match read_multi_instance_manifest(&root) {
        Ok(current) => current,
        Err(error) => return fail_preflight(error),
    };
    if !multi_instance_launch_unchanged(&instance_id, previous.as_ref(), current.as_ref()) {
        return failed("实例已换代，请刷新后重试。", json!({}));
    }
    let options = match load_multi_instance_options(&root, &instance_id) {
        Ok(options) => options,
        Err(error) => return fail_preflight(error),
    };
    // 首启途中失败时也保留完整 ID。后续重试能区分本实例和旧版截断后重名的目录。
    if current.is_none() && options.instance_id.is_empty() {
        let owner = CodexMultiInstanceOptions {
            instance_id: instance_id.clone(),
            ..Default::default()
        };
        if let Err(error) = serde_json::to_vec_pretty(&owner)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| {
                codex_plus_core::settings::atomic_write(&multi_instance_options_path(&root), &bytes)
            })
        {
            return fail_preflight(error);
        }
    }
    if let Err(error) = std::fs::create_dir_all(&codex_home)
        .and_then(|_| std::fs::create_dir_all(&sqlite_home))
        .and_then(|_| std::fs::create_dir_all(&user_data_dir))
        .and_then(|_| std::fs::create_dir_all(&worker_state_dir))
    {
        return failed(
            &format!("创建 Codex 多开隔离目录失败：{error}"),
            json!({ "instanceId": instance_id }),
        );
    }

    let proxy_snapshot = match codex_plus_core::relay_proxy::snapshot_instance_proxy(
        &profile_id, &worker_state_dir,
    ) {
        Ok(guard) => guard,
        Err(error) => return fail_preflight(error),
    };
    if let Err(error) = codex_plus_core::relay_features::snapshot_instance_features(&profile_id, &worker_state_dir) {
        return fail_preflight(error);
    }
    // 纯 API 实例写入的是去掉 ChatGPT 登录态后的 profile（#2794），worker 设置也用它。
    let profile = match write_multi_instance_codex_home(
        &codex_home,
        &default_home,
        &profile,
        common_config,
        helper_port,
        settings.relay_preserve_nonprovider_settings,
    ) {
        Ok(profile) => profile,
        Err(error) => {
            return failed(
                &format!("应用供应商到多开实例失败：{error}"),
                json!({
                    "profileId": profile_id,
                    "codexHome": codex_home.to_string_lossy()
                }),
            );
        }
    };
    if let Err(error) = absolutize_multi_instance_model_catalog(&codex_home) {
        return failed(
            &format!("修正多开实例 model_catalog_json 路径失败：{error}"),
            json!({ "profileId": profile_id, "codexHome": codex_home.to_string_lossy() }),
        );
    }
    if let Err(error) = remove_invalid_multi_instance_mcp_servers(&codex_home) {
        return failed(
            &format!("清理多开实例无效 MCP 配置失败：{error}"),
            json!({ "profileId": profile_id, "codexHome": codex_home.to_string_lossy() }),
        );
    }
    if let Err(error) = seed_multi_instance_state(&codex_home, &default_home)
    {
        return failed(
            &format!("写入多开实例首次启动状态失败：{error}"),
            json!({ "profileId": profile_id, "codexHome": codex_home.to_string_lossy() }),
        );
    }
    // 生成配置会重写 config.toml，按实例选项把「关闭 Windows 沙箱」再写回去（#3259）。
    if options.disable_windows_sandbox
        && let Err(error) = write_multi_instance_sandbox_features(&codex_home, true)
    {
        return failed(
            &format!("写入多开实例的沙箱设置失败：{error}"),
            json!({ "profileId": profile_id, "codexHome": codex_home.to_string_lossy() }),
        );
    }

    let launcher_guard_port = select_multi_instance_port(0, &format!("{instance_id}-guard"));
    let worker_settings_path = worker_state_dir.join("settings.json");
    let mut worker_settings = settings.clone();
    let worker_store = SettingsStore::new(worker_settings_path);
    let previous_worker_settings = match worker_store.load() {
        Ok(settings) => settings,
        Err(error) => {
            return failed(
                &format!("读取多开独立设置失败：{error}"),
                json!({"instanceId": instance_id}),
            );
        }
    };
    worker_settings.settings_revision = previous_worker_settings.settings_revision.clone();
    if previous.is_some()
        && (previous_worker_settings
            .codex_app_dream_skin_image_path
            .trim()
            .is_empty()
            || codex_plus_core::dream_skin::is_managed_dream_skin_image(
                Path::new(&previous_worker_settings.codex_app_dream_skin_image_path),
                &worker_state_dir,
            ))
    {
        worker_settings.codex_app_dream_skin_enabled =
            previous_worker_settings.codex_app_dream_skin_enabled;
        worker_settings.codex_app_dream_skin_paused =
            previous_worker_settings.codex_app_dream_skin_paused;
        worker_settings.codex_app_dream_skin_theme =
            previous_worker_settings.codex_app_dream_skin_theme;
        worker_settings.codex_app_dream_skin_theme_config =
            previous_worker_settings.codex_app_dream_skin_theme_config;
        worker_settings.codex_app_dream_skin_image_path =
            previous_worker_settings.codex_app_dream_skin_image_path;
    } else {
        match codex_plus_core::dream_skin_library::prepare_instance_theme_snapshot(
            &codex_plus_core::paths::default_app_state_dir(),
            &worker_state_dir,
            settings,
        ) {
            Ok(snapshot) => {
                worker_settings.codex_app_dream_skin_theme_config = snapshot.config;
                worker_settings.codex_app_dream_skin_image_path = snapshot.active_image_path;
            }
            Err(error) => {
                return failed(
                    &format!("复制实例主题快照失败：{error}"),
                    json!({"instanceId": instance_id}),
                );
            }
        }
    }
    worker_settings.codex_app_path = app_dir.to_string_lossy().to_string();
    // 主窗口选择的是主网关里的账号，独立实例始终使用其自己的登录文件。
    worker_settings.native_auth_selection = None;
    worker_settings.chatgpt_compat_enabled = options.chatgpt_compat_enabled;
    worker_settings.chatgpt_compat_restore = false;
    worker_settings.active_relay_id = profile.id.clone();
    worker_settings.relay_profiles = vec![profile.clone()];
    worker_settings.aggregate_relay_profiles.clear();
    worker_settings.active_aggregate_relay_id.clear();
    worker_settings.provider_sync_enabled = false;
    // 直连协议也可能需要独立代理。按与 launcher 相同的条件允许修正实际 helper 端口。
    worker_settings.relay_profiles_enabled = worker_settings.active_relay_uses_protocol_proxy()
        || (profile.relay_mode == RelayMode::Official && profile.official_mix_api_key);
    worker_settings.codex_extra_args = multi_instance_extra_args(&settings.codex_extra_args);
    worker_settings
        .codex_extra_args
        .push(format!("--user-data-dir={}", user_data_dir.display()));
    if let Err(error) = worker_store.save(&worker_settings) {
        return failed(
            &format!("保存多开 launcher 设置失败：{error}"),
            json!({ "instanceId": instance_id }),
        );
    }
    drop(proxy_snapshot);
    let worker_options_path = root.join("worker-options.json");
    let worker_options = CodexMultiWorkerOptions {
        instance_id: instance_id.clone(),
        generation,
        user_data_dir: user_data_dir.to_string_lossy().into_owned(),
        app_path: app_dir.to_string_lossy().to_string(),
        debug_port,
        helper_port,
        state_dir: worker_state_dir.to_string_lossy().to_string(),
    };
    let worker_options_bytes = match serde_json::to_vec_pretty(&worker_options) {
        Ok(bytes) => bytes,
        Err(error) => {
            return failed(
                &format!("序列化多开 worker 参数失败：{error}"),
                json!({ "instanceId": instance_id }),
            );
        }
    };
    let manager_executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            return failed(
                &format!("定位多开 launcher 可执行文件失败：{error}"),
                json!({ "instanceId": instance_id }),
            );
        }
    };
    let shared_config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| codex_plus_core::user_dirs::BaseDirs::new().map(|dirs| dirs.home_dir().join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    let ((requests, worker_output), (worker_input, replies)) =
        match std::io::pipe().and_then(|requests| Ok((requests, std::io::pipe()?))) {
            Ok(pipes) => pipes,
            Err(error) => {
                return failed(
                    &format!("创建多开 worker 管道失败：{error}"),
                    json!({ "instanceId": instance_id }),
                );
            }
        };
    let mut command = std::process::Command::new(manager_executable);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(codex_plus_core::windows_create_no_window());
    }
    command
        .arg("--codex-plus-multi-worker")
        .arg(&worker_options_path)
        .env("HOME", &worker_home)
        .env_remove("CODEX_ELECTRON_USER_DATA_PATH")
        .env("CODEX_HOME", &codex_home)
        .env("CODEX_SQLITE_HOME", &sqlite_home)
        .env("CODEX_PLUS_MULTI_INSTANCE", "1")
        .env("CODEX_PLUS_INSTANCE_ID", &instance_id)
        .env("CODEX_PLUS_INSTANCE_LABEL", &profile.name)
        .env(
            "CODEX_PLUS_LAUNCHER_GUARD_PORT",
            launcher_guard_port.to_string(),
        )
        .env("CODEX_PLUS_PROTOCOL_PROXY_PORT", helper_port.to_string())
        .env("XDG_CONFIG_HOME", &shared_config_home)
        .env(
            codex_plus_core::paths::STATE_DIR_ENV,
            worker_state_dir.as_os_str(),
        )
        .stdin(worker_input)
        .stdout(worker_output)
        .stderr(std::process::Stdio::null());
    if let Err(error) =
        codex_plus_core::settings::atomic_write(&worker_options_path, &worker_options_bytes)
    {
        return failed(
            &format!("保存多开 worker 参数失败：{error}"),
            json!({ "instanceId": instance_id }),
        );
    }
    let discard_new_options = || {
        if previous.is_none()
            && std::fs::read(&worker_options_path).is_ok_and(|bytes| bytes == worker_options_bytes)
        {
            let _ = std::fs::remove_file(&worker_options_path);
        }
    };
    // 回执按 generation 过滤，保留旧结果也不会混淆新启动。
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            discard_new_options();
            return failed(
                &format!("启动 Codex 多开实例失败：{error}"),
                json!({ "executable": executable.to_string_lossy() }),
            );
        }
    };
    drop(command);
    let pid = child.id();
    let worker_birth_id = codex_plus_core::multi_worker::worker_birth_id(&child);
    crate::remote_control_worker::serve(requests, replies);
    // 后台回收直接子进程，自然退出和崩溃都不会留下僵尸；不阻塞启动或停止 worker。
    let _ = reap_multi_worker(child);
    let instance = CodexMultiInstance {
        instance_id: instance_id.clone(),
        generation,
        window_id: None,
        identity: None,
        profile_id: profile_id.clone(),
        profile_name: profile.name.clone(),
        pid: Some(pid),
        worker_birth_id,
        debug_port,
        helper_port,
        status: "starting".to_string(),
        // 这里只说「worker 已拉起」。真正的可用性由调试端口与启动结果文件决定，
        // 否则 Windows 上起不来时界面会一直显示「运行中」。
        running: false,
        started_at_ms: current_timestamp_ms(),
        is_main: false,
        app_path: Some(app_dir.to_string_lossy().to_string()),
        codex_home: Some(codex_home.to_string_lossy().to_string()),
        sqlite_home: Some(sqlite_home.to_string_lossy().to_string()),
        user_data_dir: Some(user_data_dir.to_string_lossy().to_string()),
        chatgpt_compat_enabled: options.chatgpt_compat_enabled,
        launch_result: None,
    };
    if let Err(error) = save_multi_instance_manifest(&root, &instance) {
        let _ = terminate_multi_worker(pid, &worker_options_path, worker_birth_id);
        discard_new_options();
        return failed(
            &format!("保存 Codex 多开实例信息失败：{error}"),
            json!({ "instanceId": instance_id }),
        );
    }
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "manager.multi_instance_started",
        json!({
            "instance_id": instance_id,
            "profile_id": profile_id,
            "debug_port": debug_port,
            "helper_port": helper_port,
            "codex_home": codex_home,
            "sqlite_home": sqlite_home,
            "user_data_dir": user_data_dir,
            "pid": pid
        }),
    );
    ok(
        "Codex 多开实例已启动。",
        json!({
            "instanceId": instance_id,
            "generation": instance.generation,
            "startedAtMs": instance.started_at_ms,
            "profileId": profile_id,
            "pid": pid,
            "debugPort": debug_port,
            "homeDir": codex_home.to_string_lossy(),
            "codexHome": codex_home.to_string_lossy(),
            "sqliteHome": sqlite_home.to_string_lossy(),
            "userDataDir": user_data_dir.to_string_lossy(),
            "appPath": app_dir.to_string_lossy()
        }),
    )
}

#[tauri::command]
pub async fn list_codex_multi_instances() -> CommandResult<CodexMultiInstancesPayload> {
    match tauri::async_runtime::spawn_blocking(list_codex_multi_instances_blocking).await {
        Ok(result) => result,
        Err(error) => failed(
            &format!("读取 Codex 运行实例失败：{error}"),
            CodexMultiInstancesPayload {
                instances: Vec::new(),
            },
        ),
    }
}

fn list_codex_multi_instances_blocking() -> CommandResult<CodexMultiInstancesPayload> {
    let _operation = multi_instance_mutation_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    collect_codex_multi_instances()
}

fn collect_codex_multi_instances() -> CommandResult<CodexMultiInstancesPayload> {
    let mut instances = Vec::new();
    if let Ok(settings) = SettingsStore::default().load()
        && let Ok(Some(latest)) = StatusStore::default().load_latest()
        && let Some(debug_port) = latest.debug_port
    {
        // 主实例同样以端口为准：`find_codex_processes_for_debug_port` 在 Windows 上
        // 不区分端口，用它会让主实例行在任何 Codex 进程存在时都显示运行中。
        let running = codex_plus_core::cdp::endpoint_available(debug_port);
        if running {
            let profile = settings
                .relay_profiles
                .iter()
                .find(|profile| profile.id == settings.active_relay_id);
            instances.push(CodexMultiInstance {
                instance_id: "main".to_string(),
                generation: 0,
                window_id: None,
                identity: None,
                profile_id: settings.active_relay_id.clone(),
                profile_name: profile
                    .map(|profile| profile.name.clone())
                    .unwrap_or_else(|| "主进程".to_string()),
                pid: None,
                worker_birth_id: None,
                debug_port,
                helper_port: latest.helper_port.unwrap_or(default_helper_port()),
                status: latest.status,
                running: true,
                started_at_ms: latest.started_at_ms,
                is_main: true,
                app_path: latest.codex_app,
                codex_home: Some(
                    codex_plus_core::relay_config::default_codex_home_dir()
                        .to_string_lossy()
                        .to_string(),
                ),
                sqlite_home: None,
                user_data_dir: None,
                chatgpt_compat_enabled: settings.chatgpt_compat_enabled,
                launch_result: None,
            });
        }
    }

    let root = codex_plus_core::paths::default_app_state_dir().join("codex-multi");
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(instance) = load_multi_instance_manifest(&path) else {
                continue;
            };
            let running = multi_instance_is_running(&instance);
            let mut current = instance;
            current.running = running;
            current.status = multi_instance_snapshot_status(&current, running).to_string();
            // 未就绪的 worker 也可能仍在运行，保留清单 PID 供停止和重启核对。
            instances.push(current);
        }
    }
    #[cfg(windows)]
    {
        // 主实例的状态文件可能已过时。端口现归已验证的 worker 时不得重复显示为主窗口。
        if instances.first().is_some_and(|main| main.is_main && instances.iter().any(|worker| {
            !worker.is_main && worker.running && worker.debug_port == main.debug_port
        })) {
            instances.remove(0);
        }
        for instance in &mut instances {
            instance.window_id = capture_instance_window(instance).map(|window| window.key());
        }
    }
    instances.sort_by(|left, right| {
        left.is_main
            .cmp(&right.is_main)
            .reverse()
            .then_with(|| left.profile_name.cmp(&right.profile_name))
    });
    ok(
        "Codex 运行实例已加载。",
        CodexMultiInstancesPayload { instances },
    )
}

#[cfg(windows)]
fn capture_instance_window(
    instance: &CodexMultiInstance,
) -> Option<codex_plus_core::multi_worker::CodexWindow> {
    if !instance.running || (!instance.is_main && instance.identity.is_none()) {
        return None;
    }
    codex_plus_core::multi_worker::CodexWindow::capture(
        instance.debug_port,
        instance.app_path.as_deref().map(Path::new),
        instance.identity.as_ref(),
    )
}

#[cfg(any(windows, test))]
fn requested_codex_window<'a>(
    instances: &'a [CodexMultiInstance],
    request: &RestoreCodexWindowRequest,
) -> Option<&'a CodexMultiInstance> {
    let mut candidates = instances.iter().filter(|instance| {
        instance.running && (instance.debug_port == request.debug_port
            || instance.instance_id == request.instance_id)
    });
    let current = candidates.next()?;
    (candidates.next().is_none()
        && !request.window_id.is_empty()
        && current.instance_id == request.instance_id
        && current.is_main == request.is_main
        && current.is_main == (request.instance_id == "main")
        && current.generation == request.generation
        && current.started_at_ms == request.started_at_ms
        && current.debug_port == request.debug_port
        && current.window_id.as_deref() == Some(request.window_id.as_str()))
        .then_some(current)
}

#[tauri::command]
pub async fn restore_codex_multi_instance(
    request: RestoreCodexWindowRequest,
) -> CommandResult<Value> {
    #[cfg(windows)]
    {
        return tauri::async_runtime::spawn_blocking(move || {
            let _operation = multi_instance_mutation_lock()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let snapshot = collect_codex_multi_instances().payload;
            let window = requested_codex_window(&snapshot.instances, &request)
                .and_then(capture_instance_window)
                .filter(|window| window.key() == request.window_id);
            match window {
                None => failed("窗口已变化或已退出，请刷新后重试。", json!({})),
                Some(window) if window.restore() => ok("已恢复 Codex 窗口。", json!({})),
                Some(_) => failed("未能激活窗口，请查看任务栏或刷新实例列表。", json!({})),
            }
        })
        .await
        .unwrap_or_else(|_| failed("未能激活窗口，请查看任务栏或刷新实例列表。", json!({})));
    }
    #[cfg(not(windows))]
    {
        let _ = request;
        failed("当前系统不支持恢复窗口。", json!({}))
    }
}

#[tauri::command]
pub async fn stop_codex_multi_instance(
    request: CodexMultiInstanceRequest,
) -> CommandResult<CodexMultiInstancesPayload> {
    match tauri::async_runtime::spawn_blocking(move || {
        stop_codex_multi_instance_blocking(&request)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => failed(
            &format!("结束 Codex 多开实例失败：{error}"),
            CodexMultiInstancesPayload {
                instances: Vec::new(),
            },
        ),
    }
}

fn stop_codex_multi_instance_blocking(
    request: &CodexMultiInstanceRequest,
) -> CommandResult<CodexMultiInstancesPayload> {
    let instance_id = request.instance_id.as_str();
    let operation = multi_instance_mutation_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if instance_id.trim() == "main" {
        return failed(
            "主 Codex 请使用侧栏的「停止 Codex」。",
            CodexMultiInstancesPayload {
                instances: Vec::new(),
            },
        );
    }
    let Ok(path) = multi_instance_root(instance_id) else {
        return failed(
            "无法核对多开实例目录，请检查实例清单。",
            CodexMultiInstancesPayload { instances: Vec::new() },
        );
    };
    let Ok(instance) = load_multi_instance_manifest(&path) else {
        return failed(
            &format!("运行实例不存在：{instance_id}"),
            CodexMultiInstancesPayload {
                instances: Vec::new(),
            },
        );
    };
    if !request.matches(&instance) {
        return failed(
            "实例已换代，请刷新后重试。",
            CodexMultiInstancesPayload {
                instances: Vec::new(),
            },
        );
    }
    if let Err(error) = stop_multi_instance_lifecycle(&path, &instance) {
        return failed(
            &format!("安全停止实例未完成：{error:#}；旧实例可手动关闭后再次点击结束以核验清理。"),
            CodexMultiInstancesPayload {
                instances: Vec::new(),
            },
        );
    }
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "manager.multi_instance_stopped",
        json!({ "instance_id": instance.instance_id, "debug_port": instance.debug_port }),
    );
    drop(operation);
    list_codex_multi_instances_blocking()
}

fn stop_multi_instance_lifecycle(root: &Path, instance: &CodexMultiInstance) -> anyhow::Result<()> {
    anyhow::ensure!(
        !multi_instance_is_starting(instance),
        "实例正在启动，请等待启动结果后再结束或重启"
    );
    let cleanup = (|| {
        if let Some(identity) = instance.identity.as_ref() {
            anyhow::ensure!(
                multi_manifest_identity_matches(instance, identity),
                "实例身份不一致"
            );
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            let exited = codex_plus_core::multi_worker::codex_process_generation_exited(
                identity.process_id,
                Some(identity.process_birth_id),
            )?;
            #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
            let exited = false;
            if !exited {
                anyhow::ensure!(
                    tauri::async_runtime::block_on(
                        codex_plus_core::multi_worker::terminate_verified_codex_instance(identity),
                    )?,
                    "实例身份改变，未结束任何进程"
                );
            }
            wait_for_multi_instance_absence(instance, multi_instance_resources_are_absent)?;
        } else {
            anyhow::ensure!(
                stale_multi_instance_is_absent(instance)?
                    && stale_multi_instance_is_absent(instance)?,
                "清单缺少可验证身份，仍有进程或端口占用，不能安全结束"
            );
        }
        if let Some(pid) = instance.pid
            && wait_for_multi_instance_absence(instance, stale_multi_instance_is_absent).is_err()
        {
            terminate_multi_worker(
                pid,
                &root.join("worker-options.json"),
                instance.worker_birth_id,
            )?;
            anyhow::bail!("worker 未正常结束，已执行安全清理；请再次结束以核验最终状态");
        }
        wait_for_multi_instance_absence(instance, stale_multi_instance_is_absent)
    })();
    finish_multi_instance_cleanup(root, instance, cleanup, stale_multi_instance_is_absent)?;
    load_multi_instance_manifest(root)?;
    Ok(())
}

#[tauri::command]
pub async fn restart_codex_multi_instance(
    request: CodexMultiInstanceRequest,
) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || {
        restart_codex_multi_instance_blocking(&request)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => failed(&format!("重启 Codex 多开实例失败：{error}"), json!({})),
    }
}

fn restart_codex_multi_instance_blocking(request: &CodexMultiInstanceRequest) -> CommandResult<Value> {
    let instance_id = request.instance_id.as_str();
    if instance_id.trim() == "main" {
        return failed(
            "主 Codex 请使用顶部的「重启 Codex」。",
            json!({ "instanceId": "main" }),
        );
    }
    let _operation = multi_instance_mutation_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let instance = match multi_instance_root(instance_id)
        .and_then(|path| load_multi_instance_manifest(&path))
    {
        Ok(instance) => instance,
        Err(error) => return failed(
            &format!("无法核对多开实例：{error}"),
            json!({ "instanceId": instance_id }),
        ),
    };
    if !request.matches(&instance) {
        return failed(
            "实例已换代，请刷新后重试。",
            json!({ "instanceId": instance_id }),
        );
    }
    if instance.profile_id.trim().is_empty() {
        return failed(
            "实例目录或供应商身份与请求不一致。",
            json!({ "instanceId": instance_id }),
        );
    }
    launch_codex_multi_instance_locked(
        CodexMultiLaunchRequest {
            settings: None,
            profile_id: instance.profile_id.clone(),
            instance_id: instance.instance_id.clone(),
            app_path: instance.app_path.clone().unwrap_or_default(),
            debug_port: instance.debug_port,
        },
        Some(&instance),
    )
}

fn multi_instance_root(instance_id: &str) -> anyhow::Result<PathBuf> {
    let base = codex_plus_core::paths::default_app_state_dir().join("codex-multi");
    multi_instance_root_in(&base, instance_id)
}

fn multi_instance_root_in(base: &Path, instance_id: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(!instance_id.trim().is_empty() && instance_id != "main", "多开实例身份无效");
    let base = std::path::absolute(base)?;
    let legacy_slug = legacy_multi_instance_slug(instance_id);
    let legacy = base.join(&legacy_slug);
    let root = base.join(multi_instance_slug(instance_id));
    // 普通短 ID 也可能恰好等于另一档的旧截断名。即使旧档后来被删除，
    // 已经另建的隔离目录仍然属于这个 ID，后续启动和选项读取必须继续沿用。
    let isolated = if root == legacy {
        base.join(hashed_multi_instance_slug(&legacy_slug, instance_id))
    } else {
        root.clone()
    };
    if isolated.try_exists()? {
        return Ok(isolated);
    }
    if !legacy.try_exists()? {
        return Ok(root);
    }
    // 旧版会替换特殊字符并截断 ID。只有登记的完整身份一致才沿用旧目录，
    // 不能仅凭共同前缀把另一个供应商的选项、登录或用户数据当成自己的。
    let owner = if let Some(instance) = read_multi_instance_manifest(&legacy)? {
        instance.instance_id
    } else if let Some(options) = read_multi_instance_options(&legacy)? {
        options.instance_id
    } else {
        anyhow::ensure!(
            !legacy.join("codex-home").try_exists()?,
            "无法核实旧多开目录的身份，请先检查实例清单"
        );
        return Ok(root);
    };
    anyhow::ensure!(
        !owner.trim().is_empty()
            && legacy_multi_instance_slug(&owner).eq_ignore_ascii_case(&legacy_slug),
        "旧多开目录与登记的实例身份不一致，请检查实例清单"
    );
    Ok(if owner == instance_id { legacy } else { isolated })
}

fn read_multi_instance_file(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => anyhow::ensure!(metadata.is_file(), "无效的多开实例文件：{}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    Ok(Some(std::fs::read(path)?))
}

fn read_multi_instance_manifest(root: &Path) -> anyhow::Result<Option<CodexMultiInstance>> {
    if let Some(bytes) = read_multi_instance_file(&multi_instance_manifest_path(root))? {
        let instance: CodexMultiInstance = serde_json::from_slice(&bytes)?;
        anyhow::ensure!(
            !instance.instance_id.trim().is_empty()
                && !instance.profile_id.trim().is_empty()
                && instance.debug_port != 0
                && instance.helper_port != 0
                && instance.debug_port != instance.helper_port,
            "多开实例清单无效，请先恢复 instance.json"
        );
        return Ok(Some(instance));
    }
    anyhow::ensure!(
        read_multi_instance_file(&root.join(MULTI_LAUNCH_RESULT_FILE))?.is_none()
            && read_multi_instance_file(&root.join("worker-options.json"))?.is_none(),
        "多开实例清单缺失，仍有启动记录，请先恢复 instance.json"
    );
    anyhow::ensure!(
        !root.join("codex-home").try_exists()?
            || read_multi_instance_options(root)?.is_some_and(|options| !options.instance_id.is_empty()),
        "多开实例清单缺失，无法确认已有工作目录的归属，请先恢复 instance.json"
    );
    Ok(None)
}

fn multi_instance_launch_unchanged(
    instance_id: &str,
    previous: Option<&CodexMultiInstance>,
    current: Option<&CodexMultiInstance>,
) -> bool {
    let (Some(previous), Some(current)) = (previous, current) else {
        return previous.is_none() && current.is_none();
    };
    !current.is_main
        && current.instance_id == instance_id
        && current.instance_id == previous.instance_id
        && current.profile_id == previous.profile_id
        && current.generation == previous.generation
        && current.started_at_ms == previous.started_at_ms
        && current.pid == previous.pid
        && current.worker_birth_id == previous.worker_birth_id
        && current.identity == previous.identity
        && current.debug_port == previous.debug_port
        && current.helper_port == previous.helper_port
        && current.status == previous.status
        && current.user_data_dir == previous.user_data_dir
        && current.app_path == previous.app_path
        && current.codex_home == previous.codex_home
        && current.sqlite_home == previous.sqlite_home
}

fn multi_instance_manifest_path(root: &Path) -> PathBuf {
    root.join("instance.json")
}

fn save_multi_instance_manifest(root: &Path, instance: &CodexMultiInstance) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec_pretty(instance)?;
    codex_plus_core::settings::atomic_write(&multi_instance_manifest_path(root), &bytes)
}

fn multi_instance_mutation_lock() -> &'static Mutex<()> {
    static LOCK: Mutex<()> = Mutex::new(());
    &LOCK
}

/// Compare install paths without requiring `canonicalize` to succeed.
///
/// A removed Store directory makes `canonicalize` fail. The saved identity often
/// still has the `\\?\` prefix from an earlier successful canonicalize, and the
/// fallback path does not. That prefix, slash style, and (on Windows) ASCII case
/// are not a different executable (#3021).
fn multi_instance_paths_match(left: &Path, right: &Path) -> bool {
    let (left, right) = match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => (left, right),
        _ => (left.to_path_buf(), right.to_path_buf()),
    };
    normalized_identity_path(&left) == normalized_identity_path(&right)
}

fn normalized_identity_path(path: &Path) -> String {
    let mut text = path.to_string_lossy().into_owned();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        text = format!(r"\\{rest}");
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        text = rest.to_string();
    }
    #[cfg(windows)]
    {
        text.replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        text.trim_end_matches(['/', '\\']).to_string()
    }
}

fn multi_instance_executable_matches(app_path: &Path, recorded: &Path) -> bool {
    let built = codex_plus_core::app_paths::build_codex_executable(app_path);
    if multi_instance_paths_match(&built, recorded) {
        return true;
    }
    // The Store manifest selects `<package>/app/<exe>`. Once that directory is
    // gone, `build_codex_executable` falls back to `<package>/<exe>`. Accept the
    // historical `app` layout only when that fallback cannot be resolved, so a
    // live file is never treated as a different binary in the same package.
    if built.canonicalize().is_ok() {
        return false;
    }
    let Some(file_name) = built.file_name().filter(|name| !name.is_empty()) else {
        return false;
    };
    multi_instance_paths_match(&app_path.join("app").join(file_name), recorded)
}

fn multi_manifest_identity_matches(
    instance: &CodexMultiInstance,
    identity: &codex_plus_core::multi_worker::CodexInstanceIdentity,
) -> bool {
    instance.generation != 0
        && identity.instance_id == instance.instance_id
        && identity.generation == instance.generation
        && identity.debug_port == instance.debug_port
        && identity.helper_port == instance.helper_port
        && instance.user_data_dir.as_deref().is_some_and(|path| {
            multi_instance_paths_match(Path::new(path), &identity.user_data_dir)
        })
        && instance.app_path.as_deref().is_some_and(|path| {
            multi_instance_executable_matches(Path::new(path), &identity.executable)
        })
}

fn load_multi_instance_manifest(root: &Path) -> anyhow::Result<CodexMultiInstance> {
    load_multi_instance_manifest_with_probes(
        root,
        stale_multi_instance_is_absent,
        orphaned_multi_instance_is_absent,
    )
}

#[cfg(test)]
fn load_multi_instance_manifest_with_absence(
    root: &Path,
    absent: impl Fn(&CodexMultiInstance) -> anyhow::Result<bool>,
) -> anyhow::Result<CodexMultiInstance> {
    load_multi_instance_manifest_with_probes(root, absent, |_| Ok(false))
}

/// `absent` 核验身份与清单一致的实例；`orphan_absent` 只用于身份已对不上清单的
/// 过期记录（#2904），两者分开注入，测试里可以各自替换。
fn load_multi_instance_manifest_with_probes(
    root: &Path,
    absent: impl Fn(&CodexMultiInstance) -> anyhow::Result<bool>,
    orphan_absent: impl Fn(&CodexMultiInstance) -> anyhow::Result<bool>,
) -> anyhow::Result<CodexMultiInstance> {
    let _lifecycle = codex_plus_core::multi_worker::lock_instance_lifecycle(root)?;
    let manifest_bytes = std::fs::read(multi_instance_manifest_path(root))?;
    let mut instance: CodexMultiInstance = serde_json::from_slice(&manifest_bytes)?;
    let result_bytes = match read_multi_launch_result_bytes(root) {
        Ok(bytes) => bytes,
        Err(_) => {
            instance.status = "unknown".into();
            instance.launch_result = None;
            return Ok(instance);
        }
    };
    let mut manifest_changed = false;
    let mut stopped_receipt_confirmed = false;
    let mut can_reconcile = result_bytes.is_none();
    let mut receipt_changed = false;
    if let Some(result) = result_bytes
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<CodexMultiLaunchResult>(bytes).ok())
        .filter(|result| {
            (result.generation != 0
                || matches!(result.status.as_str(), "stopped" | "cleanup_failed")
                    && result.identity.is_none())
                && result.generation == instance.generation
                && result.instance_id == instance.instance_id
        })
    {
        if let Some(identity) = &result.identity {
            let mut updated = instance.clone();
            updated.debug_port = result.debug_port.unwrap_or(0);
            updated.helper_port = result.helper_port.unwrap_or(0);
            if multi_manifest_identity_matches(&updated, identity)
                && instance
                    .identity
                    .as_ref()
                    .is_none_or(|saved| saved == identity)
            {
                updated.identity = Some(identity.clone());
                updated.launch_result = Some(result.clone());
                // 同一代启动回执才可更新清单；读列表不会把旧结果提升为新实例。
                if instance.identity.as_ref() != Some(identity)
                    || instance.debug_port != updated.debug_port
                    || instance.helper_port != updated.helper_port
                {
                    manifest_changed = true;
                }
                instance = updated;
            }
        }
        stopped_receipt_confirmed = multi_instance_stopped_receipt_matches(&instance, &result);
        let mut stopped = result.clone();
        stopped.status = "stopped".into();
        can_reconcile = matches!(
            result.status.as_str(),
            "ready" | "ready_degraded" | "failed" | "cleanup_failed" | "stopped"
        ) && multi_instance_stopped_receipt_matches(&instance, &stopped);
        instance.launch_result = Some(result);
    }
    // 记录的进程身份已对不上当前清单（例如 Codex 更新后旧安装目录消失，或重启电脑后
    // 进程早已不在、PID 还可能被别的程序复用）：正常的核验路径会因身份不一致一直判
    // 「未知」，停止也会拒绝写回执，用户就被卡住（#2904）。这里只按记录里的 PID +
    // 创建身份确认那一代进程确已退出、worker 已退出、数据目录与端口无人使用（两次），
    // 才把这条过期记录标为已停止并丢弃失效身份；任何一步不确定都保持原样，不结束任何进程。
    // 重启前已停止、清单仍留着旧身份的记录同样适用（#2940）：否则列表一直「未知」，
    // 重新启动也因身份对不上无法确认旧实例已释放。
    let orphaned = !multi_instance_orphaned_identities(&instance).is_empty()
        && multi_instance_orphan_probe_succeeded(&instance, &orphan_absent)
        && multi_instance_orphan_probe_succeeded(&instance, &orphan_absent);
    if orphaned {
        instance.identity = None;
        instance.pid = None;
        instance.worker_birth_id = None;
        let mut receipt = multi_instance_cleanup_result(&instance, &Ok(()));
        receipt.message =
            "Codex 多开实例进程已不存在（例如重启过电脑），已清理过期的运行记录。".into();
        instance.launch_result = Some(receipt);
        instance.status = "stopped".into();
        instance.running = false;
        receipt_changed = true;
        manifest_changed = true;
    } else if instance.status != "stopped"
        && !instance.is_main
        && instance.instance_id != "main"
        && !instance.instance_id.is_empty()
        && can_reconcile
        && absent(&instance).unwrap_or(false)
        && absent(&instance).unwrap_or(false)
    {
        if !stopped_receipt_confirmed {
            instance.launch_result = Some(multi_instance_cleanup_result(&instance, &Ok(())));
            receipt_changed = true;
        }
        instance.status = "stopped".into();
        instance.running = false;
        instance.pid = None;
        instance.worker_birth_id = None;
        manifest_changed = true;
    }
    if manifest_changed {
        anyhow::ensure!(
            std::fs::read(multi_instance_manifest_path(root))? == manifest_bytes,
            "实例清单在状态核验期间改变，未覆盖记录"
        );
        anyhow::ensure!(
            read_multi_launch_result_bytes(root)? == result_bytes,
            "实例回执在状态核验期间改变，未覆盖记录"
        );
        if receipt_changed {
            if let Some(launch_result) = instance.launch_result.as_ref() {
                write_multi_launch_result(
                    &root.join(MULTI_LAUNCH_RESULT_FILE),
                    launch_result,
                )?;
            }
        }
        save_multi_instance_manifest(root, &instance)?;
        if orphaned {
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "manager.multi_instance_stale_record_cleared",
                json!({ "instance_id": instance.instance_id, "generation": instance.generation }),
            );
        }
    }
    Ok(instance)
}

/// `Err` from the stale-record probe used to become `false` with no log, so a
/// record stuck after a Store upgrade looked identical to "process still live".
fn multi_instance_orphan_probe_succeeded(
    instance: &CodexMultiInstance,
    absent: &impl Fn(&CodexMultiInstance) -> anyhow::Result<bool>,
) -> bool {
    match absent(instance) {
        Ok(absent) => absent,
        Err(error) => {
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "manager.multi_instance_stale_record_probe_failed",
                json!({
                    "instance_id": instance.instance_id,
                    "generation": instance.generation,
                    "message": format!("{error:#}"),
                }),
            );
            false
        }
    }
}

/// 清单或同代回执里记录了进程身份，但它已对不上当前清单时，返回需要核验退出的身份。
///
/// 身份与清单一致时返回空，交给原有核验路径；身份不属于本实例本代、缺少 PID 或
/// 创建身份时同样返回空——没有可靠依据就不清理。
///
/// 已停止的记录只在清单本身还留着对不上的身份时才需要核验（#2940）：这种记录在列表里
/// 会一直显示「未知」，也挡住重新启动；清单无身份的已停止记录本来就显示已停止，不用碰。
fn multi_instance_orphaned_identities(
    instance: &CodexMultiInstance,
) -> Vec<&codex_plus_core::multi_worker::CodexInstanceIdentity> {
    if instance.is_main
        || instance.instance_id == "main"
        || instance.instance_id.is_empty()
        || instance.generation == 0
        || instance.status == "stopped" && instance.identity.is_none()
        || instance
            .identity
            .as_ref()
            .is_some_and(|identity| multi_manifest_identity_matches(instance, identity))
    {
        return Vec::new();
    }
    let identities: Vec<_> = instance
        .identity
        .iter()
        .chain(
            instance
                .launch_result
                .as_ref()
                .filter(|result| {
                    result.instance_id == instance.instance_id
                        && result.generation == instance.generation
                })
                .and_then(|result| result.identity.as_ref()),
        )
        .collect();
    if identities.iter().all(|identity| {
        identity.instance_id == instance.instance_id
            && identity.generation == instance.generation
            && identity.process_id != 0
            && identity.process_birth_id != 0
    }) {
        identities
    } else {
        Vec::new()
    }
}

/// 过期记录的退出核验：记录里每个身份对应的那一代进程都已退出（PID 不在或已被
/// 其他进程复用，按创建身份区分），再沿用无身份清单的 worker / 数据目录 / 端口核验。
/// 不依赖安装路径，所以 Codex 更新换了目录也能确认；只读查询，不结束任何进程。
fn orphaned_multi_instance_is_absent(instance: &CodexMultiInstance) -> anyhow::Result<bool> {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        let identities = multi_instance_orphaned_identities(instance);
        if identities.is_empty() {
            return Ok(false);
        }
        for identity in identities {
            if !codex_plus_core::multi_worker::codex_process_generation_exited(
                identity.process_id,
                Some(identity.process_birth_id),
            )? {
                return Ok(false);
            }
        }
        let mut detached = instance.clone();
        detached.identity = None;
        stale_multi_instance_is_absent(&detached)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = instance;
        Ok(false)
    }
}

fn read_multi_launch_result_bytes(root: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(root.join(MULTI_LAUNCH_RESULT_FILE)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn multi_instance_stopped_receipt_matches(
    instance: &CodexMultiInstance,
    result: &CodexMultiLaunchResult,
) -> bool {
    (instance.generation != 0 || instance.identity.is_none())
        && !instance.is_main
        && instance.instance_id != "main"
        && result.instance_id == instance.instance_id
        && result.generation == instance.generation
        && result.status == "stopped"
        && result.debug_port == Some(instance.debug_port)
        && result.helper_port == Some(instance.helper_port)
        && match instance.identity.as_ref() {
            Some(identity) => {
                identity.process_id != 0
                    && identity.process_birth_id != 0
                    && !identity.browser_id.is_empty()
                    && multi_manifest_identity_matches(instance, identity)
                    && result.identity.as_ref() == Some(identity)
                    && result.pid == Some(identity.process_id)
            }
            None => result.identity.is_none() && result.pid.is_none(),
        }
}

fn stale_multi_instance_is_absent(instance: &CodexMultiInstance) -> anyhow::Result<bool> {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        if let Some(pid) = instance.pid
            && !codex_plus_core::multi_worker::codex_process_generation_exited(
                pid,
                instance.worker_birth_id,
            )?
        {
            return Ok(false);
        }
        multi_instance_resources_are_absent(instance)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = instance;
        Ok(false)
    }
}

fn multi_instance_relaunch_is_safe_with(
    instance: &CodexMultiInstance,
    mut absent: impl FnMut(&CodexMultiInstance) -> anyhow::Result<bool>,
) -> bool {
    (instance.generation == 0 && instance.identity.is_none())
        || matches!(absent(instance), Ok(true)) && matches!(absent(instance), Ok(true))
}

fn multi_instance_resources_are_absent(instance: &CodexMultiInstance) -> anyhow::Result<bool> {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        use codex_plus_core::multi_worker::{
            codex_process_generation_exited, codex_user_data_is_absent,
        };
        anyhow::ensure!(
            !instance.is_main && instance.instance_id != "main" && !instance.instance_id.is_empty(),
            "多开身份无效"
        );
        if let Some(identity) = instance.identity.as_ref() {
            anyhow::ensure!(
                multi_manifest_identity_matches(instance, identity),
                "多开清单身份不一致"
            );
            if !codex_process_generation_exited(
                identity.process_id,
                Some(identity.process_birth_id),
            )? {
                return Ok(false);
            }
        }
        let app = instance
            .app_path
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("多开清单缺少程序路径"))?;
        let executable = codex_plus_core::app_paths::build_codex_executable(Path::new(app));
        let user_data = instance
            .user_data_dir
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("多开清单缺少数据目录"))?;
        codex_user_data_is_absent(
            &executable,
            Path::new(user_data),
            instance.debug_port,
            instance.helper_port,
        )
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = instance;
        Ok(false)
    }
}

fn multi_instance_is_running(instance: &CodexMultiInstance) -> bool {
    let Some(identity) = instance
        .identity
        .as_ref()
        .filter(|identity| multi_manifest_identity_matches(instance, identity))
    else {
        return false;
    };
    tauri::async_runtime::block_on(
        codex_plus_core::multi_worker::codex_instance_identity_matches(identity),
    )
    .unwrap_or(false)
}

fn multi_instance_is_starting(instance: &CodexMultiInstance) -> bool {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        multi_instance_is_starting_with(
            instance,
            codex_plus_core::multi_worker::codex_process_generation_exited,
        )
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = instance;
        false
    }
}

#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
fn multi_instance_is_starting_with(
    instance: &CodexMultiInstance,
    generation_exited: impl FnOnce(u32, Option<u64>) -> anyhow::Result<bool>,
) -> bool {
    if instance.is_main
        || instance.generation == 0
        || instance.status == "stopped"
        || instance.identity.is_some()
        || instance.launch_result.is_some()
    {
        return false;
    }
    instance.pid.is_some_and(|pid| {
        let birth = instance.worker_birth_id.filter(|birth| *birth != 0);
        !matches!(generation_exited(pid, birth), Ok(true))
    })
}

fn multi_instance_snapshot_status(instance: &CodexMultiInstance, running: bool) -> &'static str {
    if running {
        return multi_instance_status(true, instance.launch_result.as_ref());
    }
    if multi_instance_is_starting(instance) {
        return "starting";
    }
    if instance
        .launch_result
        .as_ref()
        .is_some_and(|result| result.status == "cleanup_failed")
    {
        return "unknown";
    }
    if instance.status != "stopped"
        && instance
            .launch_result
            .as_ref()
            .is_some_and(|result| result.status == "stopped")
    {
        return "unknown";
    }
    if let Some(identity) = instance.identity.as_ref() {
        if !multi_manifest_identity_matches(instance, identity)
            || !instance
                .launch_result
                .as_ref()
                .is_some_and(|result| multi_instance_stopped_receipt_matches(instance, result))
        {
            return "unknown";
        }
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        if !codex_plus_core::multi_worker::codex_process_generation_exited(
            identity.process_id,
            Some(identity.process_birth_id),
        )
        .unwrap_or(false)
        {
            return "unknown";
        }
    }
    if instance.identity.is_none()
        && instance.status != "stopped"
        && !instance
            .launch_result
            .as_ref()
            .is_some_and(|result| result.status == "failed")
    {
        return "unknown";
    }
    multi_instance_status(false, instance.launch_result.as_ref())
}

/// 列表里显示的状态：能跑就是运行中；跑不起来且 worker 明确报了失败才是失败，
/// 否则只是没在运行（例如用户自己关掉了窗口）。
fn multi_instance_status(running: bool, result: Option<&CodexMultiLaunchResult>) -> &'static str {
    if running {
        if result.is_some_and(|result| result.status == "ready_degraded") {
            return "running_degraded";
        }
        return "running";
    }
    match result.map(|result| result.status.as_str()) {
        Some("failed") => "failed",
        _ => "stopped",
    }
}

fn reap_multi_worker(
    mut child: std::process::Child,
) -> std::thread::JoinHandle<std::io::Result<std::process::ExitStatus>> {
    std::thread::spawn(move || child.wait())
}

fn terminate_multi_worker(
    pid: u32,
    options_path: &Path,
    worker_birth_id: Option<u64>,
) -> anyhow::Result<()> {
    if pid == std::process::id() {
        return Ok(());
    }
    #[cfg(not(windows))]
    {
        // macOS 没有 Windows 同等的可持有终止句柄。即使先验证 argv/birth，
        // 再按 PID kill 仍有复用竞争；让 worker 观察其 Browser 身份失配后自行 shutdown。
        let _ = (options_path, worker_birth_id);
    }
    #[cfg(windows)]
    {
        // 创建身份、精确参数与 exe 均验证后，使用同一句柄终止，不再按 PID taskkill。
        let result = codex_plus_core::multi_worker::terminate_verified_worker(
            pid,
            options_path,
            worker_birth_id,
        );
        match result {
            Ok(true) => {}
            Ok(false) => {
                let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                    "manager.multi_worker_stop_skipped",
                    json!({ "pid": pid, "reason": "identity_unverified" }),
                );
            }
            Err(error) => {
                // 多开停止调用方会故意忽略清理错误；这里先写诊断，避免身份冲突或
                // 查询失败只表现为“停掉了”，却没有留下跳过依据。
                let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                    "manager.multi_worker_stop_skipped",
                    json!({
                        "pid": pid,
                        "reason": "verification_error",
                        "message": format!("{error:#}"),
                    }),
                );
                return Err(error);
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (pid, options_path, worker_birth_id);
    Ok(())
}

fn validate_multi_worker_paths(
    root: &Path,
    instance: &CodexMultiInstance,
    options: &CodexMultiWorkerOptions,
    env_path: impl Fn(&str) -> Option<PathBuf>,
) -> anyhow::Result<()> {
    let codex_home = root.join("codex-home");
    let sqlite_home = root.join("sqlite-home");
    let worker_home = root.join("worker-home");
    let state_dir = worker_home.join(".codex-session-delete");
    let user_data = Path::new(&options.user_data_dir);
    anyhow::ensure!(
        root.is_absolute()
            && !root.is_symlink()
            && instance.codex_home.as_deref().map(Path::new) == Some(codex_home.as_path())
            && instance.sqlite_home.as_deref().map(Path::new) == Some(sqlite_home.as_path())
            && Path::new(&options.state_dir) == state_dir
            && user_data.is_absolute()
            && !user_data.is_symlink()
            && user_data.is_dir()
            && (user_data == root.join("user-data") || user_data.file_name() == root.file_name())
            && Path::new(&options.app_path).is_absolute(),
        "多开实例的工作目录与清单不符"
    );
    for (key, expected) in [
        ("HOME", worker_home),
        ("CODEX_HOME", codex_home),
        ("CODEX_SQLITE_HOME", sqlite_home),
        (codex_plus_core::paths::STATE_DIR_ENV, state_dir),
    ] {
        anyhow::ensure!(
            env_path(key).as_ref() == Some(&expected) && expected.is_dir() && !expected.is_symlink(),
            "多开 worker 的 {key} 未指向已登记的隔离目录"
        );
    }
    Ok(())
}

/// Hidden child process used by Codex multi-launch. Its environment is isolated
/// before this function is called, so the normal launcher can safely use its
/// existing default-home/settings/helper/bridge code without touching the main
/// Codex++ instance.
///
/// 就绪校验（issue：多开在 Windows 上静默失败）：
/// launcher 的 `start` 只保证「激活流程走完」，不代表 Codex 真的起来了。
/// 在 Windows 上按路径启动 MSIX 包内 exe 会丢包身份，进程秒退、CDP 端口永不监听，
/// 而父进程看不到任何失败信号。这里显式确认调试端口可用，并把结论落盘给父进程，
/// 让界面显示「启动失败」而不是「运行中」。
pub fn run_codex_multi_worker(options_path: &Path) -> anyhow::Result<()> {
    let options: CodexMultiWorkerOptions = serde_json::from_slice(&std::fs::read(options_path)?)?;

    // 状态目录以 worker 自己的 options 为准，并且**不用** `set_var` 改进程环境：
    // 多开 worker 复用管理器进程，启动时已是多线程，edition 2024 下 `set_var` 属未定义
    // 行为。早先只靠父进程设置 HOME 来隔离也不成立——Windows 上 `directories` 走
    // SHGetKnownFolderPath、不读 HOME，worker 会读写主实例的状态文件。
    let instance_state_dir = PathBuf::from(options.state_dir.trim());
    // 真正生效的等待端口：父进程注入的 `CODEX_PLUS_PROTOCOL_PROXY_PORT` 优先于 options。
    let effective_helper_port = std::env::var("CODEX_PLUS_PROTOCOL_PROXY_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|port| *port != 0)
        .unwrap_or(options.helper_port);

    let root = options_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("worker 缺少实例目录"))?;
    let mut instance: CodexMultiInstance = {
        let _lifecycle = codex_plus_core::multi_worker::lock_instance_lifecycle(root)?;
        serde_json::from_slice(&std::fs::read(multi_instance_manifest_path(root))?)?
    };
    anyhow::ensure!(
        !instance.is_main
            && instance.instance_id != "main"
            && instance.pid == Some(std::process::id())
            && instance.instance_id == options.instance_id
            && std::env::var("CODEX_PLUS_INSTANCE_ID").ok().as_ref() == Some(&options.instance_id)
            && std::env::var_os("CODEX_PLUS_MULTI_INSTANCE").is_some_and(|value| value == "1")
            && instance.generation == options.generation
            && instance.generation != 0
            && instance.debug_port == options.debug_port
            && instance.helper_port == effective_helper_port
            && instance.user_data_dir.as_deref() == Some(options.user_data_dir.as_str())
            && instance.app_path.as_deref() == Some(options.app_path.as_str()),
        "worker 参数与实例清单不一致"
    );
    validate_multi_worker_paths(root, &instance, &options, |key| {
        std::env::var_os(key).map(PathBuf::from)
    })?;
    // 状态文件也显式指向实例目录：`StatusStore::default()` 会解析主实例路径，
    // worker 只应写自己那份 latest-status.json。
    let instance_status_store = StatusStore::new(instance_state_dir.join("latest-status.json"));
    let launch_options = codex_plus_launcher::LaunchOptions {
        app_dir: Some(PathBuf::from(&options.app_path)),
        debug_port: options.debug_port,
        helper_port: options.helper_port,
        status_store: instance_status_store.clone(),
        state_dir: Some(instance_state_dir.clone()),
        codex_home: Some(root.join("codex-home")),
        sqlite_home: Some(root.join("sqlite-home")),
        // 多开实例自带 --user-data-dir，与主实例的单实例锁无关，绝不结束主 Codex。
        replace_blocking_main_instance: false,
    };
    // 多开进程不执行管理器 setup；授权变更后也应立即接续采集，不等首次历史查询。
    codex_plus_core::settings::set_external_settings_change_listener(
        codex_plus_launcher::sync_usage_history_capture,
    );
    crate::register_extension_market_routes();
    let receipt = match crate::remote_control_worker::register_routes()
        .and_then(|()| codex_plus_launcher::start_with_receipt(launch_options))
    {
        Ok(receipt) => receipt,
        Err(error) => {
            let written = write_multi_instance_result(
                root,
                &instance,
                &CodexMultiLaunchResult {
                    instance_id: options.instance_id.clone(),
                    generation: options.generation,
                    helper_port: Some(effective_helper_port),
                    identity: None,
                    status: "failed".into(),
                    message: format!("启动 Codex 失败：{error:#}"),
                    finished_at_ms: current_timestamp_ms(),
                    debug_port: Some(options.debug_port),
                    pid: None,
                },
            );
            let cleanup = codex_plus_launcher::shutdown().and_then(|()| {
                wait_for_multi_instance_absence(&instance, multi_instance_resources_are_absent)
            });
            if cleanup.is_err() {
                finish_multi_instance_cleanup(
                    root,
                    &instance,
                    cleanup,
                    multi_instance_resources_are_absent,
                )?;
            }
            return written;
        }
    };
    let endpoint_ready =
        wait_for_multi_instance_ready(receipt.debug_port, MULTI_LAUNCH_READY_TIMEOUT);
    let captured = if endpoint_ready {
        tauri::async_runtime::block_on(
            codex_plus_core::multi_worker::capture_codex_instance_identity(
                &options.instance_id,
                options.generation,
                receipt.debug_port,
                receipt.helper_port,
                Path::new(&options.user_data_dir),
                &codex_plus_core::app_paths::build_codex_executable(&receipt.app_dir),
            ),
        )
    } else {
        Err(anyhow::anyhow!("调试端口未就绪"))
    };
    let latest = instance_status_store.load_latest().ok().flatten();
    let ready = captured.is_ok();
    let injection_degraded = latest
        .as_ref()
        .is_some_and(|status| status.status == "running_degraded");
    let mut message = multi_launch_result_message(ready, receipt.debug_port, latest.as_ref());
    if let Err(error) = &captured {
        message.push_str(&format!(" 实例身份验证失败：{error:#}"));
    }
    let identity = captured.ok();
    instance.identity = identity.clone();
    let written = write_multi_instance_result(
        root,
        &instance,
        &CodexMultiLaunchResult {
            instance_id: options.instance_id.clone(),
            generation: options.generation,
            helper_port: Some(identity.as_ref().map_or(instance.helper_port, |item| item.helper_port)),
            identity: identity.clone(),
            status: if !ready {
                "failed"
            } else if injection_degraded {
                "ready_degraded"
            } else {
                "ready"
            }
            .into(),
            message,
            finished_at_ms: current_timestamp_ms(),
            debug_port: Some(identity.as_ref().map_or(instance.debug_port, |item| item.debug_port)),
            pid: identity.as_ref().map(|identity| identity.process_id),
        },
    );
    let was_ready = identity.is_some();
    // 回执磁盘故障也不能提前拆掉仍在使用的 helper。
    let lifetime = if let Some(identity) = identity.as_ref() {
        instance.debug_port = identity.debug_port;
        instance.helper_port = identity.helper_port;
        codex_plus_core::multi_worker::wait_for_codex_instance_exit(identity)
    } else {
        Ok(())
    };
    let cleanup = codex_plus_launcher::shutdown().and_then(|()| {
        wait_for_multi_instance_absence(&instance, multi_instance_resources_are_absent)
    });
    let cleanup = lifetime.and(cleanup);
    if was_ready || cleanup.is_err() {
        finish_multi_instance_cleanup(
            root,
            &instance,
            cleanup,
            multi_instance_resources_are_absent,
        )?;
    }
    written
}

/// 多开实例启动结果文件名（与 `worker-options.json` 同目录）。
pub const MULTI_LAUNCH_RESULT_FILE: &str = "launch-result.json";

/// 等待多开实例的 CDP 端口就绪；窗口已出现但注入失败同样算未就绪。
pub fn wait_for_multi_instance_ready(debug_port: u16, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if codex_plus_core::cdp::endpoint_available(debug_port) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

pub const MULTI_LAUNCH_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// 就绪失败时的用户可读文案：区分「端口没起来」与「launcher 已记下失败原因」。
fn multi_launch_result_message(
    ready: bool,
    debug_port: u16,
    latest: Option<&codex_plus_core::status::LaunchStatus>,
) -> String {
    if ready {
        return "Codex 多开实例已就绪。".to_string();
    }
    let detail = latest
        .map(|status| status.message.trim())
        .filter(|message| !message.is_empty());
    match detail {
        // 过去这里无条件归因到「Microsoft Store 安装版需要用包上下文启动」，
        // 但 #2684 的对照实验证明商店版能并存两个实例、带参启动也正常；
        // 真正的失败原因已经在 detail 里（未创建新进程、guard 锁未拿到等），
        // 不该再给一条会把人带偏的建议。
        Some(detail) => format!(
            "Codex 多开实例启动后调试端口 {debug_port} 未就绪（{detail}）。\
             请查看 codex-plus.log 中该实例的启动事件后再判断原因。"
        ),
        None => format!("Codex 多开实例启动后调试端口 {debug_port} 未就绪，Codex 可能已退出。"),
    }
}

fn write_multi_launch_result(path: &Path, result: &CodexMultiLaunchResult) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec_pretty(result)?;
    codex_plus_core::settings::atomic_write(path, &bytes)
}

fn write_multi_instance_result(
    root: &Path,
    expected: &CodexMultiInstance,
    result: &CodexMultiLaunchResult,
) -> anyhow::Result<()> {
    let _lifecycle = codex_plus_core::multi_worker::lock_instance_lifecycle(root)?;
    let mut current: CodexMultiInstance =
        serde_json::from_slice(&std::fs::read(multi_instance_manifest_path(root))?)?;
    let saved = load_multi_launch_result(root).filter(|saved| {
        saved.instance_id == current.instance_id && saved.generation == current.generation
    });
    let same_worker = current.pid.is_some()
        && current.pid == expected.pid
        && current.worker_birth_id == expected.worker_birth_id;
    // 回执先于清单原子发布。上次两次写入之间中断时，清理也能采用同代已验证的端口。
    let recover_shift = current.status == "starting"
        && current.identity.is_none()
        && same_worker
        && matches!(result.status.as_str(), "stopped" | "cleanup_failed")
        && saved.as_ref().is_some_and(|receipt| {
            matches!(receipt.status.as_str(), "ready" | "ready_degraded")
                && receipt.identity.is_some()
                && receipt.identity == expected.identity
                && receipt.pid == result.pid
                && receipt.debug_port == Some(expected.debug_port)
                && receipt.helper_port == Some(expected.helper_port)
        });
    if recover_shift {
        current.debug_port = expected.debug_port;
        current.helper_port = expected.helper_port;
        current.identity = expected.identity.clone();
    }
    anyhow::ensure!(
        !current.is_main
            && current.instance_id != "main"
            && (current.generation != 0
                || matches!(result.status.as_str(), "stopped" | "cleanup_failed")
                    && result.identity.is_none())
            && current.instance_id == expected.instance_id
            && current.generation == expected.generation
            && current.debug_port == expected.debug_port
            && current.helper_port == expected.helper_port
            && current.user_data_dir == expected.user_data_dir
            && current.app_path == expected.app_path
            && current.instance_id == result.instance_id
            && current.generation == result.generation,
        "实例已换代或路径、端口改变，未覆盖回执"
    );
    let shifted = result.debug_port != Some(current.debug_port)
        || result.helper_port != Some(current.helper_port);
    if shifted {
        // 只有同一 worker 首次就绪取得的完整进程身份能确认 launcher 的端口换位。
        let identity = result.identity.as_ref().ok_or_else(|| anyhow::anyhow!("实际端口缺少实例身份"))?;
        anyhow::ensure!(
            current.status == "starting" && current.identity.is_none()
                && matches!(result.status.as_str(), "ready" | "ready_degraded")
                && same_worker
                && expected.identity.as_ref() == Some(identity)
                && identity.process_id != 0 && identity.process_birth_id != 0
                && !identity.browser_id.is_empty()
                && identity.debug_port != 0 && identity.helper_port != 0
                && identity.debug_port != identity.helper_port
                && result.debug_port == Some(identity.debug_port)
                && result.helper_port == Some(identity.helper_port),
            "无法核实实例实际端口，未覆盖回执"
        );
        current.debug_port = identity.debug_port;
        current.helper_port = identity.helper_port;
    }
    anyhow::ensure!(
        expected
            .identity
            .as_ref()
            .is_none_or(|identity| result.identity.as_ref() == Some(identity))
            && current
                .identity
                .as_ref()
                .is_none_or(|identity| result.identity.as_ref() == Some(identity))
            && result.identity.as_ref().is_none_or(|identity| {
                multi_manifest_identity_matches(&current, identity)
                    && result.pid == Some(identity.process_id)
            })
            && (result.identity.is_some() || result.pid.is_none()),
        "实例身份改变，未覆盖回执"
    );
    if let Some(saved) = saved {
        anyhow::ensure!(
            saved
                .identity
                .as_ref()
                .is_none_or(|identity| result.identity.as_ref() == Some(identity)),
            "回执身份改变，未覆盖记录"
        );
        if saved.status == "stopped"
            || saved.status == "cleanup_failed"
                && !matches!(result.status.as_str(), "stopped" | "cleanup_failed")
        {
            return Ok(());
        }
    }
    write_multi_launch_result(&root.join(MULTI_LAUNCH_RESULT_FILE), result)?;
    if shifted || recover_shift {
        current.identity = result.identity.clone();
        save_multi_instance_manifest(root, &current)?;
    }
    Ok(())
}

fn finish_multi_instance_cleanup(
    root: &Path,
    instance: &CodexMultiInstance,
    cleanup: anyhow::Result<()>,
    absent: impl Fn(&CodexMultiInstance) -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
    // worker 持有的启动快照可能还带着预选端口。探测与清理回执都按捕获的进程
    // 身份核实实际端口，写入时仍须在生命周期锁内通过清单和同代回执校验。
    let shifted = instance.identity.as_ref()
        .filter(|identity| {
            identity.debug_port != instance.debug_port || identity.helper_port != instance.helper_port
        })
        .map(|identity| CodexMultiInstance {
            debug_port: identity.debug_port,
            helper_port: identity.helper_port,
            ..instance.clone()
        });
    let instance = shifted.as_ref().unwrap_or(instance);
    let verified = cleanup.and_then(|()| {
        anyhow::ensure!(
            absent(instance)? && absent(instance)?,
            "实例进程或端口尚未完全释放"
        );
        Ok(())
    });
    let result = multi_instance_cleanup_result(instance, &verified);
    match (
        verified,
        write_multi_instance_result(root, instance, &result),
    ) {
        // A receipt-write failure must not hide the cleanup error that made the
        // receipt necessary (#3021). Callers surface `{error:#}` to the user.
        (Err(cleanup), Err(write)) => Err(anyhow::anyhow!("{cleanup:#}（回执未写入：{write:#}）")),
        (_verified, Err(write)) => Err(write),
        (verified, Ok(())) => verified,
    }
}

fn multi_instance_cleanup_result(
    instance: &CodexMultiInstance,
    verified: &anyhow::Result<()>,
) -> CodexMultiLaunchResult {
    CodexMultiLaunchResult {
        instance_id: instance.instance_id.clone(),
        generation: instance.generation,
        helper_port: Some(instance.helper_port),
        identity: instance.identity.clone(),
        status: if verified.is_ok() {
            "stopped"
        } else {
            "cleanup_failed"
        }
        .into(),
        message: match verified {
            Ok(()) => "Codex 多开实例已停止，清理完成。".into(),
            Err(error) => format!("Codex 多开实例清理未完成：{error:#}"),
        },
        finished_at_ms: current_timestamp_ms(),
        debug_port: Some(instance.debug_port),
        pid: instance
            .identity
            .as_ref()
            .map(|identity| identity.process_id),
    }
}

fn wait_for_multi_instance_absence(
    instance: &CodexMultiInstance,
    absent: impl Fn(&CodexMultiInstance) -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
    wait_for_multi_instance_absence_with_timeout(
        instance,
        absent,
        std::time::Duration::from_secs(10),
    )
}

fn wait_for_multi_instance_absence_with_timeout(
    instance: &CodexMultiInstance,
    absent: impl Fn(&CodexMultiInstance) -> anyhow::Result<bool>,
    timeout: std::time::Duration,
) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    let mut last_error = None;
    loop {
        if std::time::Instant::now() >= deadline {
            return Err(last_error.unwrap_or_else(|| anyhow::anyhow!("实例进程或端口尚未完全释放")));
        }
        match absent(instance).and_then(|first| Ok(first && absent(instance)?)) {
            Ok(true) if std::time::Instant::now() < deadline => return Ok(()),
            Ok(_) => {}
            Err(error)
                if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    !matches!(
                        error.kind(),
                        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData
                    )
                }) =>
            {
                last_error = Some(error)
            }
            Err(error) => return Err(error),
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(last_error.unwrap_or_else(|| anyhow::anyhow!("实例进程或端口尚未完全释放")));
        }
        std::thread::sleep(std::time::Duration::from_millis(100).min(deadline - now));
    }
}

/// 读取实例的启动结果；文件不存在或不是合法 JSON 时返回 `None`。
fn load_multi_launch_result(root: &Path) -> Option<CodexMultiLaunchResult> {
    let contents = std::fs::read_to_string(root.join(MULTI_LAUNCH_RESULT_FILE)).ok()?;
    serde_json::from_str(&contents).ok()
}

fn multi_instance_slug(value: &str) -> String {
    let slug = legacy_multi_instance_slug(value);
    if slug == value && !value.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return slug;
    }
    hashed_multi_instance_slug(&slug, value)
}

fn hashed_multi_instance_slug(slug: &str, value: &str) -> String {
    // 旧命名会合并连续的 '-'，使用双分隔符避免普通 ID 恰好等于散列路径。
    let digest = codex_plus_core::update::sha256_hex(value.as_bytes());
    format!("{}--{}", &slug[..slug.len().min(38)], &digest[..24])
}

fn legacy_multi_instance_slug(value: &str) -> String {
    let mut slug = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '-'
            }
        })
        .collect::<String>();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        "instance".to_string()
    } else {
        slug.chars().take(64).collect()
    }
}

fn multi_instance_user_data_dir(slug: &str) -> PathBuf {
    multi_instance_user_data_dir_with_root(
        slug,
        std::env::var_os("CODEX_ELECTRON_USER_DATA_PATH").map(PathBuf::from),
        codex_plus_core::paths::state_dir_override(),
    )
}

fn multi_instance_user_data_dir_with_root(
    slug: &str,
    electron_root: Option<PathBuf>,
    state: Option<PathBuf>,
) -> PathBuf {
    // 多开根与主实例 userData 同级，避免主实例清理时连带删除多开数据。
    if let Some(root) = electron_root.filter(|root| !root.as_os_str().is_empty()) {
        let parent = root.parent().unwrap_or_else(|| Path::new("."));
        let name = root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("CodexPlusPlus");
        return parent.join(format!("{name}-multi")).join(slug);
    }
    // 显式状态目录是多开的隔离边界；普通实例继续使用历史布局。
    if let Some(state) = state.filter(|path| !path.as_os_str().is_empty()) {
        return state.join("codex-multi").join(slug).join("user-data");
    }
    legacy_multi_instance_user_data_dir(slug)
}

/// 多开实例用户数据所在的根目录：当前布局的根，加上历史默认布局的根（布局切换前开的多开窗口仍在那里）。
/// 主实例的用户数据不会落在这些目录下（多开根与主实例 userData 同级）。
#[cfg_attr(not(windows), allow(dead_code))]
fn multi_instance_user_data_roots() -> Vec<PathBuf> {
    multi_instance_user_data_roots_with(
        std::env::var_os("CODEX_ELECTRON_USER_DATA_PATH").map(PathBuf::from),
        codex_plus_core::paths::state_dir_override(),
    )
}

fn multi_instance_user_data_roots_with(
    electron_root: Option<PathBuf>,
    state: Option<PathBuf>,
) -> Vec<PathBuf> {
    // 用占位实例名推出布局，再取到实例名那一级的上一层，与 multi_instance_user_data_dir_with_root 同源。
    const PROBE: &str = "codex-plus-root-probe";
    let root_of = |path: PathBuf| -> Option<PathBuf> {
        path.ancestors()
            .find(|ancestor| ancestor.file_name().is_some_and(|name| name == PROBE))
            .and_then(Path::parent)
            .map(Path::to_path_buf)
    };
    let mut roots: Vec<PathBuf> = [
        multi_instance_user_data_dir_with_root(PROBE, electron_root, state.clone()),
        multi_instance_user_data_dir_with_root(PROBE, None, state),
        legacy_multi_instance_user_data_dir(PROBE),
    ]
    .into_iter()
    .filter_map(root_of)
    .collect();
    roots.dedup();
    roots
}

fn legacy_multi_instance_user_data_dir(slug: &str) -> PathBuf {
    codex_plus_core::user_dirs::BaseDirs::new()
        .map(|dirs| {
            dirs.data_local_dir()
                .join("CodexPlusPlus")
                .join("multi")
                .join(slug)
        })
        .unwrap_or_else(|| {
            codex_plus_core::paths::default_app_state_dir()
                .join("user-data")
                .join(slug)
        })
}

fn multi_instance_extra_args(args: &[String]) -> Vec<String> {
    codex_plus_core::settings::normalize_codex_extra_args(args)
        .into_iter()
        .filter(|arg| {
            !arg.starts_with("--remote-debugging-port")
                && !arg.starts_with("--remote-allow-origins")
                && !arg.starts_with("--user-data-dir")
        })
        .collect()
}

fn absolutize_multi_instance_model_catalog(home: &Path) -> anyhow::Result<()> {
    let config_path = home.join("config.toml");
    let contents = std::fs::read_to_string(&config_path)?;
    let mut doc = codex_plus_core::relay_config::parse_isolated_instance_config(&contents)?;
    let Some(raw_path) = doc
        .get("model_catalog_json")
        .and_then(|item| item.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };
    let path = PathBuf::from(raw_path);
    if path.is_absolute() {
        return Ok(());
    }
    let absolute = home.join(path);
    doc["model_catalog_json"] = toml_edit::value(absolute.to_string_lossy().to_string());
    codex_plus_core::settings::atomic_write_secret(&config_path, doc.to_string().as_bytes())?;
    Ok(())
}

fn multi_instance_profile(
    codex_home: &Path,
    default_home: &Path,
    profile: &RelayProfile,
) -> anyhow::Result<RelayProfile> {
    let mut isolated = codex_plus_core::relay_config::pure_api_profile_for_isolated_instance(profile)?;
    if profile.relay_mode == RelayMode::PureApi {
        isolated.official_account_ref.clear();
        return Ok(isolated);
    }
    if profile.relay_mode == RelayMode::MixedApi || profile.official_mix_api_key {
        // 兼容旧混合档仅把 Key 放在登录快照中的情况。
        isolated.api_key = codex_plus_core::relay_config::relay_profile_api_key(profile);
    }
    let live = read_multi_instance_file(&codex_home.join("auth.json"))?;
    if let Some(bytes) = &live {
        anyhow::ensure!(
            serde_json::from_slice::<Value>(bytes)?.is_object(),
            "多开实例登录文件格式无效，请检查 auth.json"
        );
    }
    let initialized = codex_home.parent()
        .map(|root| multi_instance_manifest_path(root).try_exists())
        .transpose()?.unwrap_or(false);
    if live.is_some() || initialized {
        // 空快照让 apply 在配置锁内读取实例的最新登录。退出登录后也不能再从主账号补回。
        isolated.auth_contents.clear();
    } else {
        isolated = codex_plus_core::relay_config::resolve_relay_profile_for_apply(&isolated)?;
        if isolated.relay_mode == RelayMode::Official && isolated.auth_contents.trim().is_empty()
            && let Some(bytes) = read_multi_instance_file(&default_home.join("auth.json"))?
        {
            let contents = String::from_utf8(bytes)?;
            if codex_plus_core::official_login::official_login_from_auth_contents(&contents).is_some() {
                isolated.auth_contents = contents;
            }
        }
    }
    // worker 不应再次去主网关解析旧引用。
    isolated.official_account_ref.clear();
    Ok(isolated)
}

fn check_multi_instance_profile(
    codex_home: &Path,
    default_home: &Path,
    profile: &RelayProfile,
    common_config: &str,
) -> anyhow::Result<()> {
    let mut isolated = multi_instance_profile(codex_home, default_home, profile)?;
    if isolated.relay_mode != RelayMode::Official || isolated.official_mix_api_key {
        anyhow::ensure!(
            !codex_plus_core::relay_config::relay_profile_base_url(&isolated).trim().is_empty(),
            "当前供应商缺少上游地址，请先修复供应商配置"
        );
        anyhow::ensure!(
            isolated.uses_no_auth()
                || !codex_plus_core::relay_config::relay_profile_api_key(&isolated).is_empty(),
            "当前供应商缺少 API Key，请先修复供应商配置"
        );
    }
    codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut isolated)?;
    if isolated.use_common_config {
        codex_plus_core::relay_config::prepare_common_config_for_apply(common_config)?;
    }
    codex_plus_core::relay_proxy::read_profile_proxy(&profile.id)?;
    codex_plus_core::relay_features::read_stabilize_prompt_prefix(&profile.id)?;
    Ok(())
}

/// 把供应商写进多开实例自己的 CODEX_HOME，返回实际写入的 profile。
///
/// - 官方登录（含官方 + API 混合）：实例还没有 auth.json 时复制一次主实例的登录态，
///   用户也可以在新窗口里重新登录；永远不覆盖实例已有 auth.json。
/// - 纯 API（#2794）：不复制主实例的 auth，并且先经
///   `pure_api_profile_for_isolated_instance` 去掉快照里残留的 ChatGPT 登录态、把
///   `openai` 会话身份改回 `custom`。否则实例会以主进程的官方账号登录、消耗官方额度。
///
/// 只读主实例的 `default_home`，不改动它。
fn write_multi_instance_codex_home(
    codex_home: &Path,
    default_home: &Path,
    profile: &RelayProfile,
    common_config: &str,
    helper_port: u16,
    preserve_nonprovider: bool,
) -> anyhow::Result<RelayProfile> {
    codex_plus_core::relay_config::with_isolated_instance_config_lock(codex_home, || {
        let isolated = multi_instance_profile(codex_home, default_home, profile)?;
        apply_multi_instance_profile(
            codex_home,
            default_home,
            isolated,
            common_config,
            helper_port,
            preserve_nonprovider,
        )
    })
}

fn apply_multi_instance_profile(
    codex_home: &Path,
    default_home: &Path,
    mut profile: RelayProfile,
    common_config: &str,
    helper_port: u16,
    preserve_nonprovider: bool,
) -> anyhow::Result<RelayProfile> {
    // 写入前的实例 config：主实例没有 `[windows]` 时，用它区分「实例自己的沙箱设置」
    // 与「profile 快照带进来的旧值」（#3144）。
    let instance_live_before = String::from_utf8(
        read_multi_instance_file(&codex_home.join("config.toml"))?.unwrap_or_default()
    )?;
    let applied = codex_plus_core::relay_config::apply_relay_profile_with_preservation(
        codex_home,
        &profile,
        common_config,
        helper_port,
        preserve_nonprovider,
    )?;
    if profile.relay_mode == RelayMode::PureApi && !applied.configured {
        applied.rollback_live()?;
        anyhow::bail!("多开实例的供应商配置未通过写后校验，请检查地址和 API Key");
    }
    // Windows 沙箱实现是本机设置，沿用主实例当前的选择，不用 profile 快照里的旧值（#3144）。
    codex_plus_core::relay_config::align_isolated_instance_windows_settings(
        codex_home,
        default_home,
        &instance_live_before,
    )?;
    if profile.id == codex_plus_core::gateway::apply::CODEX_GATEWAY_RELAY_ID
        && let Some(catalog) = codex_plus_core::model_catalog::gateway_catalog_path(default_home)
        && catalog == default_home.join("model-catalogs/codex-plus-gateway.json")
        && catalog.is_file()
    {
        let config_path = codex_home.join("config.toml");
        let mut doc = codex_plus_core::relay_config::parse_isolated_instance_config(
            &std::fs::read_to_string(&config_path)?,
        )?;
        doc["model_catalog_json"] = toml_edit::value(catalog.to_string_lossy().to_string());
        codex_plus_core::settings::atomic_write_secret(&config_path, doc.to_string().as_bytes())?;
    }
    if profile.relay_mode != RelayMode::PureApi {
        profile.auth_contents.clear();
    }
    Ok(profile)
}

const MULTI_INSTANCE_SIGNED_OUT: &str = "electron-owner-atoms:signed-out";
const MULTI_INSTANCE_STATE: &str = ".codex-global-state.json";

fn read_multi_instance_state(
    home: &Path,
) -> anyhow::Result<Option<serde_json::Map<String, Value>>> {
    let Some(bytes) = read_multi_instance_file(&home.join(MULTI_INSTANCE_STATE))? else {
        return Ok(None);
    };
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    serde_json::from_slice(bytes)
        .map(Some)
        .map_err(|error| anyhow::anyhow!("无法读取 .codex-global-state.json，请修复原文件：{error}"))
}

fn multi_instance_permission_atoms(atoms: &Value) -> Option<Value> {
    let selected: serde_json::Map<_, _> = atoms.as_object()?.iter()
        .filter(|(name, _)| {
            name.starts_with("permission-selection-by-host-id:")
                || name.as_str() == "preferred-non-full-access-agent-mode-by-host-id"
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    (!selected.is_empty()).then_some(Value::Object(selected))
}

fn multi_instance_permission_owner(
    home: &Path,
    state: &serde_json::Map<String, Value>,
) -> Option<String> {
    let auth = String::from_utf8(read_multi_instance_file(&home.join("auth.json")).ok()??).ok()?;
    let account = codex_plus_core::official_login::chatgpt_account_id_from_auth_contents(&auth);
    codex_plus_core::native_auth::desktop_permission_owner(&auth)
        .into_iter()
        .chain((!account.is_empty()).then_some(account))
        .map(|id| format!("electron-owner-atoms:{id}"))
        .find(|owner| state.contains_key(owner))
}

/// 老版本会把所有账号都复制到实例，再把第一份选择原样复制给 signed-out。
/// 只清理仍与旧账号副本完全一致的越权项，保留实例后来改过的权限和其他数据。
fn repair_legacy_multi_instance_permissions(
    state: &mut serde_json::Map<String, Value>,
    current_owner: Option<&str>,
    effective: Option<&Value>,
) -> bool {
    let Some(current_owner) = current_owner else {
        return false;
    };
    let Some(signed_out) = state.get(MULTI_INSTANCE_SIGNED_OUT)
        .and_then(multi_instance_permission_atoms) else {
        return false;
    };
    let mut owners = state.iter().filter(|(owner, _)| {
        owner.starts_with("electron-owner-atoms:") && owner.as_str() != MULTI_INSTANCE_SIGNED_OUT
    }).filter_map(|(owner, atoms)| Some((owner, multi_instance_permission_atoms(atoms)?)));
    let Some((first, source)) = owners.next() else { return false };
    if current_owner == first || !owners.any(|(owner, _)| owner == current_owner) || signed_out != source {
        return false;
    }
    let Some(atoms) = state.get_mut(MULTI_INSTANCE_SIGNED_OUT).and_then(Value::as_object_mut) else {
        return false;
    };
    let mut changed = false;
    atoms.retain(|key, value| {
        if !key.starts_with("permission-selection-by-host-id:")
            || value.get("kind").and_then(Value::as_str) != Some("full-access")
            || effective.and_then(|prefs| prefs.get(key)) == Some(value)
        {
            return true;
        }
        changed = true;
        if let Some(current) = effective.and_then(|prefs| prefs.get(key)) {
            *value = current.clone();
            true
        } else {
            false
        }
    });
    changed
}

fn seed_multi_instance_state(home: &Path, default_home: &Path) -> anyhow::Result<()> {
    let path = home.join(MULTI_INSTANCE_STATE);
    let existing = read_multi_instance_state(home)?;
    if existing.is_none()
        && home.parent().is_some_and(|root| multi_instance_manifest_path(root).exists())
    {
        // 已有实例可能已将全局状态移入 SQLite。
        return Ok(());
    }
    let main = read_multi_instance_state(default_home).ok().flatten().unwrap_or_default();
    let current_owner = multi_instance_permission_owner(default_home, &main);
    let current = current_owner.as_ref()
        .and_then(|owner| main.get(owner))
        .and_then(multi_instance_permission_atoms);
    let signed_out = main.get(MULTI_INSTANCE_SIGNED_OUT)
        .and_then(multi_instance_permission_atoms)
        .or_else(|| current.clone());
    if let Some(mut state) = existing {
        if repair_legacy_multi_instance_permissions(&mut state, current_owner.as_deref(), signed_out.as_ref()) {
            codex_plus_core::settings::atomic_write(&path, &serde_json::to_vec_pretty(&state)?)?;
        }
        return Ok(());
    }

    let mut state = json!({
        "electron-persisted-atom-state": {
            "electron:onboarding-projectless-completed": true,
            "last_completed_onboarding": current_timestamp_ms() / 1000
        }
    });
    if let (Some(owner), Some(atoms)) = (current_owner, current) {
        state[owner] = atoms;
    }
    if let Some(atoms) = signed_out {
        state[MULTI_INSTANCE_SIGNED_OUT] = atoms;
    }
    codex_plus_core::settings::atomic_write(&path, &serde_json::to_vec_pretty(&state)?)
}

/// 多开实例自己的选项，存在实例目录里，跨重启保留。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMultiInstanceOptions {
    #[serde(default)]
    pub instance_id: String,
    /// 关掉 Codex 的 Windows 沙箱（#3259）：`[windows] sandbox` 只能选实现、没有「关闭」，
    /// 实测有效的是这两个 feature 开关，重启实例后生效（#3144）。
    #[serde(default)]
    pub disable_windows_sandbox: bool,
    /// 每个多开实例独立保存，不能继承主实例的 Local 登录设置。
    #[serde(default)]
    pub chatgpt_compat_enabled: bool,
}

const WINDOWS_SANDBOX_FEATURES: [&str; 2] = ["experimental_windows_sandbox", "windows_sandbox_service"];

fn multi_instance_options_path(root: &Path) -> PathBuf {
    root.join("options.json")
}

fn read_multi_instance_options(root: &Path) -> anyhow::Result<Option<CodexMultiInstanceOptions>> {
    read_multi_instance_file(&multi_instance_options_path(root))?
        .map(|bytes| serde_json::from_slice(&bytes).map_err(Into::into))
        .transpose()
}

fn load_multi_instance_options(
    root: &Path,
    instance_id: &str,
) -> anyhow::Result<CodexMultiInstanceOptions> {
    let Some(options) = read_multi_instance_options(root)? else {
        return Ok(CodexMultiInstanceOptions::default());
    };
    anyhow::ensure!(
        options.instance_id == instance_id,
        "多开实例选项与请求身份不一致，请检查 options.json"
    );
    Ok(options)
}

/// 关：`[features]` 里两项写成 false。开：只去掉值为 false 的这两项（交还给 Codex 默认）。
fn write_multi_instance_sandbox_features(codex_home: &Path, disable: bool) -> anyhow::Result<()> {
    let config_path = codex_home.join("config.toml");
    let Some(contents) = read_multi_instance_file(&config_path)? else {
        return Ok(());
    };
    if let Some(updated) = multi_instance_sandbox_config(std::str::from_utf8(&contents)?, disable)? {
        codex_plus_core::settings::atomic_write_secret(&config_path, updated.as_bytes())?;
    }
    Ok(())
}

fn multi_instance_sandbox_config(contents: &str, disable: bool) -> anyhow::Result<Option<String>> {
    let mut doc = codex_plus_core::relay_config::parse_isolated_instance_config(contents)?;
    let mut changed = false;
    if let Some(features) = doc.get("features") {
        anyhow::ensure!(features.is_table_like(), "config.toml 里的 features 不是表");
    }
    if disable {
        if !doc.contains_key("features") {
            doc["features"] = toml_edit::table();
        }
        let features = doc["features"]
            .as_table_like_mut()
            .ok_or_else(|| anyhow::anyhow!("config.toml 里的 features 不是表"))?;
        for key in WINDOWS_SANDBOX_FEATURES {
            if features.get(key).and_then(toml_edit::Item::as_bool) != Some(false) {
                features.insert(key, toml_edit::value(false));
                changed = true;
            }
        }
    } else if let Some(features) = doc.get_mut("features").and_then(toml_edit::Item::as_table_like_mut) {
        for key in WINDOWS_SANDBOX_FEATURES {
            if features.get(key).and_then(toml_edit::Item::as_bool) == Some(false) {
                features.remove(key);
                changed = true;
            }
        }
        if changed && features.is_empty() {
            doc.remove("features");
        }
    }
    Ok(changed.then(|| doc.to_string()))
}

fn save_multi_instance_sandbox_options(
    root: &Path,
    options: &CodexMultiInstanceOptions,
) -> anyhow::Result<()> {
    save_multi_instance_sandbox_options_with(root, options, codex_plus_core::settings::atomic_write)
}

fn save_multi_instance_sandbox_options_with(
    root: &Path,
    options: &CodexMultiInstanceOptions,
    publish: impl FnOnce(&Path, &[u8]) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let home = root.join("codex-home");
    anyhow::ensure!(!root.is_symlink() && !home.is_symlink(), "实例目录无效");
    std::fs::create_dir_all(root)?;
    let _lifecycle = codex_plus_core::multi_worker::lock_instance_lifecycle(root)?;
    if let Some(instance) = read_multi_instance_manifest(root)? {
        anyhow::ensure!(
            !instance.is_main && instance.instance_id == options.instance_id,
            "实例目录身份与请求不一致"
        );
    }
    load_multi_instance_options(root, &options.instance_id)?;
    let options_bytes = serde_json::to_vec_pretty(options)?;
    let options_path = multi_instance_options_path(root);
    let publish = || publish(&options_path, &options_bytes);
    if !home.try_exists()? {
        return publish();
    }

    // 新实例等首次生成配置时应用；已有配置先完整解析，最后才发布选项。
    codex_plus_core::relay_config::with_isolated_instance_config_lock(&home, || {
        let config_path = home.join("config.toml");
        let Some(original) = read_multi_instance_file(&config_path)? else {
            return publish();
        };
        let Some(updated) = multi_instance_sandbox_config(
            std::str::from_utf8(&original)?,
            options.disable_windows_sandbox,
        )? else {
            return publish();
        };
        codex_plus_core::settings::atomic_write_secret(&config_path, updated.as_bytes())?;
        if let Err(error) = publish() {
            anyhow::ensure!(
                std::fs::read(&config_path)? == updated.as_bytes(),
                "{error}；配置已被外部修改，无法回滚"
            );
            codex_plus_core::settings::atomic_write_secret(&config_path, &original)
                .map_err(|restore| anyhow::anyhow!("{error}；恢复原配置失败：{restore}"))?;
            return Err(error);
        }
        Ok(())
    })
}

#[tauri::command]
pub fn list_codex_multi_instance_options() -> CommandResult<Value> {
    let base = codex_plus_core::paths::default_app_state_dir().join("codex-multi");
    let options: Vec<CodexMultiInstanceOptions> = std::fs::read_dir(&base)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = std::path::absolute(entry.path()).ok()?;
            let options = read_multi_instance_options(&path).ok()??;
            if multi_instance_root(&options.instance_id).ok()? != path
                || read_multi_instance_manifest(&path).ok()?.is_some_and(|instance| {
                    instance.is_main || instance.instance_id != options.instance_id
                })
            {
                return None;
            }
            Some(options)
        })
        .collect();
    ok("已读取多开实例选项。", json!({ "options": options }))
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMultiInstanceSandboxRequest {
    pub instance_id: String,
    pub disabled: bool,
}

#[tauri::command]
pub fn set_codex_multi_instance_windows_sandbox(
    request: CodexMultiInstanceSandboxRequest,
) -> CommandResult<Value> {
    let instance_id = request.instance_id.trim().to_string();
    if instance_id.is_empty() || instance_id == "main" {
        return failed("只能给多开实例设置。", json!({ "instanceId": instance_id }));
    }
    let _operation = multi_instance_mutation_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let root = match multi_instance_root(&instance_id) {
        Ok(root) => root,
        Err(error) => return failed(&format!("核对多开实例目录失败：{error}"), json!({ "instanceId": instance_id })),
    };
    let mut options = match load_multi_instance_options(&root, &instance_id) {
        Ok(options) => options,
        Err(error) => return failed(&format!("读取多开实例选项失败：{error}"), json!({ "instanceId": instance_id })),
    };
    options.instance_id = instance_id.clone();
    options.disable_windows_sandbox = request.disabled;
    let result = save_multi_instance_sandbox_options(&root, &options);
    if let Err(error) = result {
        return failed(&format!("保存多开实例的沙箱设置失败：{error}"), json!({ "instanceId": instance_id }));
    }
    let running = load_multi_instance_manifest(&root)
        .ok()
        .is_some_and(|instance| multi_instance_is_running(&instance));
    let message = match (request.disabled, running) {
        (true, true) => "已关闭这个实例的 Windows 沙箱，重启该实例后生效。",
        (true, false) => "已关闭这个实例的 Windows 沙箱，下次启动时生效。",
        (false, true) => "已恢复这个实例的 Windows 沙箱，重启该实例后生效。",
        (false, false) => "已恢复这个实例的 Windows 沙箱，下次启动时生效。",
    };
    ok(message, json!({ "options": options, "running": running }))
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexMultiInstanceLocalLoginRequest {
    pub instance_id: String,
    pub enabled: bool,
}

#[tauri::command]
pub fn set_codex_multi_instance_local_login(
    request: CodexMultiInstanceLocalLoginRequest,
) -> CommandResult<Value> {
    let instance_id = request.instance_id.trim().to_string();
    if instance_id.is_empty() || instance_id == "main" {
        return failed("只能给多开实例设置 Local 登录。", json!({ "instanceId": instance_id }));
    }
    let _operation = multi_instance_mutation_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let root = match multi_instance_root(&instance_id) {
        Ok(root) => root,
        Err(error) => return failed(&format!("核对多开实例目录失败：{error}"), json!({ "instanceId": instance_id })),
    };
    let mut options = match load_multi_instance_options(&root, &instance_id) {
        Ok(options) => options,
        Err(error) => return failed(&format!("读取多开实例选项失败：{error}"), json!({ "instanceId": instance_id })),
    };
    options.instance_id = instance_id.clone();
    options.chatgpt_compat_enabled = request.enabled;
    if let Err(error) = save_multi_instance_sandbox_options(&root, &options) {
        return failed(&format!("保存多开实例 Local 登录设置失败：{error}"), json!({ "instanceId": instance_id }));
    }
    let running = load_multi_instance_manifest(&root)
        .ok()
        .is_some_and(|instance| multi_instance_is_running(&instance));
    let message = if running {
        "已保存这个实例的 Local 登录设置，重启该实例后生效。"
    } else if request.enabled {
        "已为这个实例开启 Local 登录，下次启动时生效。"
    } else {
        "已为这个实例关闭 Local 登录，下次启动时生效。"
    };
    ok(message, json!({ "options": options, "running": running }))
}

fn remove_invalid_multi_instance_mcp_servers(home: &Path) -> anyhow::Result<()> {
    let config_path = home.join("config.toml");
    let contents = std::fs::read_to_string(&config_path)?;
    let mut doc = codex_plus_core::relay_config::parse_isolated_instance_config(&contents)?;
    let Some(servers) = doc
        .get_mut("mcp_servers")
        .and_then(toml_edit::Item::as_table_like_mut)
    else {
        return Ok(());
    };
    let invalid = servers
        .iter()
        .filter_map(|(id, item)| {
            let table = item.as_table_like()?;
            let valid = ["command", "url"].iter().any(|key| {
                table
                    .get(*key)
                    .and_then(toml_edit::Item::as_str)
                    .is_some_and(|value| !value.trim().is_empty())
            });
            (!valid).then_some(id.to_string())
        })
        .collect::<Vec<_>>();
    if invalid.is_empty() {
        return Ok(());
    }
    for id in invalid {
        servers.remove(&id);
    }
    if servers.is_empty() {
        doc.as_table_mut().remove("mcp_servers");
    }
    codex_plus_core::settings::atomic_write_secret(&config_path, doc.to_string().as_bytes())?;
    Ok(())
}

fn select_multi_instance_port(requested: u16, instance_id: &str) -> u16 {
    let base = if requested > 0 {
        requested
    } else {
        let sum = instance_id
            .bytes()
            .fold(0u16, |sum, byte| sum.wrapping_add(byte as u16));
        9300u16.saturating_add(sum % 500)
    };
    (0..1000)
        .map(|offset| base.saturating_add(offset))
        .find(|port| *port > 0 && std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .unwrap_or(base)
}

#[tauri::command]
pub async fn restart_codex_plus(request: LaunchRequest) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || restart_codex_plus_blocking(request)).await {
        Ok(result) => result,
        Err(error) => failed(&format!("重启后台任务失败：{error}"), json!({})),
    }
}

static LAUNCH_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

struct LaunchGuard;

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        LAUNCH_IN_PROGRESS.store(false, Ordering::Release);
    }
}

fn try_acquire_launch_guard() -> Result<LaunchGuard, &'static str> {
    LAUNCH_IN_PROGRESS
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .map(|_| LaunchGuard)
        .map_err(|_| "启动或重启正在进行，请等待本次操作完成。")
}

/// 供自动接管守护线程复用同一把串行锁：它与用户点「启动/重启」必须互斥，
/// 否则会出现两套 launcher 会话抢同一个官方 App。
pub fn try_acquire_launch_guard_for_takeover() -> Result<impl Drop, &'static str> {
    try_acquire_launch_guard()
}

/// 是否有启动/重启在途（判据用，只读）。
pub fn launch_in_progress() -> bool {
    LAUNCH_IN_PROGRESS.load(Ordering::Acquire)
}

/// 补挂时即使目标在复核后退出，也不能退回到启动新窗口。
pub fn run_auto_takeover_launch(request: LaunchRequest, restarting: bool) -> Result<(), String> {
    if crate::app_is_exiting() {
        return Err("Codex++ 正在退出，未启动 Codex".to_string());
    }
    let launch_options = codex_plus_launcher::LaunchOptions {
        app_dir: (!request.app_path.trim().is_empty())
            .then(|| PathBuf::from(request.app_path.trim())),
        debug_port: request.debug_port,
        helper_port: request.helper_port,
        status_store: StatusStore::default(),
        ..Default::default()
    };
    // 自动接管也走常驻 helper：Codex 之后退出时本地代理仍可被外部客户端使用。
    sync_resident_helper();
    if restarting {
        return codex_plus_launcher::start(launch_options).map_err(|error| error.to_string());
    }
    match codex_plus_launcher::resume_if_running(launch_options) {
        Ok(true) => Ok(()),
        Ok(false) => Err("恢复后台服务时 Codex 调试连接已断开".to_string()),
        Err(error) => Err(error.to_string()),
    }
}

#[tauri::command(async)]
pub fn weixin_connect_check_import_directory(
    work_dir: String,
    allow_from: String,
    allow_outbound_attachments: bool,
) -> Result<(), String> {
    let path = Path::new(work_dir.trim());
    if !path.is_absolute() || !path.is_dir() {
        return Err("该工作目录不存在或无法访问，请选择其他目录。".into());
    }
    codex_plus_core::connect::outbound::validate_settings(
        allow_outbound_attachments,
        &allow_from,
        &work_dir,
    )
    .map_err(|error| error.to_string())
}

// 界面会轮询 / 聚焦时读：不占主线程。
#[tauri::command(async)]
pub fn load_auto_takeover_state() -> CommandResult<crate::auto_takeover::AutoTakeoverPayload> {
    ok("自动接管状态已加载。", crate::auto_takeover::payload())
}

#[tauri::command]
pub fn take_over_codex_now() -> CommandResult<crate::auto_takeover::AutoTakeoverPayload> {
    match crate::auto_takeover::take_over_now() {
        Ok(()) => ok("已发起接管。", crate::auto_takeover::payload()),
        Err(message) => failed(&message, crate::auto_takeover::payload()),
    }
}

#[tauri::command]
pub fn pause_auto_takeover_for_instance() -> CommandResult<crate::auto_takeover::AutoTakeoverPayload>
{
    match crate::auto_takeover::pause_until_next_instance() {
        Ok(()) => ok(
            "本次不再自动接管，重启官方 App 后恢复。",
            crate::auto_takeover::payload(),
        ),
        Err(message) => failed(&message, crate::auto_takeover::payload()),
    }
}

type ClaudeAutoTakeoverResult = CommandResult<crate::claude_auto_takeover::ClaudeAutoTakeoverPayload>;

/// Claude 自动接管的几个命令都要探测进程（pgrep / ps），放到阻塞线程里跑，不占主线程。
async fn claude_auto_takeover_command(
    success: &'static str,
    action: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> ClaudeAutoTakeoverResult {
    let result = tauri::async_runtime::spawn_blocking(action)
        .await
        .unwrap_or_else(|error| Err(format!("Claude 自动接管操作失败：{error}")));
    let payload = tauri::async_runtime::spawn_blocking(crate::claude_auto_takeover::payload)
        .await
        .unwrap_or_else(|_| crate::claude_auto_takeover::payload());
    match result {
        Ok(()) => ok(success, payload),
        Err(message) => failed(&message, payload),
    }
}

#[tauri::command]
pub async fn load_claude_auto_takeover_state() -> ClaudeAutoTakeoverResult {
    claude_auto_takeover_command("Claude 自动接管状态已加载。", || Ok(())).await
}

/// 开关单独写 settings.json（前端随后广播设置已变，App 只合并这个键），保存后立刻生效。
#[tauri::command]
pub async fn set_claude_auto_takeover(enabled: bool) -> ClaudeAutoTakeoverResult {
    claude_auto_takeover_command(
        if enabled { "Claude 自动接管已开启。" } else { "Claude 自动接管已关闭。" },
        move || crate::claude_auto_takeover::set_enabled(enabled),
    )
    .await
}

#[tauri::command]
pub async fn take_over_claude_now() -> ClaudeAutoTakeoverResult {
    claude_auto_takeover_command("已发起接管。", crate::claude_auto_takeover::take_over_now).await
}

#[tauri::command]
pub async fn pause_claude_auto_takeover_for_instance() -> ClaudeAutoTakeoverResult {
    claude_auto_takeover_command(
        "本次不再自动接管，重开 Claude 后恢复。",
        crate::claude_auto_takeover::pause_until_next_instance,
    )
    .await
}

#[derive(Debug, PartialEq, Eq)]
enum RestartDisposition {
    LaunchOnly,
    StopAndRestart,
}

fn restart_disposition(
    sync_active_relay: bool,
    app_running: bool,
    is_windows: bool,
) -> RestartDisposition {
    if !is_windows && !sync_active_relay && !app_running {
        RestartDisposition::LaunchOnly
    } else {
        RestartDisposition::StopAndRestart
    }
}

fn restart_codex_plus_blocking(request: LaunchRequest) -> CommandResult<Value> {
    let _launch_guard = match try_acquire_launch_guard() {
        Ok(guard) => guard,
        Err(message) => return failed(message, json!({})),
    };
    let request = normalize_launch_request(request);
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "manager.restart_requested",
        json!({
            "debug_port": request.debug_port,
            "helper_port": request.helper_port,
            "app_path": request.app_path.trim(),
            "sync_active_relay": request.sync_active_relay
        }),
    );
    let app_running = main_codex_may_be_running(request.debug_port);
    if restart_disposition(request.sync_active_relay, app_running, cfg!(windows))
        == RestartDisposition::LaunchOnly
    {
        // Windows 始终先执行停止流程；其他平台保留原来的直接启动分支。
        return spawn_codex_plus_launch_with(
            request,
            "Codex 未运行，已按直接启动方式在后台唤起。",
            start_embedded_launcher_for_restart,
        );
    }
    let Ok(_guard) = relay_switch_mutex().try_lock() else {
        return failed(
            "供应商切换正在进行或锁不可用，未执行重启；请稍后重试。",
            json!({}),
        );
    };
    let settings = if request.sync_active_relay {
        match SettingsStore::default().load() {
            Ok(settings) => Some(settings),
            Err(error) => {
                return failed(
                    &format!("读取已保存供应商设置失败，未执行重启：{error}"),
                    json!({
                        "debugPort": request.debug_port,
                        "helperPort": request.helper_port
                    }),
                );
            }
        }
    } else {
        None
    };
    let provider_guard = match ensure_provider_sync_is_idle_before_stop() {
        Ok(guard) => guard,
        Err(message) => return failed(&message, json!({})),
    };
    // 停止 Codex 后清理同进程后台服务，再确认浏览器恢复结果。
    // 先记录停止阶段，让界面在等待期间显示进度（issue #2403）。
    // 该状态带的是当前时间戳，早于后面返回给前端的 launch_started_at_ms，
    // 因此等待完成度判定时会被视作 stale，不会误报成最终结果。
    let store = StatusStore::default();
    let previous_status = store.load_latest().ok().flatten();
    let stopping = requested_launch_status_with_phase(
        &request,
        "stopping",
        "正在停止 Codex 并清理后台服务…",
        current_timestamp_ms(),
        "restart_stopping",
        10,
    );
    let _ = store.save_latest(&stopping);
    let native_browser_shutdown = match stop_codex_plus_for_restart(
        || stop_main_codex_process(&request).map(|_| ()),
        codex_plus_launcher::stop_after_codex_exit,
        wait_native_browser_shutdown,
    ) {
        Ok(shutdown) => shutdown,
        Err(error) => {
            let message = restart_stop_failure_message(&error);
            recover_stopping_status(
                &store,
                &stopping,
                previous_status.filter(|_| matches!(error, RestartStopError::Codex(_))),
                &message,
            );
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "manager.restart_stop_failed",
                json!({"debug_port": request.debug_port, "message": message}),
            );
            return failed(
                &message,
                json!({"debugPort": request.debug_port, "helperPort": request.helper_port}),
            );
        }
    };
    let native_browser_restore_failed = matches!(
        native_browser_shutdown,
        codex_plus_core::native_browser::NativeBrowserShutdown::RestoreFailed
    );
    if native_browser_restore_failed {
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "native_browser.cleanup_not_restored",
            json!({"state": "blocked"}),
        );
    }
    if let Err(error) = prepare_fixed_helper_port_for_restart(settings.as_ref()) {
        let message = format!("重启 Codex 失败：{error:#}");
        recover_stopping_status(&store, &stopping, None, &message);
        return failed(
            &message,
            json!({"debugPort": request.debug_port, "helperPort": request.helper_port}),
        );
    }
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "manager.restart_starting",
        json!({
            "debug_port": request.debug_port,
            "helper_port": request.helper_port,
            "app_path": request.app_path.trim(),
            "sync_active_relay": request.sync_active_relay
        }),
    );
    let launch_started_at_ms = current_timestamp_ms();
    if let Err(error) = save_requested_launch_status(
        &request,
        "starting",
        "Codex++ launcher is starting",
        launch_started_at_ms,
    ) {
        let message = format!("记录重启状态失败，未执行重启：{error}");
        recover_stopping_status(&store, &stopping, None, &message);
        return failed(
            &message,
            json!({
                "debugPort": request.debug_port,
                "helperPort": request.helper_port,
                "syncActiveRelay": request.sync_active_relay
            }),
        );
    }
    let mut restart_message = "Codex 已请求重启，启动任务正在后台运行。".to_string();
    match restart_codex_plus_after_stop(&request, &home, settings.as_ref(), |request| {
        #[cfg(windows)]
        let start = start_embedded_launcher;
        #[cfg(not(windows))]
        let start = start_embedded_launcher_for_restart;
        spawn_after_provider_guard_release(provider_guard, request, start)
    }) {
        Ok(warnings) => {
            for warning in warnings {
                restart_message.push_str("\n\n");
                restart_message.push_str(&warning);
            }
            let (debug_port, helper_port, started_at_ms) =
                accepted_launch_identity(&request, launch_started_at_ms);
            CommandResult {
                status: "accepted".to_string(),
                message: restart_message,
                payload: json!({
                    "debugPort": debug_port,
                    "helperPort": helper_port,
                    "syncActiveRelay": request.sync_active_relay,
                    "launchStartedAtMs": started_at_ms,
                    "nativeBrowserRestoreFailed": native_browser_restore_failed,
                    "forcedStoppedLauncherCount": 0
                }),
            }
        }
        Err(error) => {
            let message = format!("重启 Codex 失败：{error}");
            let _ =
                save_requested_launch_status(&request, "failed", &message, launch_started_at_ms);
            failed(
                &message,
                json!({
                    "debugPort": request.debug_port,
                    "helperPort": request.helper_port,
                    "syncActiveRelay": request.sync_active_relay,
                    "launchStartedAtMs": launch_started_at_ms,
                    "nativeBrowserRestoreFailed": native_browser_restore_failed
                }),
            )
        }
    }
}

/// 结束主 Codex 进程并确认退出。重启和「停止 Codex」共用。
fn stop_main_codex_process(request: &LaunchRequest) -> anyhow::Result<usize> {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        let session = codex_plus_launcher::session_snapshot();
        let needs_settings = (session.launch_extra_args.is_none() && !session.owned)
            || (session.app_dir.is_none() && request.app_path.trim().is_empty());
        let settings = needs_settings
            .then(|| SettingsStore::default().load())
            .transpose()?;
        // 设置可能在启动后被编辑；停止时沿用该会话真正使用过的参数。
        let launch_extra_args = session
            .launch_extra_args
            .as_deref()
            .or_else(|| {
                (!session.owned).then(|| {
                    settings
                        .as_ref()
                        .map(|settings| settings.codex_extra_args.as_slice())
                        .unwrap_or_default()
                })
            });
        let owned_debug_port = session.owned.then_some(session.debug_port).flatten();
        let app_dir = session.app_dir.or_else(|| {
            codex_plus_core::app_paths::resolve_codex_app_dir_with_saved(
                (!request.app_path.trim().is_empty())
                    .then(|| Path::new(request.app_path.trim())),
                settings
                    .as_ref()
                    .map(|settings| settings.codex_app_path.as_str()),
            )
        });
        let app_dir = app_dir.ok_or_else(|| anyhow::anyhow!("无法核实 Codex 应用路径"))?;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let debug_port = owned_debug_port.unwrap_or(request.debug_port);
            let count = codex_plus_core::watcher::stop_main_codex_processes_and_wait(
                &app_dir,
                debug_port,
                launch_extra_args.unwrap_or_default(),
                &multi_instance_user_data_roots(),
            )?;
            anyhow::ensure!(
                count != 0 || !session.owned,
                "无法确认托管的 Codex 主进程已退出，请稍后重试"
            );
            #[cfg(target_os = "linux")]
            anyhow::ensure!(
                !codex_plus_core::cdp::endpoint_available(debug_port),
                "调试端口仍被占用，无法确认主实例归属，请检查多开窗口或更换端口"
            );
            return Ok(count);
        }
        #[cfg(windows)]
        let executable = codex_plus_core::app_paths::build_codex_executable(&app_dir);
        // 多开窗口与主实例同一入口，按用户数据目录跳过它们（#3160）。
        #[cfg(windows)]
        return codex_plus_core::watcher::stop_windows_main_codex_processes_excluding_and_wait(
            &executable,
            owned_debug_port,
            launch_extra_args,
            &multi_instance_user_data_roots(),
        );
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let debug_port = request.debug_port;
        let was_running = codex_plus_core::cdp::endpoint_available(debug_port);
        codex_plus_core::watcher::stop_codex_processes_for_debug_port_and_wait(debug_port);
        anyhow::ensure!(!codex_plus_core::cdp::endpoint_available(debug_port), "Codex 进程尚未退出");
        Ok(usize::from(was_running))
    }
}

/// 主窗口重载或仅剩 worker 时 CDP 没有可注入页面，仍须按实际托管会话核实进程。
fn main_codex_may_be_running(requested: u16) -> bool {
    main_codex_needs_process_check(
        codex_plus_launcher::session_snapshot().owned,
        requested,
        codex_plus_core::cdp::endpoint_available,
    )
}

fn main_codex_needs_process_check(
    owned: bool,
    requested: u16,
    endpoint_available: impl FnOnce(u16) -> bool,
) -> bool {
    owned || endpoint_available(requested)
}

/// 主 Codex 开着却没带调试端口：从 Dock / Finder 等外部启动，调试端口探测不到它。
/// 只在 macOS 上能精确区分它和多开实例；其它平台维持「只认调试端口」。
fn main_codex_running_without_debug_port() -> bool {
    #[cfg(target_os = "macos")]
    return !codex_plus_core::watcher::find_macos_codex_processes_without_debug_port().is_empty();
    #[cfg(not(target_os = "macos"))]
    false
}

fn wait_native_browser_shutdown()
-> anyhow::Result<codex_plus_core::native_browser::NativeBrowserShutdown> {
    codex_plus_core::native_browser::wait_for_monitor_shutdown(std::time::Duration::from_secs(10))
}

/// 侧栏 Codex 行的「停止」：走和重启相同的停止流程（结束进程 → 清理后台服务 → 等浏览器恢复），
/// 只是不再启动新实例。状态记为 stopped / user_stopped，前端据此不把它当成「意外停止」。
#[tauri::command]
pub async fn stop_codex_plus(request: LaunchRequest) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || stop_codex_plus_blocking(request)).await {
        Ok(result) => result,
        Err(error) => failed(&format!("停止后台任务失败：{error}"), json!({})),
    }
}

fn stop_codex_plus_blocking(request: LaunchRequest) -> CommandResult<Value> {
    let _launch_guard = match try_acquire_launch_guard() {
        Ok(guard) => guard,
        Err(message) => return failed(message, json!({})),
    };
    let request = normalize_launch_request(request);
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "manager.stop_requested",
        json!({
            "debug_port": request.debug_port,
            "helper_port": request.helper_port,
            "app_path": request.app_path.trim()
        }),
    );
    if !cfg!(windows)
        && !main_codex_may_be_running(request.debug_port)
        && !main_codex_running_without_debug_port()
    {
        return ok("Codex 没有在运行。", json!({}));
    }
    let Ok(_guard) = relay_switch_mutex().try_lock() else {
        return failed("供应商切换正在进行，未停止 Codex；请稍后重试。", json!({}));
    };
    let _provider_guard = match ensure_provider_sync_is_idle_before_stop() {
        Ok(guard) => guard,
        Err(message) => return failed(&message, json!({})),
    };
    // 停止失败时要放回原状态，否则界面一直停在「正在停止」（#3160）。
    let store = StatusStore::default();
    let previous_status = store.load_latest().ok().flatten();
    let stopping = requested_launch_status_with_phase(
        &request,
        "stopping",
        "正在停止 Codex 并清理后台服务…",
        current_timestamp_ms(),
        "user_stopping",
        10,
    );
    let _ = store.save_latest(&stopping);
    let mut stopped_count = None;
    match stop_codex_plus_for_restart(
        || {
            let count = stop_main_codex_process(&request)?;
            stopped_count = Some(count);
            Ok(())
        },
        codex_plus_launcher::stop_after_codex_exit,
        wait_native_browser_shutdown,
    ) {
        Ok(_) => {
            let stopped_count = stopped_count.unwrap_or_default();
            let message = if stopped_count == 0 {
                "Codex 没有在运行。"
            } else {
                "Codex 已停止。"
            };
            let _ = StatusStore::default().save_latest(&requested_launch_status_with_phase(
                &request,
                "stopped",
                message,
                current_timestamp_ms(),
                "user_stopped",
                100,
            ));
            ok(message, json!({ "stoppedCount": stopped_count }))
        }
        Err(error) => {
            let message = stop_failure_message(&error);
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "manager.stop_failed",
                json!({"debug_port": request.debug_port, "message": message}),
            );
            recover_stopping_status(
                &store,
                &stopping,
                previous_status.filter(|_| matches!(error, RestartStopError::Codex(_))),
                &message,
            );
            failed(&message, json!({}))
        }
    }
}

// 仅回滚本次停止的中间态，保留 launcher 已写入的新状态。主进程已停止后不能恢复旧的 running。
fn recover_stopping_status(
    store: &StatusStore,
    stopping: &LaunchStatus,
    previous: Option<LaunchStatus>,
    message: &str,
) {
    if store.load_latest().ok().flatten().as_ref() != Some(stopping) {
        return;
    }
    let recovered = previous
        .filter(|status| !matches!(status.status.as_str(), "starting" | "stopping"))
        .unwrap_or_else(|| LaunchStatus {
            status: "failed".to_string(),
            message: message.to_string(),
            phase: None,
            progress: None,
            ..stopping.clone()
        });
    let _ = store.save_latest(&recovered);
}

fn stop_failure_message(error: &RestartStopError) -> String {
    match error {
        RestartStopError::Codex(error) => format!("Codex 进程尚未确认退出：{error}"),
        RestartStopError::NativeBrowser(error) => {
            format!("Codex 已停止，但原生浏览器文件尚未恢复：{error}")
        }
        RestartStopError::Runtime(error) => {
            format!("Codex 已停止，但后台服务尚未清理完成：{error}")
        }
    }
}

fn stop_codex_plus_for_restart(
    stop_codex: impl FnOnce() -> anyhow::Result<()>,
    stop_runtime: impl FnOnce() -> anyhow::Result<()>,
    wait_native: impl FnOnce() -> anyhow::Result<codex_plus_core::native_browser::NativeBrowserShutdown>,
) -> Result<codex_plus_core::native_browser::NativeBrowserShutdown, RestartStopError> {
    // 后台服务持有浏览器恢复任务。停止服务须等待它清理，不能结束主进程。
    stop_codex().map_err(RestartStopError::Codex)?;
    stop_runtime().map_err(RestartStopError::Runtime)?;
    wait_native().map_err(RestartStopError::NativeBrowser)
}

#[derive(Debug)]
enum RestartStopError {
    Codex(anyhow::Error),
    NativeBrowser(anyhow::Error),
    Runtime(anyhow::Error),
}

fn restart_stop_failure_message(error: &RestartStopError) -> String {
    match error {
        RestartStopError::Codex(error) => {
            format!("Codex 进程尚未确认退出，未清理原生浏览器或启动新实例：{error}")
        }
        RestartStopError::NativeBrowser(error) => {
            let summary = if error
                .downcast_ref::<codex_plus_core::native_browser::NativeBrowserCleanupStillRunning>()
                .is_some()
            {
                "仍在恢复"
            } else {
                "恢复失败"
            };
            format!("Codex 已请求停止，但原生浏览器文件{summary}，未启动新实例：{error}")
        }
        RestartStopError::Runtime(error) => {
            format!("Codex 已请求停止，但后台服务尚未清理完成，未启动新实例：{error}")
        }
    }
}

/// 让本地协议代理 helper 常驻（见 core `resident_helper`）。
///
/// helper 过去只随 `launch_and_inject` 的 Codex 会话启动、Codex 退出即关闭；
/// 而 live `config.toml` 里写死了本地代理地址，于是终端 `codex`、IDE 插件等
/// 不经过 Codex++ 启动的客户端会连到一个没人监听的端口。现在只要管理器在跑、
/// 且当前供应商需要本地代理，就把 helper 托管在管理器进程里：Codex 会话退出
/// 不影响它，只有 Codex++ 退出才停止。Claude 副本开着语音输入时同理常驻，
/// 它的转写也走这个 helper。
///
/// 返回实际监听的端口；当前配置不需要本地代理或启动失败时返回 `None`。
/// 失败只记诊断日志，不打断调用方（启动链路会按旧逻辑自行 bind/重试）。
pub fn sync_resident_helper() -> Option<u16> {
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    let settings = match SettingsStore::default().load() {
        Ok(settings) => Some(settings),
        Err(error) => {
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "manager.resident_helper.settings_failed",
                serde_json::json!({ "message": error.to_string() }),
            );
            None
        }
    };
    // 两个信号取并集：
    // - 设置里当前供应商需要固定协议代理端口（启动流程随后会把 config.toml 指向它）；
    // - live config.toml 已经指向本地代理（Codex 现在就会把请求发过来，哪怕设置
    //   尚未同步/更新）。
    let settings_need_proxy = settings
        .as_ref()
        .and_then(codex_plus_core::launcher::required_fixed_helper_port)
        .is_some();
    // 第三个信号：Claude 副本的语音入口要靠 helper 转写，没在跑 Codex 时也得有人监听。
    let claude_voice_needs_helper = settings
        .as_ref()
        .is_some_and(codex_plus_core::claude_localization::voice_input_needs_helper);
    // 第四个信号：有 Agent 开着网关模式，它的请求随时会打到 helper 的 `/gw/*`。
    let gateway_needs_helper = codex_plus_core::gateway::needs_helper();
    let claude_local_needs_helper = settings
        .as_ref()
        .is_some_and(|settings| settings.claude_desktop_local.enabled);
    if !settings_need_proxy
        && !claude_voice_needs_helper
        && !gateway_needs_helper
        && !claude_local_needs_helper
        && !codex_plus_core::relay_config::live_config_uses_managed_protocol_proxy_in_home(&home)
    {
        codex_plus_core::resident_helper::cancel_pending_handover();
        return None;
    }
    let port = codex_plus_core::protocol_proxy::protocol_proxy_port();
    if let Some(settings) = &settings {
        codex_plus_core::launcher::set_http_body_limit_bytes(
            settings.helper_max_request_body_bytes(),
        );
    }
    match codex_plus_core::resident_helper::ensure_resident_helper_with_handover(port) {
        Ok(()) => {
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "manager.resident_helper.ready",
                serde_json::json!({ "port": port }),
            );
            Some(port)
        }
        Err(error) => {
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "manager.resident_helper.failed",
                serde_json::json!({ "port": port, "message": error.to_string() }),
            );
            None
        }
    }
}

fn prepare_fixed_helper_port_for_restart(settings: Option<&BackendSettings>) -> anyhow::Result<()> {
    let loaded;
    let settings = match settings {
        Some(settings) => settings,
        None => match SettingsStore::default().load() {
            Ok(value) => {
                loaded = value;
                &loaded
            }
            // 读不到设置时仍交给 launcher 自己等。这里失败不应把一次普通重启拦死。
            Err(_) => return Ok(()),
        },
    };
    if codex_plus_core::launcher::required_fixed_helper_port(settings).is_none() {
        return Ok(());
    }
    // 与 launcher 启动时同一套迁移：端口落在 Windows 保留区间（10013）时先换端口，
    // 否则下面会对着永远绑不上的旧端口等满超时，重启必然失败（#1163）。
    let port = codex_plus_core::protocol_proxy::ensure_protocol_proxy_port_available();
    // 常驻 helper 占着该端口是预期状态（它归管理器所有），不是「旧 launcher
    // 还没释放」，不能按忙等处理，否则重启会白等到超时。
    if codex_plus_core::resident_helper::resident_helper_port() == Some(port) {
        return Ok(());
    }
    codex_plus_core::launcher::wait_for_fixed_helper_port(
        port,
        codex_plus_core::launcher::protocol_proxy_bind_retry_timeout_ms(),
        codex_plus_core::launcher::helper_bind_retry_interval_ms(),
        probe_loopback_port,
        |interval_ms| std::thread::sleep(std::time::Duration::from_millis(interval_ms)),
    )
}

fn probe_loopback_port(port: u16) -> std::io::Result<()> {
    let _listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
    Ok(())
}

fn spawn_after_provider_guard_release(
    guard: codex_plus_data::ProviderSyncLifecycleGuard,
    request: &LaunchRequest,
    spawn: impl FnOnce(&LaunchRequest) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    guard
        .release()
        .map_err(|error| anyhow::anyhow!("释放历史同步锁失败，未启动新实例：{error}"))?;
    spawn(request)
}

fn restart_codex_plus_after_stop<F>(
    request: &LaunchRequest,
    home: &Path,
    settings: Option<&BackendSettings>,
    spawn: F,
) -> anyhow::Result<Vec<String>>
where
    F: FnOnce(&LaunchRequest) -> anyhow::Result<()>,
{
    let mut warnings = Vec::new();
    let applied = if let Some(settings) = settings {
        let applied = sync_active_relay_to_home(settings, home)?;
        if let Some(warning) =
            codex_plus_core::aggregate_catalog::subagent_conflict_warning(home, settings)
        {
            warnings.push(warning);
        }
        Some(applied)
    } else {
        None
    };

    let mut migration = None;
    let started = (|| {
        if applied.is_some() {
            migration = Some(codex_plus_core::codex_sqlite::ThreadModelMigrationGuard::begin(home)?);
        }
        spawn(request)
    })();
    if let Err(error) = started {
        let error = match migration.map(|guard| guard.rollback()) {
            Some(Err(restore)) => anyhow::anyhow!("{error}；恢复会话模型失败：{restore}"),
            _ => error,
        };
        if let Some(applied) = applied
            && let Err(restore_error) = applied.rollback_live()
        {
            anyhow::bail!("启动 Codex 失败：{error}；回滚 live 配置也失败：{restore_error}");
        }
        return Err(error);
    }
    if let Some(guard) = migration
        && let Err(error) = guard.commit()
    {
        warnings.push(format!("清理已执行的会话模型迁移记录失败：{error}"));
    }
    Ok(warnings)
}

/// 按完整文件写入供应商，并遵守「切换时保留」（`relayPreserveNonproviderSettings`）。
///
/// 切换供应商、网关重写走 core 的 `relay_switch`，早已读这个开关；但重启同步、手动「应用」
/// 这几条管理器自己的写入路径以前直接调不带保留的版本，开关打开也照样用快照覆盖 live
/// 里改过的 MCP 等设置（#3115）。这里统一成同一条规则；开关关闭时与原来完全一致。
fn apply_relay_profile_honoring_preservation(
    home: &Path,
    relay: &RelayProfile,
    settings: &BackendSettings,
) -> anyhow::Result<codex_plus_core::relay_config::RelayApplyResult> {
    codex_plus_core::relay_config::apply_relay_profile_with_preservation_and_settings(
        home,
        relay,
        &relay_combined_common_config(settings),
        codex_plus_core::protocol_proxy::protocol_proxy_port(),
        settings.relay_preserve_nonprovider_settings,
        Some(settings),
    )?
    .ensure_configured_for(relay.relay_mode)
}

fn sync_active_relay_to_home(
    settings: &BackendSettings,
    home: &Path,
) -> anyhow::Result<codex_plus_core::relay_config::RelayApplyResult> {
    if !settings.relay_profiles_enabled {
        anyhow::bail!("供应商配置总开关已关闭，未同步 live 配置");
    }
    let relay = settings.active_relay_profile();
    if relay.relay_mode == codex_plus_core::settings::RelayMode::Aggregate {
        if settings.active_aggregate_relay_profile().is_none() {
            anyhow::bail!("当前聚合供应商配置不完整");
        }
        let aggregate = settings
            .active_aggregate_relay_profile()
            .ok_or_else(|| anyhow::anyhow!("当前聚合供应商配置不完整"))?;
        if aggregate.model_aggregation_enabled {
            return apply_relay_profile_honoring_preservation(home, &relay, settings);
        }
        return codex_plus_core::relay_config::apply_relay_config_to_home_with_session_provider(
            home,
            &codex_plus_core::protocol_proxy::local_responses_proxy_base_url(
                codex_plus_core::protocol_proxy::protocol_proxy_port(),
            ),
            "codex-plus-aggregate",
            codex_plus_core::settings::RelayProtocol::Responses,
            codex_plus_core::protocol_proxy::protocol_proxy_port(),
            aggregate.session_provider,
        );
    }
    // 旧官方档也可能只保存了账号引用或模型设置，统一由 core 解析后应用。
    if codex_plus_core::official_login::is_official_login_profile(&relay)
        || relay_has_complete_files(&relay)
        || (relay.relay_mode == RelayMode::PureApi && !relay.config_contents.trim().is_empty())
    {
        return apply_relay_profile_honoring_preservation(home, &relay, settings);
    }

    let mut base_url = relay.base_url.trim().to_string();
    let mut protocol = relay.protocol;
    if relay.has_model_routes() {
        base_url = codex_plus_core::protocol_proxy::local_responses_proxy_base_url(
            codex_plus_core::protocol_proxy::protocol_proxy_port(),
        );
        protocol = codex_plus_core::settings::RelayProtocol::Responses;
    }
    if relay.relay_mode == codex_plus_core::settings::RelayMode::PureApi {
        return codex_plus_core::relay_config::apply_pure_api_config_to_home_with_session_provider(
            home,
            &base_url,
            &relay.api_key,
            protocol,
            codex_plus_core::protocol_proxy::protocol_proxy_port(),
            codex_plus_core::relay_config::relay_session_provider_from_config(
                &relay.config_contents,
            ),
        )?
        .ensure_configured_for(relay.relay_mode);
    }

    let auth = codex_plus_core::relay_config::chatgpt_auth_status_from_home(home);
    if !auth.authenticated {
        anyhow::bail!("未检测到 ChatGPT 登录状态，已停止同步 live 配置");
    }
    codex_plus_core::relay_config::apply_relay_config_to_home_with_session_provider(
        home,
        &base_url,
        &relay.api_key,
        protocol,
        codex_plus_core::protocol_proxy::protocol_proxy_port(),
        codex_plus_core::relay_config::relay_session_provider_from_config(&relay.config_contents),
    )
}

fn normalize_launch_request(mut request: LaunchRequest) -> LaunchRequest {
    // launcher 收到显式 --app-path 时不会回退自动探测（避免静默启动错误目录），
    // 所以这里先把明显无效的路径摘掉，让它走探测而不是永久失败（#1972）。
    let requested_app_path = request.app_path.trim().to_string();
    if !requested_app_path.is_empty()
        && codex_plus_core::app_paths::normalize_codex_app_path(Path::new(&requested_app_path))
            .is_none()
    {
        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
            "manager.launch_app_path_rejected",
            json!({ "app_path": requested_app_path }),
        );
        request.app_path = String::new();
    }
    request
}

fn spawn_codex_plus_launch(request: LaunchRequest, accepted_message: &str) -> CommandResult<Value> {
    spawn_codex_plus_launch_with(request, accepted_message, start_embedded_launcher)
}

fn spawn_codex_plus_launch_with(
    request: LaunchRequest,
    accepted_message: &str,
    start: impl FnOnce(&LaunchRequest) -> anyhow::Result<()>,
) -> CommandResult<Value> {
    let request = normalize_launch_request(request);
    let debug_port = request.debug_port;
    let helper_port = request.helper_port;
    let launch_started_at_ms = current_timestamp_ms();
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        "manager.launch_requested",
        json!({
            "debug_port": debug_port,
            "helper_port": helper_port,
            "app_path": request.app_path.trim()
        }),
    );
    if let Err(error) = save_requested_launch_status(
        &request,
        "starting",
        "Codex++ launcher is starting",
        launch_started_at_ms,
    ) {
        return failed(
            &format!("记录启动状态失败，未执行启动：{error}"),
            json!({
                "debugPort": debug_port,
                "helperPort": helper_port
            }),
        );
    }
    match start(&request) {
        Ok(()) => {
            let (debug_port, helper_port, started_at_ms) =
                accepted_launch_identity(&request, launch_started_at_ms);
            CommandResult {
                status: "accepted".to_string(),
                message: accepted_message.to_string(),
                payload: json!({
                    "debugPort": debug_port,
                    "helperPort": helper_port,
                    "launchStartedAtMs": started_at_ms
                }),
            }
        }
        Err(error) => {
            let message = format!("启动 Codex 失败：{error}");
            let _ =
                save_requested_launch_status(&request, "failed", &message, launch_started_at_ms);
            failed(
                &message,
                json!({
                    "debugPort": debug_port,
                    "helperPort": helper_port,
                    "launchStartedAtMs": launch_started_at_ms
                }),
            )
        }
    }
}

fn accepted_launch_identity(request: &LaunchRequest, requested_at: u64) -> (u16, u16, u64) {
    let latest = StatusStore::default().load_latest().ok().flatten();
    launch_identity_from_status(request, requested_at, latest.as_ref())
}

fn launch_identity_from_status(
    request: &LaunchRequest,
    requested_at: u64,
    latest: Option<&LaunchStatus>,
) -> (u16, u16, u64) {
    // 重复启动会激活当前 session，其身份不能被新请求覆盖；端口也可能已自动换位。
    if let Some(latest) =
        latest.filter(|status| matches!(status.status.as_str(), "running" | "running_degraded"))
    {
        (
            latest.debug_port.unwrap_or(request.debug_port),
            latest.helper_port.unwrap_or(request.helper_port),
            latest.started_at_ms,
        )
    } else {
        (request.debug_port, request.helper_port, requested_at)
    }
}

fn save_requested_launch_status(
    request: &LaunchRequest,
    status: &str,
    message: &str,
    started_at_ms: u64,
) -> anyhow::Result<()> {
    StatusStore::default().save_latest(&requested_launch_status(
        request,
        status,
        message,
        started_at_ms,
    ))
}

fn requested_launch_status(
    request: &LaunchRequest,
    status: &str,
    message: &str,
    started_at_ms: u64,
) -> LaunchStatus {
    LaunchStatus {
        status: status.to_string(),
        message: message.to_string(),
        started_at_ms,
        debug_port: Some(request.debug_port),
        helper_port: Some(request.helper_port),
        codex_app: (!request.app_path.trim().is_empty())
            .then(|| request.app_path.trim().to_string()),
        aumid: None,
        phase: None,
        progress: None,
    }
}

/// 停止阶段的状态：带 `phase`/`progress`，让界面在阻塞的十几秒里有明确中间态
/// （issue #2403：此前只有 `starting`，看不出是在处理还是卡死）。
fn requested_launch_status_with_phase(
    request: &LaunchRequest,
    status: &str,
    message: &str,
    started_at_ms: u64,
    phase: &str,
    progress: u8,
) -> LaunchStatus {
    LaunchStatus {
        phase: Some(phase.to_string()),
        progress: Some(progress.min(100)),
        ..requested_launch_status(request, status, message, started_at_ms)
    }
}

fn current_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn start_embedded_launcher(request: &LaunchRequest) -> anyhow::Result<()> {
    start_embedded_launcher_with(request, false)
}

/// 「重启 Codex」专用：允许 launcher 结束挡住本次启动的 Windows 商店版主 Codex
/// （已在运行却没带调试端口，issue #2764）。普通启动只提示用户自行退出。
fn start_embedded_launcher_for_restart(request: &LaunchRequest) -> anyhow::Result<()> {
    start_embedded_launcher_with(request, true)
}

fn start_embedded_launcher_with(
    request: &LaunchRequest,
    replace_blocking_main_instance: bool,
) -> anyhow::Result<()> {
    anyhow::ensure!(!crate::app_is_exiting(), "Codex++ 正在退出，未启动 Codex");
    // 先让常驻 helper 占住协议代理端口：启动链路会识别并复用，Codex 会话退出
    // 时就不再关闭它，从而实现「Codex++ 在跑，本地代理就一直可用」。
    sync_resident_helper();
    codex_plus_launcher::start(codex_plus_launcher::LaunchOptions {
        app_dir: (!request.app_path.trim().is_empty())
            .then(|| PathBuf::from(request.app_path.trim())),
        debug_port: request.debug_port,
        helper_port: request.helper_port,
        status_store: StatusStore::default(),
        replace_blocking_main_instance,
        ..Default::default()
    })
}

/// 重新打开管理界面时恢复已有 Codex 的 Helper、代理和注入，不启动官方应用。
pub fn resume_existing_codex_background(app: tauri::AppHandle, start_if_missing: bool) {
    tauri::async_runtime::spawn_blocking(move || {
        if crate::app_is_exiting() {
            return;
        }
        let settings = SettingsStore::default().load().unwrap_or_default();
        let latest = StatusStore::default().load_latest().unwrap_or(None);
        let options = codex_plus_launcher::LaunchOptions {
            app_dir: codex_plus_core::app_paths::resolve_codex_app_dir_with_saved(
                latest
                    .as_ref()
                    .and_then(|status| status.codex_app.as_deref())
                    .map(Path::new),
                Some(settings.codex_app_path.as_str()),
            ),
            debug_port: latest
                .as_ref()
                .and_then(|status| status.debug_port)
                .unwrap_or_else(default_debug_port),
            helper_port: latest
                .as_ref()
                .and_then(|status| status.helper_port)
                .unwrap_or_else(default_helper_port),
            status_store: StatusStore::default(),
            ..Default::default()
        };
        // 自动启动时，网关恢复、供应商配置同步和 launcher 必须保持顺序，
        // 先完成所有可能改写 live 配置的工作，再让 app-server 第一次读取它。
        let resume = if start_if_missing {
            with_relay_switch_lock(|| {
                gateway_commands::start_from_saved_state_without_lock();
                // 必须先于 resume：resume 会走 launch_and_inject，如果它先 bind 了 helper，
                // Codex 退出时就把端口带走了；这里先托管常驻实例，会话会复用同一监听。
                sync_resident_helper();
                if settings.relay_profiles_enabled {
                    if let Err(error) = sync_active_relay_to_home(
                        &settings,
                        &codex_plus_core::relay_config::default_codex_home_dir(),
                    ) {
                        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                            "manager.autostart_config_sync_failed",
                            json!({ "message": format!("{error:#}") }),
                        );
                        return Err(error);
                    }
                }
                let resumed = codex_plus_launcher::resume_if_running(options.clone())?;
                if !resumed {
                    if let Err(error) = codex_plus_launcher::start(options.clone()) {
                        let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                            "manager.autostart_codex_failed",
                            json!({ "message": error.to_string() }),
                        );
                        return Err(error);
                    }
                }
                Ok(resumed)
            })
        } else {
            // 非自动启动只恢复已有会话，网关启动由 setup 中的后台任务负责。
            sync_resident_helper();
            codex_plus_launcher::resume_if_running(options.clone())
        };

        match resume {
            Ok(true) => {}
            Ok(false) if start_if_missing => {
                let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                    "manager.autostart_codex_started",
                    json!({}),
                );
            }
            Ok(false) => {}
            Err(error) => {
                let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                    "manager.resume_existing_failed",
                    json!({ "message": error.to_string() }),
                );
            }
        }
        let _ = tauri::Emitter::emit(&app, "runtime-health-changed", ());
    });
}

pub fn start_weixin_connect_from_saved_settings() {
    let settings = SettingsStore::default().load().unwrap_or_default();
    if settings.weixin_connect_enabled && !settings.weixin_connect_token.trim().is_empty() {
        let _ = spawn_weixin_connect(settings);
    }
}

#[tauri::command]
pub async fn weixin_connect_qr_start(
    base_url: String,
    route_tag: String,
) -> CommandResult<WeixinQrPayload> {
    let generation = {
        // 与确认写入串行；网络请求期间释放锁，让下一次刷新立即作废旧请求。
        let _control = weixin_control().lock().await;
        let mut current = weixin_qr_state();
        current.generation = current.generation.wrapping_add(1);
        current.session = None;
        current.generation
    };
    match codex_plus_core::connect::weixin::WeixinClient::fetch_qr_code(&base_url, &route_tag).await
    {
        Ok(qr) => {
            let qr_svg =
                codex_plus_core::connect::weixin::render_qr_svg(&qr.qr_content).unwrap_or_default();
            let session = WeixinQrSession {
                base_url: if base_url.trim().is_empty() {
                    codex_plus_core::connect::DEFAULT_WEIXIN_BASE_URL.to_string()
                } else {
                    base_url.trim().trim_end_matches('/').to_string()
                },
                route_tag: route_tag.trim().to_string(),
                qr_code: qr.qr_code,
                qr_content: qr.qr_content.clone(),
                qr_svg: qr_svg.clone(),
            };
            let mut current = weixin_qr_state();
            if current.generation != generation {
                return superseded_weixin_qr();
            }
            current.session = Some(session);
            ok(
                "微信登录二维码已生成。",
                WeixinQrPayload {
                    qr_generation: generation,
                    qr_status: "wait".to_string(),
                    qr_content: qr.qr_content,
                    qr_svg,
                    account_id: String::new(),
                    linked_user_id: String::new(),
                    has_token: false,
                },
            )
        }
        Err(error) => failed(
            &format!("生成微信登录二维码失败：{error}"),
            empty_weixin_qr_payload("failed"),
        ),
    }
}

fn save_weixin_qr_settings(
    store: &SettingsStore,
    settings: &mut BackendSettings,
    session: &WeixinQrSession,
    status: &codex_plus_core::connect::weixin::WeixinQrStatus,
) -> anyhow::Result<()> {
    // 通用设置补丁不接收绑定人 ID。用版本校验将扫码身份与凭据一次写入。
    let account = status.ilink_bot_id.trim();
    let owner = status.ilink_user_id.trim();
    if !owner.is_empty() || settings.weixin_connect_account_id != account {
        settings.weixin_connect_linked_user_id = owner.to_owned();
    }
    if settings.weixin_connect_allow_from.trim().is_empty() && !owner.is_empty() {
        settings.weixin_connect_allow_from = owner.to_owned();
    }
    settings.weixin_connect_enabled = true;
    settings.weixin_connect_token = status.bot_token.trim().to_owned();
    settings.weixin_connect_account_id = account.to_owned();
    settings.weixin_connect_base_url = if status.baseurl.trim().is_empty() {
        session.base_url.clone()
    } else {
        status.baseurl.trim().trim_end_matches('/').to_owned()
    };
    settings.weixin_connect_route_tag.clone_from(&session.route_tag);
    settings.settings_revision = store.save_versioned(settings)?;
    Ok(())
}

#[tauri::command]
pub async fn weixin_connect_qr_status(qr_generation: Option<u64>) -> CommandResult<WeixinQrPayload> {
    let (generation, session) = {
        let current = weixin_qr_state();
        if qr_generation.is_some_and(|expected| expected != current.generation) {
            return superseded_weixin_qr();
        }
        (current.generation, current.session.clone())
    };
    let Some(session) = session else {
        return failed(
            "当前没有待确认的微信二维码。",
            empty_weixin_qr_payload("missing"),
        );
    };

    let result = codex_plus_core::connect::weixin::WeixinClient::poll_qr_status(
        &session.base_url,
        &session.route_tag,
        &session.qr_code,
    )
    .await;
    let _control = weixin_control().lock().await;
    {
        let mut current = weixin_qr_state();
        if current.generation != generation || current.session.is_none() {
            return superseded_weixin_qr();
        }
        if !result.as_ref().is_ok_and(|status| matches!(status.status.as_str(), "" | "wait" | "scaned")) {
            current.session = None;
        }
    }
    let qr_status = match result {
        Ok(status) => status,
        Err(error) => {
            return failed(
                &format!("查询微信扫码状态失败：{error}"),
                WeixinQrPayload {
                    qr_generation: generation,
                    qr_status: "failed".to_string(),
                    qr_content: session.qr_content,
                    qr_svg: session.qr_svg,
                    account_id: String::new(),
                    linked_user_id: String::new(),
                    has_token: false,
                },
            );
        }
    };

    if qr_status.status == "confirmed" {
        if qr_status.bot_token.trim().is_empty() || qr_status.ilink_bot_id.trim().is_empty() {
            return failed(
                "微信已确认登录，但网关未返回完整凭据。",
                WeixinQrPayload {
                    qr_generation: generation,
                    qr_status: "failed".to_string(),
                    qr_content: session.qr_content,
                    qr_svg: session.qr_svg,
                    account_id: String::new(),
                    linked_user_id: String::new(),
                    has_token: false,
                },
            );
        }
        let store = SettingsStore::default();
        let mut settings = match store.load() {
            Ok(settings) => settings,
            Err(error) => {
                return failed(
                    &format!("微信登录成功，但读取连接设置失败：{error}"),
                    empty_weixin_qr_payload("failed"),
                );
            }
        };
        if let Err(error) = save_weixin_qr_settings(&store, &mut settings, &session, &qr_status) {
            return failed(
                &format!("微信登录成功，但保存连接凭据失败：{error}"),
                WeixinQrPayload {
                    qr_generation: generation,
                    qr_status: "failed".to_string(),
                    qr_content: session.qr_content,
                    qr_svg: session.qr_svg,
                    account_id: qr_status.ilink_bot_id,
                    linked_user_id: qr_status.ilink_user_id,
                    has_token: false,
                },
            );
        }
        let payload = WeixinQrPayload {
            qr_generation: generation,
            qr_status: "confirmed".to_string(),
            qr_content: String::new(),
            qr_svg: String::new(),
            account_id: qr_status.ilink_bot_id,
            linked_user_id: qr_status.ilink_user_id,
            has_token: true,
        };
        let previous = match weixin_runtime().lock() {
            Ok(runtime) => runtime.as_ref().map(|runtime| {
                runtime.stop.store(true, Ordering::SeqCst);
                runtime.outbound.set(false, "", "");
                runtime.finished.clone()
            }),
            Err(_) => {
                return failed("微信登录成功，但连接运行锁已损坏。", payload);
            },
        };
        if let Some(mut finished) = previous {
            while !*finished.borrow_and_update() {
                if let Err(error) = finished.changed().await {
                    return failed(
                        &format!("微信登录成功，但旧连接退出异常：{error}"),
                        payload,
                    );
                }
            }
        }
        return match spawn_weixin_connect(settings) {
            Ok(_) => ok("微信扫码登录成功，正在启动连接。", payload),
            Err(error) => failed(
                &format!("微信登录成功，但启动连接失败：{error}"),
                payload,
            ),
        };
    }

    if !matches!(qr_status.status.as_str(), "" | "wait" | "scaned" | "expired") {
        return failed(
            "获取或检查登录状态失败，请刷新二维码重试。",
            empty_weixin_qr_payload("failed"),
        );
    }
    ok(
        "微信扫码状态已更新。",
        WeixinQrPayload {
            qr_generation: generation,
            qr_status: qr_status.status,
            qr_content: session.qr_content,
            qr_svg: session.qr_svg,
            account_id: String::new(),
            linked_user_id: String::new(),
            has_token: false,
        },
    )
}

#[tauri::command]
pub async fn weixin_connect_catalog() -> Value {
    codex_plus_core::model_catalog::read_codex_model_catalog().await
}

pub async fn weixin_connect_projects(
    codex_path: Option<String>,
    work_dir: Option<String>,
) -> Result<Value, String> {
    weixin_connect_projects_impl(codex_path, work_dir).await
}

#[tauri::command(rename = "weixin_connect_projects")]
pub async fn weixin_connect_projects_command(
    window: tauri::WebviewWindow,
    codex_path: Option<String>,
    work_dir: Option<String>,
) -> Result<Value, String> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return Err("请从管理器主窗口操作。".to_string());
    }
    weixin_connect_projects(codex_path, work_dir).await
}

pub(crate) async fn weixin_connect_projects_impl(
    codex_path: Option<String>,
    work_dir: Option<String>,
) -> Result<Value, String> {
    let settings = SettingsStore::default()
        .load()
        .map_err(|error| format!("读取微信连接设置失败：{error}"))?;
    let executable = codex_path.unwrap_or(settings.weixin_connect_codex_path);
    let work_dir = work_dir.unwrap_or(settings.weixin_connect_work_dir);
    let work_dir = if work_dir.trim().is_empty() {
        std::env::current_dir().map_err(|error| format!("无法读取当前工作目录：{error}"))?
    } else {
        PathBuf::from(work_dir.trim())
    };
    codex_plus_core::connect::projects::list_projects(executable.trim().to_string(), work_dir)
        .await
        .map_err(|error| format!("读取微信连接项目失败：{error:#}"))
}

// 界面会轮询 / 聚焦时读：不占主线程。
#[tauri::command(async)]
pub fn weixin_connect_status() -> CommandResult<codex_plus_core::connect::WeixinConnectStatus> {
    let status = weixin_status()
        .lock()
        .map(|status| status.clone())
        .unwrap_or_default();
    ok("微信连接状态已读取。", status)
}

#[tauri::command]
pub fn weixin_connect_reset_session(peer_id: String, account_id: String) -> Result<(), String> {
    let settings = SettingsStore::default()
        .load()
        .map_err(|error| error.to_string())?;
    if settings.weixin_connect_account_id.trim() != account_id.trim() {
        return Err("账号设置尚未保存，请保存后重试".to_string());
    }
    let peer = peer_id.trim();
    if peer.is_empty() {
        return Err("请填写需要重置的微信联系人 ID".to_string());
    }
    codex_plus_core::connect::controls::SessionOptionsStore::for_peer(
        &settings.weixin_connect_account_id,
        peer,
    )
    .request_reset()
    .map_err(|error| format!("保存重置请求失败：{error}"))
}

#[tauri::command]
pub async fn weixin_connect_start() -> CommandResult<codex_plus_core::connect::WeixinConnectStatus> {
    let _control = weixin_control().lock().await;
    let store = SettingsStore::default();
    let mut settings = store.load().unwrap_or_default();
    if settings.weixin_connect_token.trim().is_empty() {
        return failed("请先扫码登录微信。", current_weixin_status());
    }
    settings.weixin_connect_enabled = true;
    if let Err(error) = store.save(&settings) {
        return failed(
            &format!("保存微信连接设置失败：{error}"),
            current_weixin_status(),
        );
    }
    match spawn_weixin_connect(settings) {
        Ok(status) => ok("微信连接正在启动。", status),
        Err(error) => failed(
            &format!("启动微信连接失败：{error}"),
            current_weixin_status(),
        ),
    }
}

#[tauri::command]
pub async fn weixin_connect_stop() -> CommandResult<codex_plus_core::connect::WeixinConnectStatus> {
    let _control = weixin_control().lock().await;
    let stopping = weixin_runtime()
        .lock()
        .ok()
        .and_then(|runtime| {
            runtime.as_ref().map(|runtime| {
                runtime.stop.store(true, Ordering::SeqCst);
                runtime.outbound.set(false, "", "");
                true
            })
        })
        .unwrap_or(false);
    if let Ok(mut status) = weixin_status().lock() {
        if stopping {
            status.state = "stopping".to_string();
            status.message = "正在停止微信连接。".to_string();
        } else {
            status.state = "stopped".to_string();
            status.message = "微信连接已停止。".to_string();
        }
    }
    if let Err(error) = SettingsStore::default().update(json!({"weixinConnectEnabled": false})) {
        let message = format!("已请求停止微信连接，但保存设置失败，下次启动时可能自动连接：{error}");
        let mut status = current_weixin_status();
        status.message = message.clone();
        return failed(&message, status);
    }
    ok(
        if stopping {
            "正在停止微信连接。"
        } else {
            "微信连接已停止。"
        },
        current_weixin_status(),
    )
}

/// 进程退出时仅通知微信连接后台线程停止，不改动持久化的 `weixinConnectEnabled` 偏好。
pub fn stop_weixin_connect_for_exit() {
    if let Ok(runtime) = weixin_runtime().lock()
        && let Some(runtime) = runtime.as_ref()
    {
        runtime.stop.store(true, Ordering::SeqCst);
        runtime.outbound.set(false, "", "");
    }
}

#[tauri::command]
pub fn query_builtin_model_metadata(slug: String) -> CommandResult<Value> {
    match codex_plus_core::model_suffix::builtin_model_metadata(slug.as_str()) {
        Some(metadata) => ok(
            "内置元数据已匹配。",
            json!({
                "matched": true,
                "source": metadata.source,
                "entry": metadata.entry,
            }),
        ),
        None => {
            // 回退值与生成链保持一致：优先同家族模板，否则取 bundled 静态资产首条。
            let (fallback_slug, fallback_window) =
                codex_plus_core::model_suffix::fallback_template_info_for(slug.as_str())
                    .unwrap_or_else(|| ("gpt-5.5".to_string(), 272_000));
            ok(
                "未命中内置元数据，生成时回退官方模板。",
                json!({
                    "matched": false,
                    "fallback": {
                        "slug": fallback_slug,
                        "context_window": fallback_window,
                    },
                }),
            )
        }
    }
}

#[tauri::command]
pub fn builtin_model_metadata_index() -> CommandResult<Value> {
    let index = codex_plus_core::model_suffix::builtin_model_metadata_index();
    let count = index.len();
    ok(
        "内置元数据索引已读取。",
        json!({ "entries": index, "count": count }),
    )
}

#[tauri::command]
pub fn find_desktop_codex_cli() -> CommandResult<Value> {
    // Windows 标准路径：桌面版在用户目录维护、可直接运行的 CLI。
    // Store 包目录（WindowsApps）内的资源受系统保护，第三方进程无法执行（#2028），
    // 因此这里不再返回包内路径，避免把必然失败的路径写进设置。
    #[cfg(windows)]
    {
        return match codex_plus_core::app_paths::find_desktop_managed_codex_cli() {
            Some(path) => ok(
                "已填入桌面版内置 Codex CLI。",
                json!({ "path": path.to_string_lossy() }),
            ),
            None => failed(
                "未找到可运行的桌面版内置 Codex CLI。请先通过 Codex++ 启动一次 Codex 桌面版后重试，\
                 或将「Codex CLI 路径」留空自动查找。",
                json!({ "path": null }),
            ),
        };
    }
    #[cfg(not(windows))]
    {
        let settings = match SettingsStore::default().load() {
            Ok(settings) => settings,
            Err(error) => {
                return failed(
                    &format!("读取 Codex 应用设置失败：{error}"),
                    json!({ "path": null }),
                );
            }
        };
        let Some(app_dir) = codex_plus_core::app_paths::resolve_codex_app_dir_with_saved(
            None,
            Some(settings.codex_app_path.as_str()),
        ) else {
            return failed("未找到 Codex Desktop 应用。", json!({ "path": null }));
        };
        // 包内 CLI 可能存在于受系统保护的目录而无法执行（#2028 同类问题），
        // 因此先验证能真正启动，失败时回退到用户目录中的独立 CLI。
        let bundled = codex_plus_core::app_paths::find_bundled_codex_cli(&app_dir);
        let standalone = codex_plus_core::app_paths::find_standalone_codex_cli();
        let Some(path) = [bundled, standalone]
            .into_iter()
            .flatten()
            .find(|candidate| codex_cli_can_start(candidate))
        else {
            return failed(
                "已找到 Codex Desktop，但没有可用的 Codex CLI；请安装或指定用户目录中的 Codex CLI。",
                json!({ "path": null }),
            );
        };
        ok(
            "已填入桌面版内置 Codex CLI。",
            json!({ "path": path.to_string_lossy() }),
        )
    }
}

#[cfg(not(windows))]
fn codex_cli_can_start(path: &std::path::Path) -> bool {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let mut command = Command::new(path);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn spawn_weixin_connect(
    settings: BackendSettings,
) -> anyhow::Result<codex_plus_core::connect::WeixinConnectStatus> {
    let config = codex_plus_core::connect::WeixinConnectConfig {
        base_url: settings.weixin_connect_base_url,
        token: settings.weixin_connect_token,
        account_id: settings.weixin_connect_account_id,
        allow_from: settings.weixin_connect_allow_from,
        allow_outbound_attachments: settings.weixin_connect_allow_outbound_attachments,
        outbound_scope: settings.weixin_connect_outbound_scope,
        route_tag: settings.weixin_connect_route_tag,
        work_dir: settings.weixin_connect_work_dir,
        model: settings.weixin_connect_model,
        reasoning_effort: settings.weixin_connect_reasoning_effort,
        project_id: settings.weixin_connect_project_id,
        sandbox: settings.weixin_connect_sandbox,
        codex_path: settings.weixin_connect_codex_path,
        linked_user_id: settings.weixin_connect_linked_user_id,
        default_mode: settings.weixin_connect_default_mode,
        push_to_weixin: settings.weixin_connect_push_to_weixin,
    }
    .normalized();
    if config.token.is_empty() {
        anyhow::bail!("微信连接 token 为空");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let mut runtime = weixin_runtime()
        .lock()
        .map_err(|_| anyhow::anyhow!("微信连接运行锁已损坏"))?;
    if runtime.is_some() {
        anyhow::bail!("微信连接已在运行或正在停止");
    }
    let codex_path = codex_plus_core::connect::WeixinCodexPath::new(&config.codex_path);
    let outbound = SettingsStore::default().weixin_outbound_policy(&config, Arc::clone(&stop))?;
    let (finished_tx, finished_rx) = tokio::sync::watch::channel(false);
    *runtime = Some(WeixinRuntime {
        stop: Arc::clone(&stop),
        codex_path: codex_path.clone(),
        outbound: outbound.clone(),
        finished: finished_rx,
    });
    drop(runtime);
    let status = weixin_status();
    if let Ok(mut current) = status.lock() {
        if !current.account_id.is_empty() && current.account_id != config.account_id {
            current.processed_messages = 0;
            current.failed_messages = 0;
            current.recent_failures.clear();
        }
        current.state = "starting".to_string();
        current.message = "正在启动微信连接...".to_string();
        current.account_id = config.account_id.clone();
        current.has_token = true;
    }
    let task_status = Arc::clone(&status);
    let task_stop = Arc::clone(&stop);
    tauri::async_runtime::spawn(async move {
        if let Err(error) = codex_plus_core::connect::run_weixin_connect_with_outbound(
            config,
            stop,
            Arc::clone(&task_status),
            codex_path,
            outbound,
        )
        .await
            && let Ok(mut current) = task_status.lock()
        {
            current.state = "error".to_string();
            current.message = format!("微信连接已停止：{error}");
        }
        if let Ok(mut runtime) = weixin_runtime().lock()
            && runtime
                .as_ref()
                .map(|runtime| Arc::ptr_eq(&runtime.stop, &task_stop))
                .unwrap_or(false)
        {
            *runtime = None;
        }
        finished_tx.send_replace(true);
    });
    Ok(current_weixin_status())
}

fn weixin_qr_state() -> std::sync::MutexGuard<'static, WeixinQrState> {
    static STATE: OnceLock<Mutex<WeixinQrState>> = OnceLock::new();
    STATE.get_or_init(Default::default).lock().unwrap_or_else(|error| error.into_inner())
}

fn superseded_weixin_qr() -> CommandResult<WeixinQrPayload> {
    failed(
        "微信登录二维码已更新，请使用当前二维码。",
        empty_weixin_qr_payload("missing"),
    )
}

fn weixin_runtime() -> &'static Mutex<Option<WeixinRuntime>> {
    static RUNTIME: OnceLock<Mutex<Option<WeixinRuntime>>> = OnceLock::new();
    RUNTIME.get_or_init(|| Mutex::new(None))
}

fn weixin_control() -> &'static tokio::sync::Mutex<()> {
    static CONTROL: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    CONTROL.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn weixin_status() -> codex_plus_core::connect::SharedWeixinConnectStatus {
    static STATUS: OnceLock<codex_plus_core::connect::SharedWeixinConnectStatus> = OnceLock::new();
    Arc::clone(STATUS.get_or_init(|| Arc::new(Mutex::new(Default::default()))))
}

fn current_weixin_status() -> codex_plus_core::connect::WeixinConnectStatus {
    weixin_status()
        .lock()
        .map(|status| status.clone())
        .unwrap_or_default()
}

fn empty_weixin_qr_payload(status: &str) -> WeixinQrPayload {
    WeixinQrPayload {
        qr_generation: 0,
        qr_status: status.to_string(),
        qr_content: String::new(),
        qr_svg: String::new(),
        account_id: String::new(),
        linked_user_id: String::new(),
        has_token: false,
    }
}

#[derive(serde::Serialize)]
pub struct NativeBrowserDiagnostics {
    compatibility: codex_plus_core::native_browser::BrowserStatus,
    connection: codex_plus_core::native_browser_connection::ConnectionStatus,
}

#[tauri::command]
pub async fn native_browser_status() -> NativeBrowserDiagnostics {
    let compatibility =
        tauri::async_runtime::spawn_blocking(codex_plus_core::native_browser::read_status)
            .await
            .unwrap_or_else(|_| codex_plus_core::native_browser::BrowserStatus {
                state: "unavailable".into(),
                detail: String::new(),
            });
    let connection = codex_plus_core::native_browser_connection::check_connection().await;
    NativeBrowserDiagnostics {
        compatibility,
        connection,
    }
}

// 界面会轮询 / 聚焦时读：不占主线程。
#[tauri::command(async)]
pub fn load_settings(window: tauri::WebviewWindow) -> CommandResult<SettingsPayload> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed("请从管理器主窗口操作。", fallback_settings_payload());
    }
    load_settings_impl()
}

pub fn load_settings_impl() -> CommandResult<SettingsPayload> {
    let Ok(_guard) = relay_switch_mutex().lock() else {
        return failed(
            "供应商切换锁已损坏，请重启管理器后再试。",
            fallback_settings_payload(),
        );
    };
    let store = SettingsStore::default();
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    if let Err(error) =
        codex_plus_core::aggregate_catalog::recover_pending_catalog_refresh(&store, &home)
    {
        return failed(
            &format!("模型目录存在待恢复操作：{error}"),
            fallback_settings_payload(),
        );
    }
    match codex_plus_core::provider_import::initialize_local_config_provider(&store, &home) {
        Ok(_) => {
            let settings = match store.load() {
                Ok(settings) => settings,
                Err(error) => {
                    return failed(
                        &format!("重新读取设置失败：{error}"),
                        fallback_settings_payload(),
                    );
                }
            };
            if let Err(error) =
                codex_plus_core::relay_config::migrate_managed_model_catalog_pointer_in_home(
                    &home, &settings,
                )
            {
                log_manager_event(
                    "manager.model_catalog_migration_failed",
                    json!({ "message": format!("{error:#}") }),
                );
            }
            ok(
                "设置已加载。",
                SettingsPayload {
                    revision: settings.settings_revision.clone(),
                    settings,
                    settings_path: codex_plus_core::paths::default_settings_path()
                        .to_string_lossy()
                        .to_string(),
                    user_scripts: user_script_inventory(),
                },
            )
        }
        Err(error) => failed(
            &format!("读取本机默认供应商失败：{error}"),
            fallback_settings_payload(),
        ),
    }
}

/// 托盘面板只读脱敏后的供应商摘要，不暴露完整设置或用户脚本清单。
#[tauri::command]
pub fn load_tray_settings() -> CommandResult<TraySettingsPayload> {
    match SettingsStore::default().load() {
        Ok(settings) => ok(
            "托盘设置已加载。",
            TraySettingsPayload {
                relay_profiles_enabled: settings.relay_profiles_enabled,
                active_relay_id: settings.active_relay_id,
                relay_profiles: settings
                    .relay_profiles
                    .iter()
                    .map(|profile| TrayRelayProfile {
                        id: profile.id.clone(),
                        name: profile.name.clone(),
                        model: codex_plus_core::relay_config::relay_profile_model(profile),
                        base_url: profile.base_url.trim().to_string(),
                        protocol: profile.protocol,
                        relay_mode: profile.relay_mode,
                    })
                    .collect(),
            },
        ),
        Err(error) => failed(
            &format!("读取托盘设置失败：{error}"),
            TraySettingsPayload {
                relay_profiles_enabled: false,
                active_relay_id: String::new(),
                relay_profiles: Vec::new(),
            },
        ),
    }
}

#[tauri::command]
pub fn save_imported_settings(
    window: tauri::WebviewWindow,
    settings: BackendSettings,
    expected_revision: String,
) -> CommandResult<SettingsPayload> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed("请从管理器主窗口操作。", fallback_settings_payload());
    }
    save_imported_settings_impl(settings, expected_revision)
}

fn save_imported_settings_impl(
    settings: BackendSettings,
    expected_revision: String,
) -> CommandResult<SettingsPayload> {
    save_settings_inner(settings, Some(expected_revision), true)
}

pub fn save_settings(
    settings: BackendSettings,
    expected_revision: Option<String>,
    validate_app_path: Option<bool>,
) -> CommandResult<SettingsPayload> {
    save_settings_impl(settings, expected_revision, validate_app_path)
}

#[tauri::command(rename = "save_settings")]
pub fn save_settings_command(
    window: tauri::WebviewWindow,
    settings: BackendSettings,
    expected_revision: Option<String>,
    validate_app_path: Option<bool>,
) -> CommandResult<SettingsPayload> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed("请从管理器主窗口操作。", fallback_settings_payload());
    }
    save_settings(settings, expected_revision, validate_app_path)
}

pub(crate) fn save_settings_impl(
    settings: BackendSettings,
    expected_revision: Option<String>,
    validate_app_path: Option<bool>,
) -> CommandResult<SettingsPayload> {
    // 已保存路径临时离线时仍可修改其他设置；明确选择路径时即使与旧值相同也要检查。
    if validate_app_path == Some(true)
        && !settings.codex_app_path.trim().is_empty()
        && normalized_codex_app_path_for_save(&settings.codex_app_path).is_empty()
    {
        return failed("无效的 Codex 应用路径，请选择已安装的 Codex 应用。", fallback_settings_payload());
    }
    save_settings_inner(settings, expected_revision, false)
}

fn save_settings_inner(
    mut settings: BackendSettings,
    expected_revision: Option<String>,
    importing: bool,
) -> CommandResult<SettingsPayload> {
    if let Some(revision) = expected_revision {
        settings.settings_revision = revision;
    }
    let requested_app_path = settings.codex_app_path.trim().to_owned();
    let mut settings = normalize_settings_before_save(settings);
    // 保存诊断：供应商模型列表被改小/改大时能直接看出「提交上来的到底是什么」。
    // 用户反馈过「删掉一行保存后又变回三行」，只有把每次保存的行数记下来才能区分
    // 「界面没提交改动」和「提交了又被别处覆盖」。
    log_manager_event(
        "manager.save_settings",
        json!({
            "activeRelayId": settings.active_relay_id,
            "relayProfiles": settings.relay_profiles.iter().map(|profile| json!({
                "id": profile.id,
                "modelCount": profile.model_list.lines().filter(|line| !line.trim().is_empty()).count(),
                "models": profile.model_list.lines().filter(|line| !line.trim().is_empty()).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        }),
    );
    let Ok(_guard) = relay_switch_mutex().lock() else {
        return failed(
            "供应商切换锁已损坏，请重启管理器后再试。",
            SettingsPayload {
                revision: settings.settings_revision.clone(),
                settings,
                settings_path: codex_plus_core::paths::default_settings_path()
                    .to_string_lossy()
                    .to_string(),
                user_scripts: user_script_inventory(),
            },
        );
    };
    let store = SettingsStore::default();
    let previous = match store.load() {
        Ok(previous) => previous,
        Err(error) => {
            return failed(
                &format!("读取已保存设置失败：{error}"),
                SettingsPayload {
                    revision: settings.settings_revision.clone(),
                    settings,
                    settings_path: codex_plus_core::paths::default_settings_path()
                        .to_string_lossy()
                        .to_string(),
                    user_scripts: user_script_inventory(),
                },
            );
        }
    };
    if !requested_app_path.is_empty() && settings.codex_app_path.is_empty() {
        if requested_app_path != previous.codex_app_path && !importing {
            return failed("无效的 Codex 应用路径，请选择已安装的 Codex 应用。", fallback_settings_payload());
        }
        // 升级后路径暂时失效或跨机器导入时，保留本机选择。只有显式清空才移除。
        settings.codex_app_path.clone_from(&previous.codex_app_path);
    }
    // 原生登录仅由独立选择命令更新，普通偏好表单不能覆盖刚发布的身份。
    settings.native_auth_selection = previous.native_auth_selection.clone();
    settings.chatgpt_compat_restore = previous.chatgpt_compat_restore;
    // 导入草稿使用预览时的版本，最终由 SettingsStore 在写锁内校验。
    if importing {
        settings.session_retention_policies = previous.session_retention_policies.clone();
    } else {
        settings.session_source_rules = previous.session_source_rules.clone();
    }
    if let Err(error) = codex_plus_core::connect::outbound::validate_settings_change(&previous, &settings) {
        return failed(
            &error.to_string(),
            SettingsPayload {
                revision: settings.settings_revision.clone(),
                settings,
                settings_path: codex_plus_core::paths::default_settings_path()
                    .to_string_lossy()
                    .to_string(),
                user_scripts: user_script_inventory(),
            },
        );
    }
    match codex_plus_core::aggregate_catalog::save_with_active_catalog_refresh(
        &store,
        &codex_plus_core::relay_config::default_codex_home_dir(),
        &settings,
    ) {
        Ok(_) => {
            // 能共享的 Codex 直连供应商改了：共享供应商里引用它们的连接资料读取时就是现值，
            // 开着的 Agent 配置里写着的模型列表在后台重写一遍。
            let shared = |settings: &BackendSettings| {
                settings
                    .relay_profiles
                    .iter()
                    .filter(|relay| codex_plus_core::gateway::codex_link::linkable(relay))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            if shared(&previous) != shared(&settings) {
                crate::gateway_commands::refresh_after_codex_profiles_changed();
            }
            codex_plus_launcher::sync_usage_history_capture();
            if let Ok(runtime) = weixin_runtime().lock()
                && let Some(runtime) = runtime.as_ref()
            {
                runtime.codex_path.set(&settings.weixin_connect_codex_path);
                runtime.codex_path.set_defaults(codex_plus_core::connect::SessionDefaults {
                    model: settings.weixin_connect_model.clone(),
                    reasoning_effort: settings.weixin_connect_reasoning_effort.clone(),
                    project_id: settings.weixin_connect_project_id.clone(),
                    work_dir: settings.weixin_connect_work_dir.clone(),
                    sandbox: settings.weixin_connect_sandbox.clone(),
                    default_mode: settings.weixin_connect_default_mode.clone(),
                    push_to_weixin: settings.weixin_connect_push_to_weixin,
                });
            }
            // 自动接管是常驻行为，保存后立刻生效，不必重启管理器。
            crate::auto_takeover::apply_enabled(settings.codex_app_auto_takeover);
            crate::claude_auto_takeover::apply_enabled(settings.claude_app_auto_takeover);
            // 请求体上限是运行期策略：保存后立刻让正在运行的本地代理按新上限收请求，
            // 不必重启 Codex++/Codex。等待下一次 helper 启动的路径也会读到同一设置。
            codex_plus_core::launcher::set_http_body_limit_bytes(
                settings.helper_max_request_body_bytes(),
            );
            settings_payload("设置已保存。", "设置保存后重新读取失败")
        }
        Err(error) => failed(
            &format!("保存设置失败：{error:#}"),
            fallback_settings_payload(),
        ),
    }
}

#[tauri::command]
pub async fn refresh_dream_skin_market() -> CommandResult<DreamSkinMarketPayload> {
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    match codex_plus_core::dream_skin_market::load_market(&state_dir).await {
        Ok(load) => {
            let message = if load.cached {
                "已加载主题市场缓存。"
            } else {
                "主题市场已刷新。"
            };
            ok(message, dream_skin_market_payload(load))
        }
        Err(error) => failed(
            &format!("主题市场加载失败：{error}"),
            empty_dream_skin_market_payload(),
        ),
    }
}

#[tauri::command]
pub async fn refresh_dream_skin_community() -> CommandResult<DreamSkinCommunityPayload> {
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    match codex_plus_core::dream_skin_community::load_community_catalog(&state_dir).await {
        Ok(catalog) => ok("DreamSkin 社区已刷新。", catalog),
        Err(error) => failed(
            &format!("DreamSkin 社区加载失败：{error}"),
            empty_dream_skin_community_payload(),
        ),
    }
}

#[tauri::command]
pub async fn install_dream_skin_community_theme(
    id: String,
) -> CommandResult<DreamSkinCommunityPayload> {
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    let installed =
        match codex_plus_core::dream_skin_community::install_community_theme(&state_dir, id.trim())
            .await
        {
            Ok(installed) => installed,
            Err(error) => {
                return failed(
                    &format!("安装 DreamSkin 社区主题失败：{error}"),
                    codex_plus_core::dream_skin_community::load_community_catalog(&state_dir)
                        .await
                        .unwrap_or_else(|_| empty_dream_skin_community_payload()),
                );
            }
        };
    match codex_plus_core::dream_skin_community::load_community_catalog(&state_dir).await {
        Ok(mut catalog) => {
            catalog.installed_theme_id = installed.id;
            ok("主题已安装到“我的主题”。", catalog)
        }
        Err(_) => {
            let mut catalog = empty_dream_skin_community_payload();
            catalog.installed_theme_id = installed.id;
            ok("主题已安装到“我的主题”。", catalog)
        }
    }
}

// 界面会轮询 / 聚焦时读：不占主线程。
#[tauri::command(async)]
pub fn load_pending_dream_skin_community() -> CommandResult<PendingDreamSkinCommunityPayload> {
    match codex_plus_core::dream_skin_community::load_pending_community_link() {
        Ok(version_id) => ok(
            "待处理的一键换肤链接已读取。",
            PendingDreamSkinCommunityPayload {
                version_id: version_id.unwrap_or_default(),
            },
        ),
        Err(error) => failed(
            &format!("读取一键换肤链接失败：{error}"),
            PendingDreamSkinCommunityPayload {
                version_id: String::new(),
            },
        ),
    }
}

#[tauri::command]
pub async fn confirm_pending_dream_skin_community() -> CommandResult<DreamSkinCommunityPayload> {
    let version_id = match codex_plus_core::dream_skin_community::load_pending_community_link() {
        Ok(Some(version_id)) => version_id,
        Ok(None) => {
            return failed(
                "没有待处理的一键换肤链接。",
                empty_dream_skin_community_payload(),
            );
        }
        Err(error) => {
            return failed(
                &format!("读取一键换肤链接失败：{error}"),
                empty_dream_skin_community_payload(),
            );
        }
    };
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    let installed = match codex_plus_core::dream_skin_community::install_community_theme(
        &state_dir,
        &version_id,
    )
    .await
    {
        Ok(installed) => installed,
        Err(error) => {
            return failed(
                &format!("安装 DreamSkin 社区主题失败：{error}"),
                codex_plus_core::dream_skin_community::load_community_catalog(&state_dir)
                    .await
                    .unwrap_or_else(|_| empty_dream_skin_community_payload()),
            );
        }
    };
    if let Err(error) = codex_plus_core::dream_skin_community::clear_pending_community_link() {
        return failed(
            &format!("主题已安装，但清理一键换肤记录失败：{error}"),
            codex_plus_core::dream_skin_community::load_community_catalog(&state_dir)
                .await
                .unwrap_or_else(|_| empty_dream_skin_community_payload()),
        );
    }
    let mut catalog = codex_plus_core::dream_skin_community::load_community_catalog(&state_dir)
        .await
        .unwrap_or_else(|_| empty_dream_skin_community_payload());
    catalog.installed_theme_id = installed.id;
    ok("主题已安装，正在应用。", catalog)
}

#[tauri::command]
pub fn dismiss_pending_dream_skin_community() -> CommandResult<PendingDreamSkinCommunityPayload> {
    match codex_plus_core::dream_skin_community::clear_pending_community_link() {
        Ok(()) => ok(
            "已取消一键换肤。",
            PendingDreamSkinCommunityPayload {
                version_id: String::new(),
            },
        ),
        Err(error) => failed(
            &format!("取消一键换肤失败：{error}"),
            PendingDreamSkinCommunityPayload {
                version_id: String::new(),
            },
        ),
    }
}

#[tauri::command]
pub fn import_dream_skin_theme_package(
    path: String,
) -> CommandResult<codex_plus_core::dream_skin_library::DreamSkinThemeLibrary> {
    let settings = SettingsStore::default().load().unwrap_or_default();
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    match codex_plus_core::dream_skin_community::import_theme_package(
        &state_dir,
        Path::new(path.trim()),
    ) {
        Ok(_) => match current_dream_skin_library(&settings) {
            Ok(library) => ok("DreamSkin 主题包已导入。", library),
            Err(error) => failed(
                &format!("主题包已导入，但刷新主题库失败：{error}"),
                empty_dream_skin_library(&settings),
            ),
        },
        Err(error) => failed(
            &format!("导入 DreamSkin 主题包失败：{error}"),
            current_dream_skin_library(&settings)
                .unwrap_or_else(|_| empty_dream_skin_library(&settings)),
        ),
    }
}

#[tauri::command]
pub async fn install_dream_skin_market_theme(id: String) -> CommandResult<DreamSkinMarketPayload> {
    let id = id.trim();
    if id.is_empty() {
        return failed("主题 ID 不能为空。", empty_dream_skin_market_payload());
    }
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    let load = match codex_plus_core::dream_skin_market::load_market(&state_dir).await {
        Ok(load) => load,
        Err(error) => {
            return failed(
                &format!("主题市场加载失败：{error}"),
                empty_dream_skin_market_payload(),
            );
        }
    };
    let Some(theme) = load.manifest.themes.iter().find(|theme| theme.id == id) else {
        return failed(
            "主题市场清单中未找到该主题。",
            dream_skin_market_payload(load),
        );
    };
    if let Err(error) =
        codex_plus_core::dream_skin_market::install_market_theme(&state_dir, theme).await
    {
        return failed(
            &format!("安装市场主题失败：{error}"),
            dream_skin_market_payload(load),
        );
    }
    let manifest =
        codex_plus_core::dream_skin_market::enrich_market_manifest(&state_dir, load.manifest);
    ok(
        "主题已安装到“我的主题”。",
        DreamSkinMarketPayload {
            schema_version: manifest.schema_version,
            updated_at: manifest.updated_at,
            repository_url: codex_plus_core::dream_skin_market::DEFAULT_MARKET_REPOSITORY_URL
                .to_string(),
            cached: load.cached,
            warning: load.warning.unwrap_or_default(),
            themes: manifest.themes,
        },
    )
}

#[tauri::command]
pub fn create_dream_skin_theme(
    path: String,
) -> CommandResult<codex_plus_core::dream_skin_library::DreamSkinThemeDraft> {
    let source = PathBuf::from(path.trim());
    match codex_plus_core::dream_skin_library::create_dream_skin_theme_from_image(
        &source,
        &codex_plus_core::paths::default_app_state_dir(),
    ) {
        Ok(draft) => ok("Dream Skin 主题已创建。", draft),
        Err(error) => failed(
            &format!("创建 Dream Skin 主题失败：{error}"),
            builtin_dream_skin_draft(),
        ),
    }
}

#[tauri::command]
pub fn save_dream_skin_theme(
    draft: codex_plus_core::dream_skin_library::DreamSkinThemeDraft,
) -> CommandResult<codex_plus_core::dream_skin_library::DreamSkinThemeLibrary> {
    let store = SettingsStore::default();
    let settings = store.load().unwrap_or_default();
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    match codex_plus_core::dream_skin_library::save_dream_skin_theme_with_settings(
        &state_dir,
        &store,
        &draft,
        draft.builtin,
    ) {
        Ok(outcome) => ok("Dream Skin 主题已保存。", outcome.library),
        Err(error) => failed(
            &format!("保存 Dream Skin 主题失败：{error}"),
            current_dream_skin_library(&settings)
                .unwrap_or_else(|_| empty_dream_skin_library(&settings)),
        ),
    }
}

#[tauri::command]
pub fn rename_dream_skin_theme(
    id: String,
    name: String,
) -> CommandResult<codex_plus_core::dream_skin_library::DreamSkinThemeLibrary> {
    let store = SettingsStore::default();
    let settings = store.load().unwrap_or_default();
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    match codex_plus_core::dream_skin_library::rename_dream_skin_theme_with_settings(
        &state_dir,
        &store,
        id.trim(),
        name.trim(),
    ) {
        Ok(outcome) => ok("Dream Skin 主题已重命名。", outcome.library),
        Err(error) => failed(
            &format!("重命名 Dream Skin 主题失败：{error}"),
            current_dream_skin_library(&settings)
                .unwrap_or_else(|_| empty_dream_skin_library(&settings)),
        ),
    }
}

#[tauri::command]
pub fn delete_dream_skin_theme(
    id: String,
) -> CommandResult<codex_plus_core::dream_skin_library::DreamSkinThemeLibrary> {
    let store = SettingsStore::default();
    let settings = store.load().unwrap_or_default();
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    match codex_plus_core::dream_skin_library::delete_dream_skin_theme_with_settings(
        &state_dir,
        &store,
        id.trim(),
    ) {
        Ok(library) => ok("Dream Skin 主题已删除。", library),
        Err(error) => failed(
            &format!("删除 Dream Skin 主题失败：{error}"),
            current_dream_skin_library(&settings)
                .unwrap_or_else(|_| empty_dream_skin_library(&settings)),
        ),
    }
}

pub fn restore_builtin_dream_skin_theme(
) -> CommandResult<codex_plus_core::dream_skin_library::DreamSkinThemeLibrary> {
    let store = SettingsStore::default();
    let settings = store.load().unwrap_or_default();
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    match codex_plus_core::dream_skin_library::restore_builtin_dream_skin_theme(&state_dir, &store)
    {
        Ok(library) => ok("内置主题已恢复。", library),
        Err(error) => failed(
            &format!("恢复内置主题失败：{error}"),
            current_dream_skin_library(&settings)
                .unwrap_or_else(|_| empty_dream_skin_library(&settings)),
        ),
    }
}

#[tauri::command]
pub async fn activate_dream_skin_theme(
    request: DreamSkinThemeActivationRequest,
) -> CommandResult<DreamSkinThemeActivationPayload> {
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    let store = SettingsStore::default();
    let previous = match store.load() {
        Ok(settings) => settings,
        Err(error) => {
            return failed(
                &format!("读取 Dream Skin 设置失败：{error}"),
                failed_dream_skin_activation_payload(&BackendSettings::default(), request.debug_port)
                    .await,
            );
        }
    };
    let previous_runtime_signature =
        codex_plus_core::assets::dream_skin_runtime_content_signature(&previous);
    let settings = match codex_plus_core::dream_skin_library::activate_dream_skin_theme_with_settings(
        &state_dir,
        &store,
        &previous,
        &request.draft,
    ) {
        Ok(settings) => settings,
        Err(error) => {
            return failed(
                &format!("保存 Dream Skin 活动主题失败：{error:#}"),
                failed_dream_skin_activation_payload(&previous, request.debug_port).await,
            );
        }
    };

    let should_apply = settings.enhancements_enabled
        && settings.codex_app_dream_skin_enabled
        && !settings.codex_app_dream_skin_paused;
    let theme_changed = previous_runtime_signature
        != codex_plus_core::assets::dream_skin_runtime_content_signature(&settings);
    let (runtime, saved_for_next_launch, message) = if should_apply {
        match codex_plus_core::dream_skin::sync_default_dream_skin_base_theme(
            true,
            &settings.codex_app_dream_skin_theme_config,
        ) {
            Err(error) => (
                codex_plus_core::dream_skin_runtime::dream_skin_status(request.debug_port).await,
                true,
                format!("主题已保存，下次启动生效；同步基础主题失败：{error}"),
            ),
            Ok(_) if theme_changed => (
                codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus::pending_restart(
                    true, false,
                ),
                true,
                "主题已保存；为避免不同主题样式残留，需要重启 Codex 后完整切换。".to_string(),
            ),
            Ok(base_theme_changed) => {
                let live = codex_plus_core::dream_skin_runtime::apply_dream_skin_live(
                    request.debug_port,
                    request.helper_port,
                )
                .await
                .map_err(|error| error.to_string());
                let fallback_status = if !base_theme_changed && live.is_err() {
                    codex_plus_core::dream_skin_runtime::dream_skin_status(request.debug_port).await
                } else {
                    codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus::not_running(
                        true, false,
                    )
                };
                activate_dream_skin_same_theme_outcome(base_theme_changed, live, fallback_status)
            }
        }
    } else {
        (
            codex_plus_core::dream_skin_runtime::dream_skin_status(request.debug_port).await,
            true,
            "主题已保存，下次启用或启动 Codex 时生效。".to_string(),
        )
    };
    let library = current_dream_skin_library(&settings)
        .unwrap_or_else(|_| empty_dream_skin_library(&settings));
    ok(
        &message,
        DreamSkinThemeActivationPayload {
            library,
            runtime,
            saved_for_next_launch,
        },
    )
}

#[tauri::command]
pub async fn dream_skin_status(
    request: DreamSkinRuntimeRequest,
) -> CommandResult<codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus> {
    ok(
        "Dream Skin 状态已刷新。",
        codex_plus_core::dream_skin_runtime::dream_skin_status(request.debug_port).await,
    )
}

fn activate_dream_skin_same_theme_outcome(
    base_theme_changed: bool,
    live: Result<codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus, String>,
    fallback_status: codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus,
) -> (codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus, bool, String) {
    if base_theme_changed {
        let message = if live.is_ok() {
            "主题已应用；基础主题配置已更新，重启 Codex 后完整生效。".to_string()
        } else {
            "主题已保存，基础主题配置已更新，重启 Codex 后生效。".to_string()
        };
        return (
            codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus::pending_restart(
                true, false,
            ),
            true,
            message,
        );
    }
    match live {
        Ok(runtime) => (runtime, false, "Dream Skin 主题已应用。".to_string()),
        Err(error) => (
            fallback_status,
            true,
            format!("主题已保存，下次启动生效；实时应用失败：{error}"),
        ),
    }
}

fn restore_dream_skin_outcome(
    base_theme_changed: bool,
    codex_running: bool,
    live: Result<(), String>,
) -> (codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus, String) {
    match live {
        Ok(()) if !base_theme_changed => (
            codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus::restored(),
            "已恢复 Codex 原始外观。".to_string(),
        ),
        Ok(()) => (
            codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus::pending_restart(
                false, false,
            ),
            "外观配置已恢复，重启 Codex 后完整生效。".to_string(),
        ),
        Err(_) if !codex_running => (
            codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus::not_running(false, false),
            "已恢复 Codex 原始外观，下次启动 Codex 生效。".to_string(),
        ),
        Err(error) => (
            codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus::pending_restart(
                false, false,
            ),
            format!("外观配置已恢复，重启 Codex 后完整生效；当前无法清理实时皮肤：{error}"),
        ),
    }
}

#[tauri::command]
pub async fn restore_dream_skin(
    request: DreamSkinRuntimeRequest,
) -> CommandResult<codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus> {
    let store = SettingsStore::default();
    let base_theme_changed = match codex_plus_core::dream_skin::disable_dream_skin(&store, false) {
        Ok(changed) => changed,
        Err(error) => {
            return failed(
                &format!("恢复 Codex 原始外观失败：{error:#}"),
                codex_plus_core::dream_skin_runtime::dream_skin_status(request.debug_port).await,
            );
        }
    };
    let live = codex_plus_core::dream_skin_runtime::pause_dream_skin_live(request.debug_port)
        .await
        .map_err(|error| error.to_string());
    let codex_running = live.is_ok()
        || !codex_plus_core::watcher::find_session_index_cleanup_blocking_processes().is_empty();
    let (status, message) = restore_dream_skin_outcome(base_theme_changed, codex_running, live);
    ok(&message, status)
}

fn dream_skin_market_payload(
    load: codex_plus_core::dream_skin_market::DreamSkinMarketLoad,
) -> DreamSkinMarketPayload {
    DreamSkinMarketPayload {
        schema_version: load.manifest.schema_version,
        updated_at: load.manifest.updated_at,
        repository_url: codex_plus_core::dream_skin_market::DEFAULT_MARKET_REPOSITORY_URL
            .to_string(),
        cached: load.cached,
        warning: load.warning.unwrap_or_default(),
        themes: load.manifest.themes,
    }
}

fn empty_dream_skin_market_payload() -> DreamSkinMarketPayload {
    DreamSkinMarketPayload {
        schema_version: 1,
        updated_at: String::new(),
        repository_url: codex_plus_core::dream_skin_market::DEFAULT_MARKET_REPOSITORY_URL
            .to_string(),
        cached: false,
        warning: String::new(),
        themes: Vec::new(),
    }
}

fn empty_dream_skin_community_payload() -> DreamSkinCommunityPayload {
    DreamSkinCommunityPayload {
        items: Vec::new(),
        total: 0,
        fetched_at: String::new(),
        cached: false,
        warning: String::new(),
        installed_theme_id: String::new(),
    }
}

fn default_dream_skin_helper_port() -> u16 {
    codex_plus_core::protocol_proxy::protocol_proxy_port()
}

fn current_dream_skin_library(
    settings: &BackendSettings,
) -> anyhow::Result<codex_plus_core::dream_skin_library::DreamSkinThemeLibrary> {
    codex_plus_core::dream_skin_library::list_dream_skin_themes(
        &codex_plus_core::paths::default_app_state_dir(),
        settings,
    )
}

fn builtin_dream_skin_draft() -> codex_plus_core::dream_skin_library::DreamSkinThemeDraft {
    codex_plus_core::dream_skin_library::DreamSkinThemeDraft {
        config: codex_plus_core::settings::DreamSkinThemeConfig::default(),
        image_path: String::new(),
        builtin: true,
    }
}

fn empty_dream_skin_library(
    settings: &BackendSettings,
) -> codex_plus_core::dream_skin_library::DreamSkinThemeLibrary {
    codex_plus_core::dream_skin_library::DreamSkinThemeLibrary {
        themes: Vec::new(),
        active_draft: codex_plus_core::dream_skin_library::DreamSkinThemeDraft {
            config: settings.codex_app_dream_skin_theme_config.clone(),
            image_path: settings.codex_app_dream_skin_image_path.clone(),
            builtin: false,
        },
        builtin_hidden: settings.codex_app_dream_skin_builtin_hidden,
    }
}

async fn failed_dream_skin_activation_payload(
    settings: &BackendSettings,
    debug_port: u16,
) -> DreamSkinThemeActivationPayload {
    DreamSkinThemeActivationPayload {
        library: current_dream_skin_library(settings)
            .unwrap_or_else(|_| empty_dream_skin_library(settings)),
        runtime: codex_plus_core::dream_skin_runtime::dream_skin_status(debug_port).await,
        saved_for_next_launch: false,
    }
}

#[tauri::command(async)]
pub fn load_ccs_providers() -> CommandResult<CcsProvidersPayload> {
    let settings = match SettingsStore::default().load() {
        Ok(settings) => settings,
        Err(error) => return failed(&format!("读取设置失败：{error}"), CcsProvidersPayload::default()),
    };
    let preview = match codex_plus_core::ccs_import::preview_codex_providers(&settings.ccs_db_path) {
        Ok(preview) => preview,
        Err(error) => return failed(
            &format!("读取 cc-switch 供应商配置失败：{error}"),
            CcsProvidersPayload {
                configured_db_path: settings.ccs_db_path,
                ..Default::default()
            },
        ),
    };
    let source = preview.source;
    let imported = codex_plus_core::ccs_import::imported_source_ids(&settings, &source);
    let providers: Vec<_> = source.providers.into_iter().map(|row| CcsProviderEntry {
        source_id: row.source_id,
        name: row.name,
        base_url: row.base_url,
        protocol: row.protocol,
        has_key: !row.api_key.trim().is_empty(),
    }).collect();
    ok(
        &format!("已读取 cc-switch Codex 供应商配置：{} 个。", providers.len()),
        CcsProvidersPayload {
            imported,
            db_path: source.db_path.to_string_lossy().to_string(),
            configured_db_path: source.configured_db_path,
            fallback_reason: source.fallback_reason,
            preview_revision: preview.revision,
            skipped: preview.skipped,
            providers,
        },
    )
}

/// `only` 是导入对话框里勾选的条目（`sourceId`）；不传就是全部（旧行为）。
#[tauri::command(async)]
pub fn import_ccs_providers(
    bindings: Option<std::collections::BTreeMap<String, String>>,
    only: Option<Vec<String>>,
    preview_revision: String,
) -> CommandResult<SettingsPayload> {
    let store = SettingsStore::default();
    let mut settings = match store.load() {
        Ok(settings) => settings,
        Err(error) => {
            return failed(
                &format!("读取设置失败：{error}"),
                fallback_settings_payload(),
            );
        }
    };
    let source = match codex_plus_core::ccs_import::preview_codex_providers(&settings.ccs_db_path)
        .and_then(|preview| preview.select(&preview_revision, only.as_deref()))
    {
        Ok(source) => source,
        Err(error) => return failed(
            &format!("读取 cc-switch 供应商配置失败：{error}"),
            fallback_settings_payload(),
        ),
    };
    let (imported, linked) = match codex_plus_core::ccs_import::import_providers_with_origins(
        &mut settings,
        &source,
        &bindings.unwrap_or_default(),
    ) {
        Ok(counts) => counts,
        Err(error) => {
            return failed(
                &format!("导入 cc-switch 失败：{error}"),
                fallback_settings_payload(),
            );
        }
    };
    if imported == 0 && linked == 0 {
        return settings_payload("供应商均已导入，保留已有配置。", "设置读取失败");
    }
    match store.save(&settings) {
        Ok(()) => settings_payload(
            &format!("已导入 {imported} 个供应商，关联 {linked} 个已有供应商；已有配置未覆盖。"),
            "导入后读取设置失败",
        ),
        Err(error) => failed(
            &format!("保存 cc-switch 供应商失败：{error}"),
            fallback_settings_payload(),
        ),
    }
}

/// 「从第三方导入」的 Magpie 一栏：列出它的供应商（不含 Key），标出已经导入过的。只读 Magpie 的文件。
#[tauri::command(async)]
pub fn load_magpie_providers() -> CommandResult<MagpieProvidersPayload> {
    let path = codex_plus_core::magpie_import::default_providers_path();
    let settings = SettingsStore::default().load().unwrap_or_default();
    let imported = codex_plus_core::magpie_import::imported_ids(&settings, &path);
    let gateway = codex_plus_core::magpie_import::gateway_provider().map(|gateway| MagpieGatewayEntry {
        imported: imported.contains(&gateway.id),
        source_id: gateway.id,
        base_url: gateway.base_url,
    });
    let payload = |providers| MagpieProvidersPayload {
        path: path.to_string_lossy().to_string(),
        found: path.is_file(),
        providers,
        gateway: gateway.clone(),
    };
    match codex_plus_core::magpie_import::list_providers_at(&path) {
        Ok(providers) => {
            let entries: Vec<MagpieProviderEntry> = providers
                .into_iter()
                .map(|provider| MagpieProviderEntry {
                    imported: imported.contains(&provider.id),
                    source_id: provider.id,
                    name: provider.name,
                    base_url: provider.base_url,
                    protocol: provider.protocol,
                    disabled: provider.disabled,
                    has_key: !provider.api_key.is_empty(),
                })
                .collect();
            ok(
                &format!("已读取 Magpie 的供应商：{} 个。", entries.len()),
                payload(entries),
            )
        }
        Err(error) => failed(&format!("读取 Magpie 的供应商失败：{error:#}"), payload(Vec::new())),
    }
}

/// 把勾选的 Magpie 条目导入成直连供应商：各家供应商是复制，`@gateway` 是把 Magpie 本身当作一个上游。
/// 已导入过的跳过，已有配置不覆盖。
#[tauri::command]
pub fn import_magpie_providers(ids: Vec<String>) -> CommandResult<SettingsPayload> {
    let store = SettingsStore::default();
    let mut settings = match store.load() {
        Ok(settings) => settings,
        Err(error) => {
            return failed(
                &format!("读取设置失败：{error}"),
                fallback_settings_payload(),
            );
        }
    };
    let path = codex_plus_core::magpie_import::default_providers_path();
    let (imported, skipped) =
        match codex_plus_core::magpie_import::import_into_settings(&mut settings, &path, &ids) {
            Ok(counts) => counts,
            Err(error) => {
                return failed(
                    &format!("导入 Magpie 失败：{error:#}"),
                    fallback_settings_payload(),
                );
            }
        };
    if imported == 0 {
        return settings_payload("勾选的供应商都已导入，保留已有配置。", "设置读取失败");
    }
    match store.save(&settings) {
        Ok(()) => settings_payload(
            &if skipped > 0 {
                format!("已从 Magpie 导入 {imported} 个供应商，{skipped} 个之前导入过；已有配置未覆盖。")
            } else {
                format!("已从 Magpie 导入 {imported} 个供应商。")
            },
            "导入后读取设置失败",
        ),
        Err(error) => failed(
            &format!("保存 Magpie 供应商失败：{error}"),
            fallback_settings_payload(),
        ),
    }
}

// 界面会轮询 / 聚焦时读：不占主线程。
#[tauri::command(async)]
pub fn load_pending_provider_import() -> CommandResult<PendingProviderImportPayload> {
    match codex_plus_core::provider_import::load_pending_provider_import_with_fingerprint() {
        Ok(pending) => ok(
            "待确认供应商导入已读取。",
            PendingProviderImportPayload::from_pending(pending),
        ),
        Err(error) => failed(
            &format!("读取待确认供应商导入失败：{error}"),
            PendingProviderImportPayload::empty(),
        ),
    }
}

/// `fingerprint` 是弹窗展示时拿到的指纹；pending 期间被新链接覆盖时拒绝写入，让用户重新确认。
/// 导入目标与导入内容取自同一次读取。
#[tauri::command]
pub fn confirm_pending_provider_import(fingerprint: String) -> CommandResult<SettingsPayload> {
    match codex_plus_core::provider_import::confirm_pending_provider_import_matching(&fingerprint) {
        Ok(Some(confirmed)) => {
            let result = confirmed.result;
            let message = match (confirmed.to_pool, result.imported) {
                (true, true) => {
                    crate::gateway_commands::after_url_pool_import(result.profile_id.clone());
                    format!("已加入网关共享供应商：{}，正在从上游获取模型。", result.profile_name)
                }
                (true, false) => format!("共享供应商里已有相同地址和 Key 的供应商：{}。", result.profile_name),
                (false, true) => format!("已导入供应商配置：{}。", result.profile_name),
                (false, false) => format!("供应商配置已存在：{}。", result.profile_name),
            };
            settings_payload(&message, "供应商导入后重新读取设置失败")
        }
        Ok(None) => settings_payload("没有待确认的供应商导入。", "设置读取失败"),
        Err(error)
            if error
                .downcast_ref::<codex_plus_core::provider_import::PendingProviderImportChanged>()
                .is_some() =>
        {
            failed(
                &error.to_string(),
                settings_payload_value().unwrap_or_else(|(_, payload)| payload),
            )
        }
        Err(error) => failed(
            &format!("导入供应商配置失败：{error}"),
            settings_payload_value().unwrap_or_else(|(_, payload)| payload),
        ),
    }
}

/// 只取消用户看到的那一条；期间被新链接覆盖时保留新的，并返回给界面重新展示。
#[tauri::command]
pub fn dismiss_pending_provider_import(
    fingerprint: Option<String>,
) -> CommandResult<PendingProviderImportPayload> {
    match codex_plus_core::provider_import::dismiss_pending_provider_import_matching(
        fingerprint.as_deref(),
    ) {
        Ok(remaining) => ok(
            "已取消供应商导入。",
            PendingProviderImportPayload::from_pending(remaining),
        ),
        Err(error) => failed(
            &format!("取消供应商导入失败：{error}"),
            PendingProviderImportPayload::empty(),
        ),
    }
}

#[tauri::command]
pub async fn list_local_sessions(
    request: Option<ListLocalSessionsRequest>,
) -> CommandResult<LocalSessionsPayload> {
    let offset = request.as_ref().map_or(0, |request| request.offset);
    let limit = request
        .as_ref()
        .map_or(DEFAULT_LOCAL_SESSIONS_PAGE_SIZE, |request| request.limit)
        .clamp(1, MAX_LOCAL_SESSIONS_PAGE_SIZE);
    match tauri::async_runtime::spawn_blocking(move || list_local_sessions_blocking(request)).await
    {
        Ok(result) => result,
        Err(error) => failed(
            &format!("会话查询后台任务失败：{error}"),
            LocalSessionsPayload::empty(offset, limit),
        ),
    }
}

#[tauri::command]
pub async fn list_project_sessions(
    request: ListProjectSessionsRequest,
) -> CommandResult<LocalSessionsPayload> {
    match tauri::async_runtime::spawn_blocking(move || list_project_sessions_blocking(request.cwd))
        .await
    {
        Ok(result) => result,
        Err(error) => failed(
            &format!("项目会话查询后台任务失败：{error}"),
            LocalSessionsPayload::empty(0, 1),
        ),
    }
}

#[tauri::command]
pub async fn list_source_group_sessions(
    request: ListSourceGroupSessionsRequest,
) -> CommandResult<LocalSessionsPayload> {
    match tauri::async_runtime::spawn_blocking(move || {
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        list_source_group_sessions_with_store_and_home(request, &SettingsStore::default(), &home)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => failed(
            &format!("来源组会话查询后台任务失败：{error}"),
            LocalSessionsPayload::empty(0, 1),
        ),
    }
}

fn load_session_source_rules(store: &SettingsStore) -> anyhow::Result<Vec<SessionSourceRule>> {
    let rules = store.load()?.session_source_rules;
    validate_session_source_rules(&rules)?;
    Ok(rules)
}

/// 会话列表和整组查询共用一个分页器：索引按库文件指纹缓存。
fn local_session_page(
    home: &Path,
    db_paths: &[PathBuf],
    filter: &codex_plus_data::LocalSessionFilter,
    offset: usize,
    limit: usize,
    rules: &[SessionSourceRule],
) -> codex_plus_data::LocalSessionPage {
    static PAGER: std::sync::OnceLock<std::sync::Mutex<codex_plus_data::LocalSessionPager>> =
        std::sync::OnceLock::new();
    match PAGER.get_or_init(Default::default).lock() {
        Ok(mut pager) => {
            pager.list_filtered_page_with_rules(home, db_paths, filter, offset, limit, rules)
        }
        Err(_) => codex_plus_data::LocalSessionPage {
            errors: vec!["会话查询缓存不可用，请重启管理窗口。".to_string()],
            ..Default::default()
        },
    }
}

fn local_sessions_payload(
    db_paths: &[PathBuf],
    page: codex_plus_data::LocalSessionPage,
    filter: &codex_plus_data::LocalSessionFilter,
    offset: usize,
    limit: usize,
    source_rules_revision: String,
) -> LocalSessionsPayload {
    LocalSessionsPayload {
        db_path: db_paths
            .first()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default(),
        db_paths: db_paths
            .iter()
            .map(|path| path.to_string_lossy().to_string())
            .collect(),
        sessions: page.sessions,
        offset,
        limit,
        has_more: page.has_more,
        total_count: page.total_count,
        projects: page
            .projects
            .into_iter()
            .map(|(path, count)| LocalSessionProjectCount { path, count })
            .collect(),
        source_groups: page.source_groups,
        source_group_key: filter.source_group_key.clone(),
        source_rules_revision,
        query: filter.query.clone(),
        archived: filter.archived,
    }
}

fn list_project_sessions_blocking(cwd: String) -> CommandResult<LocalSessionsPayload> {
    let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
    list_project_sessions_with_store_and_home(cwd, &SettingsStore::default(), &home)
}

fn list_project_sessions_with_store_and_home(
    cwd: String,
    store: &SettingsStore,
    home: &Path,
) -> CommandResult<LocalSessionsPayload> {
    let rules = match load_session_source_rules(store) {
        Ok(rules) => rules,
        Err(error) => {
            return failed(
                &format!("读取会话来源规则失败：{error}"),
                LocalSessionsPayload::empty(0, 1),
            );
        }
    };
    let db_paths = codex_plus_core::codex_sqlite::codex_session_db_paths_from_home(home);
    let filter = codex_plus_data::LocalSessionFilter {
        cwd: Some(cwd),
        ..Default::default()
    };
    let page = local_session_page(home, &db_paths, &filter, 0, usize::MAX, &rules);
    let errors = page.errors.clone();
    let mut payload =
        local_sessions_payload(&db_paths, page, &filter, 0, 1, session_source_rules_revision(&rules));
    payload.limit = payload.sessions.len().max(1);
    if errors.is_empty() {
        ok(
            &format!("已读取项目全部 {} 个会话。", payload.total_count),
            payload,
        )
    } else {
        failed(
            &format!("读取项目会话时出现部分错误：{}", errors.join("; ")),
            payload,
        )
    }
}

fn list_local_sessions_blocking(
    request: Option<ListLocalSessionsRequest>,
) -> CommandResult<LocalSessionsPayload> {
    let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
    list_local_sessions_with_store_and_home(request, &SettingsStore::default(), &home)
}

fn list_local_sessions_with_store_and_home(
    request: Option<ListLocalSessionsRequest>,
    store: &SettingsStore,
    home: &Path,
) -> CommandResult<LocalSessionsPayload> {
    let request = request.unwrap_or(ListLocalSessionsRequest {
        offset: 0,
        limit: DEFAULT_LOCAL_SESSIONS_PAGE_SIZE,
        query: String::new(),
        cwd: None,
        archived: None,
        source_group_key: None,
    });
    let offset = request.offset;
    let limit = request.limit.clamp(1, MAX_LOCAL_SESSIONS_PAGE_SIZE);
    let filter = codex_plus_data::LocalSessionFilter {
        query: request.query.trim().to_string(),
        cwd: request.cwd.filter(|cwd| !cwd.trim().is_empty()),
        archived: request.archived,
        source_group_key: request.source_group_key.filter(|key| !key.trim().is_empty()),
    };
    if let Some(key) = &filter.source_group_key
        && validate_source_group_key(key).is_err()
    {
        return failed("无效的会话来源组键。", LocalSessionsPayload::empty(offset, limit));
    }
    let rules = match load_session_source_rules(store) {
        Ok(rules) => rules,
        Err(error) => {
            return failed(
                &format!("读取会话来源规则失败：{error}"),
                LocalSessionsPayload::empty(offset, limit),
            );
        }
    };
    let db_paths = codex_plus_core::codex_sqlite::codex_session_db_paths_from_home(home);
    let page = local_session_page(home, &db_paths, &filter, offset, limit, &rules);
    let errors = page.errors.clone();
    let payload = local_sessions_payload(
        &db_paths, page, &filter, offset, limit, session_source_rules_revision(&rules),
    );
    let page_number = (offset / limit).saturating_add(1);
    if errors.is_empty() {
        ok(
            &format!(
                "已读取第 {page_number} 页，共 {} 个本地会话。",
                payload.sessions.len()
            ),
            payload,
        )
    } else {
        failed(
            &format!("读取部分本地会话失败：{}", errors.join("; ")),
            payload,
        )
    }
}

fn list_source_group_sessions_with_store_and_home(
    request: ListSourceGroupSessionsRequest,
    store: &SettingsStore,
    home: &Path,
) -> CommandResult<LocalSessionsPayload> {
    if validate_source_group_key(&request.source_group_key).is_err() {
        return failed("无效的会话来源组键。", LocalSessionsPayload::empty(0, 1));
    }
    let rules = match load_session_source_rules(store) {
        Ok(rules) => rules,
        Err(error) => {
            return failed(
                &format!("读取会话来源规则失败：{error}"),
                LocalSessionsPayload::empty(0, 1),
            );
        }
    };
    let revision = session_source_rules_revision(&rules);
    let filter = codex_plus_data::LocalSessionFilter {
        query: request.query.trim().to_string(),
        cwd: request.cwd.filter(|cwd| !cwd.trim().is_empty()),
        archived: request.archived,
        source_group_key: Some(request.source_group_key),
    };
    if request.expected_source_rules_revision.as_ref().is_some_and(|expected| expected != &revision) {
        return failed(
            "source_rules_revision_conflict：会话来源规则已更新，请刷新列表后重试。",
            LocalSessionsPayload {
                source_rules_revision: revision,
                source_group_key: filter.source_group_key,
                query: filter.query,
                archived: filter.archived,
                ..LocalSessionsPayload::empty(0, 1)
            },
        );
    }
    let db_paths = match codex_plus_core::codex_sqlite::session_db_paths_for_selection(home) {
        Ok(paths) => paths,
        Err(error) => return failed(
            &format!("读取来源组会话时出现部分错误：{error:#}"),
            LocalSessionsPayload::empty(0, 1),
        ),
    };
    let page = local_session_page(home, &db_paths, &filter, 0, usize::MAX, &rules);
    let errors = page.errors.clone();
    let mut payload = local_sessions_payload(&db_paths, page, &filter, 0, 1, revision);
    payload.limit = payload.sessions.len().max(1);
    if errors.is_empty() {
        ok(&format!("已读取来源组全部 {} 个会话。", payload.total_count), payload)
    } else {
        failed(&format!("读取来源组会话时出现部分错误：{}", errors.join("; ")), payload)
    }
}

#[tauri::command]
pub fn save_session_source_rules(
    request: SaveSessionSourceRulesRequest,
) -> CommandResult<SaveSessionSourceRulesPayload> {
    save_session_source_rules_with_store(request, &SettingsStore::default())
}

fn save_session_source_rules_with_store(
    request: SaveSessionSourceRulesRequest,
    store: &SettingsStore,
) -> CommandResult<SaveSessionSourceRulesPayload> {
    match store.save_session_source_rules_and_sync_retention(
        request.rules,
        request.expected_revision.as_deref(),
    ) {
        Ok((saved, disabled_policy_group_keys)) => ok(
            "已保存会话来源规则。",
            SaveSessionSourceRulesPayload {
                source_rules_revision: session_source_rules_revision(&saved.session_source_rules),
                rules: saved.session_source_rules,
                settings_revision: saved.settings_revision,
                disabled_policy_group_keys,
            },
        ),
        Err(error) => failed(
            &format!("保存会话来源规则失败：{error}"),
            SaveSessionSourceRulesPayload {
                rules: Vec::new(),
                source_rules_revision: String::new(),
                settings_revision: String::new(),
                disabled_policy_group_keys: Vec::new(),
            },
        ),
    }
}

#[tauri::command]
pub fn save_session_retention_policy(
    request: SaveSessionRetentionPolicyRequest,
) -> CommandResult<SaveSessionRetentionPolicyPayload> {
    save_session_retention_policy_with_store(request, &SettingsStore::default())
}

fn save_session_retention_policy_with_store(
    request: SaveSessionRetentionPolicyRequest,
    store: &SettingsStore,
) -> CommandResult<SaveSessionRetentionPolicyPayload> {
    match store.save_session_retention_policy(request.policy, request.expected_revision.as_deref()) {
        Ok((policies, settings_revision)) => ok(
            "已保存会话保留策略。",
            SaveSessionRetentionPolicyPayload {
                policies,
                settings_revision,
            },
        ),
        Err(error) => failed(
            &format!("保存会话保留策略失败：{error:#}"),
            SaveSessionRetentionPolicyPayload::default(),
        ),
    }
}

#[tauri::command]
pub async fn get_session_retention_status() -> CommandResult<SessionRetentionStatusPayload> {
    match tauri::async_runtime::spawn_blocking(session_retention::status).await {
        Ok(payload) => retention_status_result(payload),
        Err(error) => retention_status_result(SessionRetentionStatusPayload {
            state_error: Some(error.to_string()),
            ..SessionRetentionStatusPayload::default()
        }),
    }
}

pub(super) fn retention_status_result(
    payload: SessionRetentionStatusPayload,
) -> CommandResult<SessionRetentionStatusPayload> {
    if let Some(error) = &payload.state_error {
        failed(&format!("读取会话保留状态失败：{error}"), payload)
    } else {
        ok("已读取会话保留状态。", payload)
    }
}

fn failed_retention_undo(
    operation_id: String,
    message: &str,
) -> CommandResult<SessionRetentionUndoPayload> {
    failed(
        message,
        SessionRetentionUndoPayload {
            inspection: UndoInspection {
                operation_id,
                thread_id: String::new(),
                status: UndoStatus::Unverified,
                parts: Vec::new(),
                can_undo: false,
            },
        },
    )
}

#[tauri::command]
pub async fn inspect_session_retention_undo(
    request: SessionRetentionOperationRequest,
) -> CommandResult<SessionRetentionUndoPayload> {
    run_retention_operation(request, inspect_session_retention_undo_with_store).await
}

pub(super) fn inspect_session_retention_undo_with_store(
    request: SessionRetentionOperationRequest,
    home: &Path,
    store: &RetentionStateStore,
) -> CommandResult<SessionRetentionUndoPayload> {
    match codex_plus_data::inspect_retention_undo(home, store, &request.operation_id) {
        Ok(inspection) => ok("已检查撤销记录。", SessionRetentionUndoPayload { inspection }),
        Err(error) => failed_retention_undo(
            request.operation_id,
            &format!("检查撤销记录失败：{error:#}"),
        ),
    }
}

#[tauri::command]
pub async fn undo_session_retention(
    request: SessionRetentionOperationRequest,
) -> CommandResult<SessionRetentionUndoPayload> {
    run_retention_operation(request, undo_session_retention_with_store).await
}

async fn run_retention_operation(
    request: SessionRetentionOperationRequest,
    operation: impl FnOnce(
        SessionRetentionOperationRequest,
        &Path,
        &RetentionStateStore,
    ) -> CommandResult<SessionRetentionUndoPayload>
    + Send
    + 'static,
) -> CommandResult<SessionRetentionUndoPayload> {
    let fallback = request.operation_id.clone();
    match tauri::async_runtime::spawn_blocking(move || {
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        match RetentionStateStore::for_codex_home(&home) {
            Ok(store) => operation(request, &home, &store),
            Err(error) => failed_retention_undo(
                request.operation_id,
                &format!("无法读取撤销记录：{error:#}"),
            ),
        }
    })
    .await
    {
        Ok(result) => result,
        Err(error) => failed_retention_undo(fallback, &format!("会话撤销后台任务失败：{error}")),
    }
}

pub(super) fn undo_session_retention_with_store(
    request: SessionRetentionOperationRequest,
    home: &Path,
    store: &RetentionStateStore,
) -> CommandResult<SessionRetentionUndoPayload> {
    let _mutation = match session_retention::lock_session_mutation() {
        Ok(guard) => guard,
        Err(message) => return failed_retention_undo(request.operation_id, message),
    };
    match codex_plus_data::undo_retention_record(home, store, &request.operation_id) {
        Ok(inspection) if inspection.status == UndoStatus::AlreadyRestored => {
            ok("会话已恢复。", SessionRetentionUndoPayload { inspection })
        }
        Ok(inspection) => failed(
            "未能确认会话完整恢复，请查看撤销记录。",
            SessionRetentionUndoPayload { inspection },
        ),
        Err(error) => {
            let message = format!("恢复会话失败：{error:#}");
            // A failed write can leave an operation partially restored. Read back its real status.
            match codex_plus_data::inspect_retention_undo(home, store, &request.operation_id) {
                Ok(inspection) => failed(&message, SessionRetentionUndoPayload { inspection }),
                Err(_) => failed_retention_undo(request.operation_id, &message),
            }
        }
    }
}

/// 删除一个 Codex 会话（先备份，结果里带撤销用的 token）。在后台线程执行，不卡界面。
#[tauri::command]
pub async fn delete_local_session(
    window: tauri::WebviewWindow,
    request: DeleteLocalSessionRequest,
) -> CommandResult<DeleteResult> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed_delete_result(
            "请从管理器主窗口操作。".to_string(),
            request.session_id,
            None,
        );
    }
    let session_id = request.session_id.clone();
    match tauri::async_runtime::spawn_blocking(move || delete_local_session_blocking(request)).await
    {
        Ok(result) => result,
        Err(error) => failed_delete_result(
            format!("删除会话后台任务失败：{error}"),
            session_id,
            None,
        ),
    }
}

fn failed_delete_result(
    message: String,
    session_id: String,
    undo_token: Option<String>,
) -> CommandResult<DeleteResult> {
    failed(
        &message,
        DeleteResult {
            status: codex_plus_core::models::DeleteStatus::Failed,
            session_id,
            message: message.clone(),
            undo_token,
            backup_path: None,
        },
    )
}

/// 一次删除多个 Codex 会话：逐个删除并备份，汇总成一条结果；所有备份合成一个撤销 token。
#[tauri::command]
pub async fn delete_local_sessions(
    request: DeleteLocalSessionsRequest,
) -> CommandResult<DeleteLocalSessionsPayload> {
    match tauri::async_runtime::spawn_blocking(move || delete_local_sessions_blocking(request))
        .await
    {
        Ok(result) => result,
        Err(error) => failed(
            &format!("批量删除后台任务失败：{error}"),
            DeleteLocalSessionsPayload {
                results: Vec::new(),
                succeeded: 0,
                failed: 0,
                undo_token: None,
            },
        ),
    }
}

fn delete_local_sessions_blocking(
    request: DeleteLocalSessionsRequest,
) -> CommandResult<DeleteLocalSessionsPayload> {
    let _mutation = match session_retention::lock_session_mutation() {
        Ok(guard) => guard,
        Err(message) => {
            return failed(
                message,
                DeleteLocalSessionsPayload {
                    results: Vec::new(),
                    succeeded: 0,
                    failed: 0,
                    undo_token: None,
                },
            );
        }
    };
    let mut seen = std::collections::HashSet::new();
    let mut results = Vec::new();
    let mut tokens = Vec::new();
    for session in request.sessions {
        if !seen.insert(session.session_id.trim().to_string()) {
            continue;
        }
        let title = if session.title.trim().is_empty() {
            session.session_id.clone()
        } else {
            session.title.clone()
        };
        let result = delete_local_session_under_guard(session);
        if let Some(token) = result.payload.undo_token.as_deref() {
            tokens.extend(
                serde_json::from_str::<Vec<String>>(token)
                    .unwrap_or_else(|_| vec![token.to_string()]),
            );
        }
        results.push(DeletedLocalSession {
            session_id: result.payload.session_id.clone(),
            title,
            deleted: result.status == "ok",
            message: result.message,
        });
    }
    let succeeded = results.iter().filter(|item| item.deleted).count();
    let failed_count = results.len() - succeeded;
    let undo_token = match tokens.len() {
        0 => None,
        1 => tokens.pop(),
        _ => Some(json!(tokens).to_string()),
    };
    let message = if failed_count == 0 {
        format!("已删除 {succeeded} 个会话。")
    } else {
        format!(
            "已删除 {succeeded} 个，失败 {failed_count} 个：{}",
            results
                .iter()
                .filter(|item| !item.deleted)
                .take(3)
                .map(|item| format!("{}（{}）", item.title, item.message))
                .collect::<Vec<_>>()
                .join("；")
        )
    };
    let status = if succeeded > 0 || failed_count == 0 {
        "ok"
    } else {
        "failed"
    };
    CommandResult {
        status: status.to_string(),
        message,
        payload: DeleteLocalSessionsPayload {
            results,
            succeeded,
            failed: failed_count,
            undo_token,
        },
    }
}

/// 撤销刚才的删除：按删除结果里的 token 从备份恢复会话记录、rollout 文件和侧栏索引。
#[tauri::command]
pub async fn undo_delete_local_sessions(token: String) -> CommandResult<DeleteResult> {
    let fallback = token.clone();
    match tauri::async_runtime::spawn_blocking(move || undo_delete_local_sessions_blocking(&token))
        .await
    {
        Ok(result) => result,
        Err(error) => failed_delete_result(
            format!("撤销删除后台任务失败：{error}"),
            String::new(),
            Some(fallback),
        ),
    }
}

fn undo_delete_local_sessions_blocking(token: &str) -> CommandResult<DeleteResult> {
    let _mutation = match session_retention::lock_session_mutation() {
        Ok(guard) => guard,
        Err(message) => {
            return failed_delete_result(message.into(), String::new(), Some(token.into()));
        }
    };
    let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
    let db_paths = codex_plus_core::codex_sqlite::writable_session_db_paths_from_home(&home);
    let Some(primary) = db_paths.first().cloned() else {
        return failed_delete_result(
            "找不到 Codex 会话数据库，无法撤销删除。".to_string(),
            String::new(),
            Some(token.to_string()),
        );
    };
    let adapter = codex_plus_data::SQLiteStorageAdapter::new(
        primary,
        codex_plus_data::BackupStore::new(
            codex_plus_core::paths::default_app_state_dir().join("backups"),
        ),
    )
    .with_allowed_db_paths(db_paths)
    .with_codex_home(&home);
    let mut result = adapter.undo(token);
    log_manager_event(
        "manager.undo_delete_local_sessions",
        json!({ "status": format!("{:?}", result.status), "message": result.message }),
    );
    let undone = matches!(
        result.status,
        codex_plus_core::models::DeleteStatus::Undone
    );
    result.message = if undone {
        "已从备份恢复删除的会话。".to_string()
    } else {
        format!("撤销删除失败：{}", result.message)
    };
    CommandResult {
        status: if undone { "ok" } else { "failed" }.to_string(),
        message: result.message.clone(),
        payload: result,
    }
}

fn delete_local_session_blocking(request: DeleteLocalSessionRequest) -> CommandResult<DeleteResult> {
    let _mutation = match session_retention::lock_session_mutation() {
        Ok(guard) => guard,
        Err(message) => return failed_delete_result(message.into(), request.session_id, None),
    };
    delete_local_session_under_guard(request)
}

fn delete_local_session_under_guard(
    request: DeleteLocalSessionRequest,
) -> CommandResult<DeleteResult> {
    let session_id = request.session_id.trim();
    if session_id.is_empty() {
        return failed(
            "会话 ID 不能为空。",
            DeleteResult {
                status: codex_plus_core::models::DeleteStatus::Failed,
                session_id: String::new(),
                message: "会话 ID 不能为空。".to_string(),
                undo_token: None,
                backup_path: None,
            },
        );
    }
    let session = SessionRef {
        session_id: session_id.to_string(),
        title: request.title,
        host_id: Some("local".into()),
    };
    let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
    let allowed_paths = codex_plus_core::codex_sqlite::writable_session_db_paths_from_home(&home);
    let mut candidate_paths = Vec::new();
    if let Some(path) = request
        .db_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        let requested = PathBuf::from(path);
        let requested_canon = fs::canonicalize(&requested).ok();
        let matched = allowed_paths.iter().find(|allowed| {
            *allowed == &requested
                || requested_canon
                    .as_ref()
                    .zip(fs::canonicalize(allowed).ok().as_ref())
                    .is_some_and(|(a, b)| a == b)
        });
        let Some(allowed_path) = matched else {
            return failed_delete_result(
                "指定的会话数据库路径不在 Codex 会话目录范围内，已拒绝操作。".to_string(),
                session_id.to_string(),
                None,
            );
        };
        candidate_paths.push(allowed_path.clone());
    }
    let selected_db = candidate_paths.first().cloned();
    for path in allowed_paths {
        if !candidate_paths.iter().any(|candidate| candidate == &path) {
            candidate_paths.push(path);
        }
    }
    log_manager_event(
        "manager.delete_local_session.start",
        json!({
            "session_id": session_id,
            "title": session.title,
            "requested_db_path": request.db_path,
            "candidate_paths": candidate_paths
                .iter()
                .map(|path| path.to_string_lossy().to_string())
                .collect::<Vec<_>>(),
        }),
    );
    let result = codex_plus_data::storage::delete_selected_local_from_paths(
        candidate_paths.clone(),
        codex_plus_data::BackupStore::new(
            codex_plus_core::paths::default_app_state_dir().join("backups"),
        ),
        &session,
        Some(&home),
        selected_db.as_deref(),
    );
    log_manager_event(
        "manager.delete_local_session.finish",
        json!({
            "session_id": session_id,
            "final_status": format!("{:?}", result.status),
            "final_message": result.message,
            "candidate_paths": candidate_paths
                .iter()
                .map(|path| path.to_string_lossy().to_string())
                .collect::<Vec<_>>(),
        }),
    );
    let status = if matches!(
        result.status,
        codex_plus_core::models::DeleteStatus::LocalDeleted
    ) {
        "ok"
    } else {
        "failed"
    };
    CommandResult {
        status: status.to_string(),
        message: result.message.clone(),
        payload: result,
    }
}

#[tauri::command]
pub async fn archive_local_sessions(request: ArchiveLocalSessionsRequest) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || archive_local_sessions_blocking(request))
        .await
    {
        Ok(result) => result,
        Err(error) => failed(&format!("批量归档后台任务失败：{error}"), json!({})),
    }
}

fn archive_local_sessions_blocking(request: ArchiveLocalSessionsRequest) -> CommandResult<Value> {
    let _mutation = match session_retention::lock_session_mutation() {
        Ok(guard) => guard,
        Err(message) => return failed(message, json!({ "succeeded": 0, "failed": 0 })),
    };
    if request.sessions.is_empty() {
        return failed(
            "没有选择要归档的会话。",
            json!({ "succeeded": 0, "failed": 0 }),
        );
    }
    let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
    let _lifecycle = match codex_plus_data::try_acquire_provider_sync_lifecycle_guard(Some(&home)) {
        Ok(guard) => guard,
        Err(error) => {
            return failed(
                &format!("会话同步正在进行或锁不可用，未归档：{error}"),
                json!({ "succeeded": 0, "failed": 0 }),
            );
        }
    };
    let allowed_paths = match managed_archive_paths(&home) {
        Ok(paths) => paths,
        Err(error) => return failed(&error.to_string(), json!({ "succeeded": 0, "failed": 0 })),
    };
    let mut succeeded_ids = Vec::new();
    let mut failures = Vec::new();
    for session in request.sessions {
        let path = PathBuf::from(&session.db_path);
        let canonical = match std::fs::canonicalize(&path) {
            Ok(path) => path,
            Err(error) => {
                failures.push(format!("{}：数据库不可用：{error}", session.id));
                continue;
            }
        };
        if !allowed_paths.contains(&canonical) {
            failures.push(format!("{}：数据库不属于当前 Codex 会话库", session.id));
            continue;
        }
        match archive_one_local_session(&allowed_paths, &session.id, request.archived) {
            Ok(()) => succeeded_ids.push(session.id),
            Err(error) => failures.push(format!("{}：{error}", session.id)),
        }
    }
    let succeeded = succeeded_ids.len();
    let failed_count = failures.len();
    let status = if failed_count == 0 || succeeded > 0 { "ok" } else { "failed" };
    let message = if failed_count == 0 {
        format!(
            "已{} {} 个会话。",
            if request.archived {
                "归档"
            } else {
                "取消归档"
            },
            succeeded
        )
    } else {
        format!(
            "已{} {} 个，失败 {} 个：{}",
            if request.archived {
                "归档"
            } else {
                "取消归档"
            },
            succeeded,
            failed_count,
            failures
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join("；")
        )
    };
    CommandResult {
        status: status.to_string(),
        message,
        payload: json!({ "succeeded": succeeded, "succeededIds": succeeded_ids, "failed": failed_count, "errors": failures }),
    }
}

fn managed_archive_paths(home: &Path) -> anyhow::Result<Vec<PathBuf>> {
    // 不能按只读列表探测结果排除暂时锁定的副本，归档时需在写入前逐库确认表结构。
    let mut paths = Vec::new();
    for path in codex_plus_core::codex_sqlite::retention_writable_db_paths(home)? {
        if path.try_exists()? {
            anyhow::ensure!(
                !path.is_symlink() && !path.parent().is_some_and(Path::is_symlink),
                "受管会话库路径不能是符号链接"
            );
            paths.push(path);
        }
    }
    Ok(paths)
}

fn archive_one_local_session(paths: &[PathBuf], session_id: &str, archived: bool) -> anyhow::Result<()> {
    let (mut db, schemas) = codex_plus_core::codex_sqlite::open_joined_session_dbs(paths)?;
    // 回滚日志模式下共享读锁可让 BEGIN IMMEDIATE 成功却挡住提交。
    // 写入前就锁定所有受管副本，所有更新和回读校验共用一次提交。
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)?;
    let archived_at = archived.then(|| (current_timestamp_ms() / 1000) as i64);
    let mut matched = false;
    for schema in schemas {
        let columns = tx.prepare(&format!("PRAGMA {schema}.table_info(threads)"))?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
        if !columns.contains("id") {
            continue;
        }
        let found: bool = tx.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {schema}.threads WHERE id = ?1)"),
            [session_id], |row| row.get(0),
        )?;
        if !found {
            continue;
        }
        matched = true;
        anyhow::ensure!(columns.contains("archived"), "当前数据库不支持归档字段");
        let changed = if columns.contains("archived_at") {
            tx.execute(
                &format!("UPDATE {schema}.threads SET archived = ?1, archived_at = ?2 WHERE id = ?3"),
                (archived, archived_at, session_id),
            )?
        } else {
            tx.execute(
                &format!("UPDATE {schema}.threads SET archived = ?1 WHERE id = ?2"),
                (archived, session_id),
            )?
        };
        anyhow::ensure!(changed == 1, "归档状态更新失败");
        let verified: bool = if columns.contains("archived_at") {
            tx.query_row(
                &format!("SELECT archived IS ?1 AND archived_at IS ?2 FROM {schema}.threads WHERE id = ?3"),
                (archived, archived_at, session_id),
                |row| row.get(0),
            )?
        } else {
            tx.query_row(
                &format!("SELECT archived IS ?1 FROM {schema}.threads WHERE id = ?2"),
                (archived, session_id),
                |row| row.get(0),
            )?
        };
        anyhow::ensure!(verified, "归档状态更新后校验失败");
    }
    anyhow::ensure!(matched, "未找到会话记录");
    tx.commit()?;
    Ok(())
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRelocationPreviewPayload {
    #[serde(flatten)]
    plan: codex_plus_data::SessionRelocationPlan,
    /// 目标目录在本机是否存在。
    target_exists: bool,
    /// Codex 桌面端在运行时不能执行：它会覆盖全局状态，正在写的 rollout 也不能替换。
    codex_running: bool,
}

fn session_relocation_target(request: &codex_plus_data::SessionRelocationRequest) -> &str {
    match request {
        codex_plus_data::SessionRelocationRequest::Remap { to, .. }
        | codex_plus_data::SessionRelocationRequest::Move { to, .. } => to.trim(),
    }
}

/// 预览会话目录重定位（#1085）：只读，列出会改到新目录的会话和跟着改的项目根路径。
#[tauri::command]
pub async fn preview_session_relocation(
    request: codex_plus_data::SessionRelocationRequest,
) -> CommandResult<SessionRelocationPreviewPayload> {
    tauri::async_runtime::spawn_blocking(move || {
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        match codex_plus_data::plan_session_relocation(&home, &request) {
            Ok(plan) => ok(
                &format!("将把 {} 个会话改到新目录。", plan.items.len()),
                SessionRelocationPreviewPayload {
                    plan,
                    target_exists: Path::new(session_relocation_target(&request)).is_dir(),
                    codex_running: !codex_plus_core::watcher::find_session_index_cleanup_blocking_processes()
                        .is_empty(),
                },
            ),
            Err(error) => failed(&format!("无法移动会话：{error:#}"), Default::default()),
        }
    })
    .await
    .unwrap_or_else(|error| failed(&format!("预览会话移动失败：{error}"), Default::default()))
}

/// 执行会话目录重定位（#1085）：会话库、侧边栏目录库、rollout 和全局状态一起改，改动前的值写进备份目录。
#[tauri::command]
pub async fn apply_session_relocation(
    request: codex_plus_data::SessionRelocationRequest,
    snapshot_sha256: String,
) -> CommandResult<codex_plus_data::SessionRelocationReport> {
    tauri::async_runtime::spawn_blocking(move || apply_session_relocation_blocking(request, &snapshot_sha256))
        .await
        .unwrap_or_else(|error| failed(&format!("移动会话的后台任务失败：{error}"), Default::default()))
}

fn apply_session_relocation_blocking(
    request: codex_plus_data::SessionRelocationRequest,
    snapshot_sha256: &str,
) -> CommandResult<codex_plus_data::SessionRelocationReport> {
    let running = codex_plus_core::watcher::find_session_index_cleanup_blocking_processes();
    if !running.is_empty() {
        return failed("Codex 仍在运行，请完全退出 Codex 后再移动会话。", Default::default());
    }
    let target = session_relocation_target(&request);
    if !Path::new(target).is_dir() {
        return failed(&format!("目标文件夹不存在：{target}"), Default::default());
    }
    let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
    let backups = codex_plus_core::paths::default_app_state_dir().join("backups");
    let report = match codex_plus_data::session_relocate::apply_previewed_session_relocation(
        &home, &request, &backups, snapshot_sha256,
    ) {
        Ok(report) => report,
        Err(error) => return failed(&format!("移动会话失败：{error:#}"), Default::default()),
    };
    log_manager_event(
        "manager.session_relocation.finish",
        json!({
            "moved": report.moved,
            "rollouts_rewritten": report.rollouts_rewritten,
            "rollouts_missing": report.rollouts_missing,
            "project_roots_updated": report.project_roots_updated,
            "global_hints_updated": report.global_hints_updated,
            "backup_updated": report.backup_updated,
            "failures": report.failures.len(),
            "backup_dir": report.backup_dir,
        }),
    );
    if report.backup_dir.is_none() && report.failures.is_empty() {
        return ok("没有需要移动的会话。", report);
    }
    let mut message = if report.moved > 0 {
        format!("已把 {} 个会话改到新目录", report.moved)
    } else if report.project_roots_updated > 0 || report.global_hints_updated > 0 {
        "已更新项目记录".to_string()
    } else if report.backup_updated {
        "已补写 Codex 全局状态备份".to_string()
    } else {
        "会话移动未完成".to_string()
    };
    if report.rollouts_missing > 0 {
        message.push_str(&format!("（其中 {} 个找不到会话文件，只更新了索引）", report.rollouts_missing));
    }
    if report.project_roots_updated > 0 {
        message.push_str(&format!("，更新了 {} 处项目根路径", report.project_roots_updated));
    }
    if report.global_hints_updated > 0 {
        message.push_str(&format!("，更新了 {} 处项目提示或归属", report.global_hints_updated));
    }
    if let Some(backup) = &report.backup_dir {
        message.push_str(&format!("。改动前的记录已备份到 {backup}"));
    }
    if report.failures.is_empty() {
        ok(&format!("{message}。"), report)
    } else {
        let details = report.failures.iter().take(3).cloned().collect::<Vec<_>>().join("；");
        failed(&format!("{message}；{} 项未完成：{details}", report.failures.len()), report)
    }
}

/// 归一化「Codex 应用路径」。**无效路径一律丢弃，不落库。**
///
/// 之前的写法是 normalize 成功才覆盖、失败就原样保留，于是误选的路径会被存进
/// settings.json。而 launcher 拿到显式 --app-path 且无效时不回退自动探测，
/// 结果就是启动永久失败、只能手改配置文件才能恢复（#1972：用户误选了 Codex++
/// 自己的 codex-plus-plus.exe，因为文件选择器只按 exe 扩展名过滤）。
///
/// 清空之后 resolve_codex_app_dir_with_saved 会走自动探测，至少还能起来。
fn normalized_codex_app_path_for_save(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    codex_plus_core::app_paths::normalize_codex_app_path(Path::new(raw.trim()))
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn normalize_settings_before_save(mut settings: BackendSettings) -> BackendSettings {
    settings.codex_app_path = normalized_codex_app_path_for_save(&settings.codex_app_path);
    // 请求体上限在落盘前夹取到 32~512 MiB，settings.json 永远是可用值。
    settings.helper_max_request_body_mib =
        codex_plus_core::settings::clamp_helper_max_request_body_mib(
            settings.helper_max_request_body_mib,
        );
    settings.relay_common_config_contents =
        codex_plus_core::relay_config::sanitize_common_config_contents(
            &settings.relay_common_config_contents,
        );
    let (common_without_context, extracted_context) =
        codex_plus_core::relay_config::split_context_config_sections(&settings.relay_common_config_contents);
    settings.relay_common_config_contents = common_without_context;
    settings.relay_context_config_contents =
        relay_join_config_sections(&[&settings.relay_context_config_contents, &extracted_context]);
    settings.relay_context_config_contents =
        codex_plus_core::relay_config::sanitize_common_config_contents(
            &settings.relay_context_config_contents,
        );
    let mut failed_normalization_indices = std::collections::HashSet::new();
    for (index, profile) in settings.relay_profiles.iter_mut().enumerate() {
        let mut normalized = profile.clone();
        if let Err(error) =
            codex_plus_core::relay_config::normalize_relay_profile_for_storage(&mut normalized)
        {
            failed_normalization_indices.insert(index);
            log_manager_event(
                "manager.normalize_relay_profile_for_storage.failed",
                json!({
                    "profileId": profile.id,
                    "profileName": profile.name,
                    "error": error.to_string()
                }),
            );
        } else {
            *profile = normalized;
        }
    }
    let common_config = relay_combined_common_config(&settings);
    if !common_config.trim().is_empty() {
        for (index, profile) in settings.relay_profiles.iter_mut().enumerate() {
            if failed_normalization_indices.contains(&index)
                || !profile.use_common_config
                || profile.config_contents.trim().is_empty()
            {
                continue;
            }
            let goals_override = relay_config_goals_value(&profile.config_contents);
            if let Ok(stripped) = codex_plus_core::relay_config::strip_common_config_from_config(
                &profile.config_contents,
                &common_config,
            ) {
                profile.config_contents = strip_legacy_feature_duplicate(stripped, &common_config);
            }
            if let Some(enabled) = goals_override {
                profile.config_contents =
                    relay_config_set_goals_override(&profile.config_contents, enabled);
            }
        }
    }
    settings.provider_sync_saved_providers =
        normalize_provider_sync_provider_list(settings.provider_sync_saved_providers);
    settings.provider_sync_manual_providers =
        normalize_provider_sync_provider_list(settings.provider_sync_manual_providers);
    settings.provider_sync_last_selected_provider = settings
        .provider_sync_last_selected_provider
        .trim()
        .to_string();
    settings
}

fn relay_config_goals_value(config: &str) -> Option<bool> {
    let doc = config.parse::<toml_edit::DocumentMut>().ok()?;
    doc.get("features")?
        .as_table_like()?
        .get("goals")?
        .as_bool()
}

fn relay_config_set_goals_override(config: &str, enabled: bool) -> String {
    let Ok(mut doc) = config.parse::<toml_edit::DocumentMut>() else {
        return config.to_string();
    };
    if !doc.as_table().contains_key("features")
        || doc
            .get("features")
            .and_then(toml_edit::Item::as_table_like)
            .is_none()
    {
        doc["features"] = toml_edit::table();
    }
    doc["features"]["goals"] = toml_edit::value(enabled);
    codex_plus_core::relay_config::normalize_config_text(&doc.to_string())
}

fn relay_combined_common_config(settings: &BackendSettings) -> String {
    relay_join_config_sections(&[
        &settings.relay_common_config_contents,
        &settings.relay_context_config_contents,
    ])
}

fn relay_join_config_sections(sections: &[&str]) -> String {
    let sections = sections
        .iter()
        .map(|section| section.trim())
        .filter(|section| !section.is_empty())
        .collect::<Vec<_>>();
    if sections.is_empty() {
        String::new()
    } else {
        codex_plus_core::relay_config::normalize_config_text(&format!(
            "{}\n",
            sections.join("\n\n")
        ))
    }
}

/// 早期模板曾把根级推理等级重复写在 features 表里。只清除对应的重复值，
/// 不能再按行删除同名表，否则会误删多行字符串里的示例和用户自己的子项。
fn strip_legacy_feature_duplicate(config: String, common: &str) -> String {
    let (Ok(mut doc), Ok(template)) = (
        config.parse::<toml_edit::DocumentMut>(),
        common.parse::<toml_edit::DocumentMut>(),
    ) else {
        return config;
    };
    let key = "model_reasoning_effort";
    let Some(effort) = template.get(key).and_then(toml_edit::Item::as_str) else {
        return config;
    };
    if let Some(features) = doc.get_mut("features").and_then(toml_edit::Item::as_table_like_mut)
        && features.get(key).and_then(toml_edit::Item::as_str) == Some(effort)
    {
        features.remove(key);
        if features.is_empty() {
            doc.remove("features");
        }
        return doc.to_string();
    }
    config
}

#[tauri::command]
pub async fn load_provider_sync_targets() -> CommandResult<Value> {
    let settings = SettingsStore::default().load().unwrap_or_default();
    let result =
        tauri::async_runtime::spawn_blocking(|| codex_plus_data::load_provider_sync_targets(None))
            .await
            .map_err(|error| anyhow::anyhow!("provider target discovery task failed: {error}"));
    match result {
        Ok(mut targets) => {
            let manual = settings
                .provider_sync_manual_providers
                .iter()
                .chain(settings.provider_sync_saved_providers.iter())
                .filter_map(|value| {
                    let trimmed = value.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                })
                .collect::<Vec<_>>();
            merge_manual_provider_sync_targets(&mut targets, &manual, &settings, None);
            ok(
                "Provider 同步目标已加载。",
                serde_json::to_value(targets).unwrap_or_else(|_| json!({})),
            )
        }
        Err(error) => failed(&format!("Provider 同步目标加载失败：{error}"), json!({})),
    }
}

fn merge_manual_provider_sync_targets(
    targets: &mut codex_plus_data::ProviderSyncTargetList,
    manual: &[String],
    settings: &BackendSettings,
    codex_home: Option<&Path>,
) {
    for id in manual {
        // 旧版本可能把内部会话别名存进已保存列表；它不是可选目标，不再补回列表（#2791）。
        if codex_plus_data::is_provider_sync_internal_alias(id) {
            continue;
        }
        if let Some(existing) = targets.targets.iter_mut().find(|target| target.id == *id) {
            if !existing
                .sources
                .contains(&codex_plus_data::ProviderSyncTargetSource::Manual)
            {
                existing
                    .sources
                    .push(codex_plus_data::ProviderSyncTargetSource::Manual);
                existing.sources.sort();
            }
            existing.is_manual = settings.provider_sync_manual_providers.contains(id);
            existing.is_saved = settings.provider_sync_saved_providers.contains(id);
        } else {
            let (is_resolvable, unavailable_reason) =
                match codex_plus_data::validate_provider_sync_target(codex_home, Some(id)) {
                    Ok(_) => (true, None),
                    Err(reason) => (false, Some(reason)),
                };
            targets
                .targets
                .push(codex_plus_data::ProviderSyncTargetOption {
                    id: id.clone(),
                    sources: vec![codex_plus_data::ProviderSyncTargetSource::Manual],
                    is_current_provider: *id == targets.current_provider,
                    is_manual: settings.provider_sync_manual_providers.contains(id),
                    is_saved: settings.provider_sync_saved_providers.contains(id),
                    is_resolvable,
                    unavailable_reason,
                });
        }
    }
    targets.targets.sort_by(|left, right| {
        right
            .is_current_provider
            .cmp(&left.is_current_provider)
            .then_with(|| left.id.cmp(&right.id))
    });
}

#[tauri::command]
pub async fn repair_session_index() -> CommandResult<Value> {
    let debug_port = codex_plus_launcher::session_snapshot().debug_port;
    let result =
        tauri::async_runtime::spawn_blocking(|| codex_plus_data::repair_session_index(None))
            .await
            .map_err(|error| anyhow::anyhow!("session index repair task failed: {error}"))
            .and_then(|result| result);
    match result {
        Ok(report) => {
            codex_plus_core::history_turn_recovery::after_index_repair(
                debug_port,
                report.aborted_reason.is_some(),
                report.checked_at_ms,
            );
            let mut payload = json!(report);
            payload["frontendRecovery"] = json!({
                "status": "pending", "loadedPages": 0, "metadataPages": 0,
            });
            ok(
                &format!("会话索引检查完成，恢复 {} 条消息。", report.repaired_items),
                payload,
            )
        }
        Err(error) => failed(&format!("修复会话索引失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn load_session_index_repair_report() -> CommandResult<Value> {
    let result = tauri::async_runtime::spawn_blocking(|| {
        codex_plus_data::load_session_index_repair_report(None).map(|report| {
            report.map(|report| {
                let frontend = codex_plus_core::history_turn_recovery::load_report(
                    &codex_plus_core::relay_config::default_codex_home_dir(),
                    report.checked_at_ms,
                );
                let mut payload = json!(report);
                payload["frontendRecovery"] = json!(frontend);
                payload
            })
        })
    })
    .await
    .map_err(|error| anyhow::anyhow!("session index report task failed: {error}"))
    .and_then(|result| result);
    match result {
        Ok(report) => ok("已读取会话索引修复报告。", json!({ "report": report })),
        Err(error) => failed(&format!("读取会话索引修复报告失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn preview_session_index_cleanup() -> CommandResult<Value> {
    let result = tauri::async_runtime::spawn_blocking(|| {
        codex_plus_data::preview_session_index_cleanup(None)
    })
    .await
    .map_err(|error| anyhow::anyhow!("session index cleanup preview task failed: {error}"))
    .and_then(|result| result);
    match result {
        Ok(preview) => ok(
            &format!(
                "发现 {} 条仅存在于任务索引中的候选记录。",
                preview.candidates.len()
            ),
            json!({
                "snapshotSha256": preview.snapshot_sha256,
                "candidates": preview.candidates,
            }),
        ),
        Err(error) => failed(&format!("预览失效任务索引失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn apply_session_index_cleanup(
    snapshot_sha256: String,
    thread_ids: Vec<String>,
) -> CommandResult<Value> {
    let result = tauri::async_runtime::spawn_blocking(move || {
        codex_plus_data::apply_session_index_cleanup(None, &snapshot_sha256, &thread_ids)
    })
    .await
    .map_err(|error| anyhow::anyhow!("session index cleanup task failed: {error}"));
    match result {
        Ok(Ok(cleanup)) => ok(
            &format!(
                "已清理 {} 条失效任务索引；原索引已完整备份。",
                cleanup.pruned_entries
            ),
            json!({
                "prunedEntries": cleanup.pruned_entries,
                "backupDir": cleanup.backup_dir,
            }),
        ),
        Ok(Err(error)) => {
            let backup_hint = error
                .backup_dir
                .as_ref()
                .map(|path| format!(" 备份目录：{}。", path.to_string_lossy()))
                .unwrap_or_default();
            failed(
                &format!("清理失效任务索引失败：{}{backup_hint}", error.message),
                json!({ "backupDir": error.backup_dir }),
            )
        }
        Err(error) => failed(&format!("清理失效任务索引失败：{error}"), json!({})),
    }
}

const PROVIDER_SYNC_PROGRESS_EVENT: &str = "provider-sync-progress";

/// issue #240：执行前先给「会动到什么、备份在哪」的只读预览。
///
/// 用户报「修复历史会话后会话从列表消失」，所以真实执行前要先看影响范围。
/// 这条命令不写盘：不开锁、不备份、不改 sqlite，只统计。
#[tauri::command]
pub async fn preview_provider_sync() -> CommandResult<Value> {
    let result = tauri::async_runtime::spawn_blocking(|| {
        codex_plus_data::provider_sync::preview_provider_sync(None)
    })
    .await
    .map_err(|error| anyhow::anyhow!("provider sync preview task failed: {error}"))
    .and_then(|result| result);
    match result {
        Ok(preview) => {
            let audit = &preview.audit;
            let message = if audit.catalog_only_sessions > 0 {
                format!(
                    "预览：审计发现 {} 条仅存在于会话目录的记录，其中 {} 条仍有当前 rollout、{} 条只能从历史备份恢复、{} 条没有恢复来源。执行时的备份目录：{}",
                    audit.catalog_only_sessions,
                    audit.catalog_only_with_current_rollout,
                    audit.catalog_only_with_backup_database,
                    audit.catalog_only_without_recovery_source,
                    preview.backup_root.to_string_lossy(),
                )
            } else {
                format!(
                    "预览：未发现仅存在于会话目录的记录。执行时的备份目录：{}",
                    preview.backup_root.to_string_lossy(),
                )
            };
            ok(
                &message,
                json!({
                    "targetProvider": preview.target_provider,
                    "repairAudit": preview.audit,
                    "backupRoot": preview.backup_root,
                }),
            )
        }
        Err(error) => failed(&format!("预览历史会话修复失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub fn load_provider_sync_recovery() -> CommandResult<Value> {
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    match codex_plus_data::pending_recovery_journal(&home) {
        Some(path) => {
            let recoverable =
                path.file_name().and_then(|name| name.to_str()) == Some("recovery-journal.json");
            ok(
                if recoverable {
                    "发现未完成的历史会话修复，请检查并恢复。"
                } else {
                    "恢复目录不可读取，请检查目录权限或路径；新的修复已停止。"
                },
                json!({
                    "syncStatus": "partial_failure", "recoveryJournalPath": path,
                    "backupDir": if recoverable { path.parent() } else { None },
                    "recoveryAvailable": recoverable,
                }),
            )
        }
        None => ok("没有待恢复的历史会话修复。", json!({"syncStatus":"none"})),
    }
}

#[tauri::command]
pub async fn recover_provider_sync(backup_dir: String) -> CommandResult<Value> {
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    match tauri::async_runtime::spawn_blocking(move || {
        codex_plus_data::recover_provider_sync_from_backup(&home, Path::new(&backup_dir))
    })
    .await
    {
        Ok(Ok(report)) => {
            let payload = json!({
                "syncStatus": if report.completed { "recovered" } else { "partial_failure" },
                "recoveryJournalPath": report.recovery_journal_path,
                "backupDir": report.recovery_journal_path.parent(),
                "recoveryErrors": report.recovery_errors,
                "databaseOutcomes": report.database_outcomes.iter().map(|item| json!({
                    "database": item.database, "attemptedRows": item.attempted_rows,
                    "restoredRows": item.restored_rows, "remainingRows": item.remaining_rows,
                })).collect::<Vec<_>>(),
                "changedSessionFiles": report.remaining_rollout_files,
                "sqliteRowsUpdated": report.database_outcomes.iter().map(|item| item.remaining_rows).sum::<usize>(),
            });
            if report.completed {
                ok("未完成修复已恢复。", payload)
            } else {
                failed(
                    "部分改动存在冲突，已保留后来写入的数据，请查看恢复记录。",
                    payload,
                )
            }
        }
        Ok(Err(error)) => failed(&format!("恢复失败：{error}"), json!({})),
        Err(error) => failed(&format!("恢复任务失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub async fn sync_providers_now(
    window: tauri::WebviewWindow,
    target_provider: Option<String>,
) -> CommandResult<Value> {
    let target_provider = target_provider
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let target_for_validation = target_provider.clone();
    match tauri::async_runtime::spawn_blocking(move || {
        codex_plus_data::validate_provider_sync_target(None, target_for_validation.as_deref())
    })
    .await
    {
        // Keep None as "use current" so the sync reads the live selection again.
        Ok(Ok(_)) => {}
        Ok(Err(message)) => return provider_sync_preflight_failure(&message),
        Err(error) => {
            return provider_sync_preflight_failure(&format!(
                "provider target validation task failed: {error}"
            ));
        }
    };
    let target_for_settings = target_provider.clone();
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    let progress_window = window.clone();
    let before_home = home.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        // issue #1341：快照要读整份 app state 文件，属阻塞 IO，必须留在阻塞线程里，
        // 否则同步一跑起来就把 async 运行时的那条工作线程占住，界面卡死。
        prepare_codex_app_state_before_provider_switch(
            &before_home,
            "manager.sync_providers_now.before",
        );
        codex_plus_data::run_provider_sync_with_target_and_progress(
            None,
            target_provider.as_deref(),
            |progress| {
                let _ = progress_window.emit_to(
                    progress_window.label(),
                    PROVIDER_SYNC_PROGRESS_EVENT,
                    progress,
                );
            },
        )
    })
    .await
    .map_err(|error| anyhow::anyhow!("provider sync task failed: {error}"));
    match result {
        Ok(sync) => {
            let mut selection_error = None;
            if is_success_sync_status(&sync.status) {
                selection_error = SettingsStore::default().save_provider_sync_selection(
                    target_for_settings
                        .as_deref()
                        .unwrap_or(&sync.target_provider),
                ).err();
                finish_codex_app_state_after_provider_switch(
                    &home,
                    "manager.sync_providers_now.after",
                );
            }
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "manager.provider_sync.completed",
                json!({
                    "status": sync.status.clone(),
                    "changedSessionFiles": sync.changed_session_files,
                    "sqliteRowsUpdated": sync.sqlite_rows_updated,
                    "sqliteCatalogRowsInserted": sync.sqlite_catalog_rows_inserted,
                    "sqliteCatalogRowsRemoved": sync.sqlite_catalog_rows_removed,
                    "skippedLockedRolloutFiles": sync.skipped_locked_rollout_files.len(),
                }),
            );
            let mut response = provider_sync_command_result(sync);
            if let Some(error) = selection_error {
                response.message.push_str(&format!(" 未能保存本次同步目标：{error}"));
            }
            response
        }
        Err(error) => {
            let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
                "manager.provider_sync.failed",
                json!({ "message": error.to_string() }),
            );
            failed(&format!("供应商同步失败：{error}"), json!({}))
        }
    }
}

fn provider_sync_preflight_failure(message: &str) -> CommandResult<Value> {
    failed(
        &format!("供应商同步未执行：{message}"),
        json!({
            "syncStatus": "skipped",
            "targetProvider": "",
            "syncMessage": message,
        }),
    )
}

fn is_success_sync_status(status: &codex_plus_data::ProviderSyncStatus) -> bool {
    matches!(status, codex_plus_data::ProviderSyncStatus::Synced)
}

fn provider_sync_command_result(sync: codex_plus_data::ProviderSyncResult) -> CommandResult<Value> {
    let succeeded = is_success_sync_status(&sync.status);
    let success_message = format!(
        "供应商已同步一次：{} 个会话文件，{} 行索引，跳过 {} 个占用文件。{}",
        sync.changed_session_files,
        sync.sqlite_rows_updated,
        sync.skipped_locked_rollout_files.len(),
        if sync.repair_audit.catalog_only_sessions > 0 {
            format!(
                " 审计发现 {} 条仅存在于会话目录的记录，其中 {} 条没有可用恢复来源。",
                sync.repair_audit.catalog_only_sessions,
                sync.repair_audit.catalog_only_without_recovery_source,
            )
        } else {
            String::new()
        }
    );
    // issue #240：改动了记录就把备份位置一并告诉用户，出事时能自己找回。
    let success_message = match sync.backup_dir.as_ref() {
        Some(path) if sync.changed_session_files > 0 || sync.sqlite_catalog_rows_inserted > 0 => {
            format!("{success_message} 备份目录：{}", path.to_string_lossy())
        }
        _ => success_message,
    };
    let failure_message = if matches!(
        sync.status,
        codex_plus_data::ProviderSyncStatus::PartialFailure
    ) {
        format!("历史会话修复部分失败，仍有改动需处理：{}", sync.message)
    } else if matches!(sync.status, codex_plus_data::ProviderSyncStatus::Failed) {
        format!("历史会话修复失败：{}", sync.message)
    } else {
        format!("历史会话修复未执行：{}", sync.message)
    };
    let payload = json!({
        "operationId": sync.backup_dir.as_ref().and_then(|path| path.file_name()).map(|name| name.to_string_lossy()),
        "syncStatus": sync.status,
        "targetProvider": sync.target_provider,
        "changedSessionFiles": sync.changed_session_files,
        "skippedLockedRolloutFiles": sync.skipped_locked_rollout_files,
        "sqliteRowsUpdated": sync.sqlite_rows_updated,
        "sqliteProviderRowsUpdated": sync.sqlite_provider_rows_updated,
        "sqliteUserEventRowsUpdated": sync.sqlite_user_event_rows_updated,
        "sqliteCwdRowsUpdated": sync.sqlite_cwd_rows_updated,
        "sqliteCatalogRowsInserted": sync.sqlite_catalog_rows_inserted,
        "sqliteCatalogRowsRemoved": sync.sqlite_catalog_rows_removed,
        "updatedWorkspaceRoots": sync.updated_workspace_roots,
        "encryptedContentWarning": sync.encrypted_content_warning,
        "repairAudit": sync.repair_audit,
        "backupDir": sync.backup_dir,
        "syncMessage": sync.message,
        "recoveryJournalPath": sync.recovery_journal_path,
        "recoveryAvailable": sync.recovery_journal_path.as_ref().is_some_and(|path| path.file_name().and_then(|name| name.to_str()) == Some("recovery-journal.json")),
        "recoveryErrors": sync.recovery_errors,
        "databaseOutcomes": sync.database_outcomes.iter().map(|item| json!({
            "database": item.database, "attemptedRows": item.attempted_rows,
            "restoredRows": item.restored_rows, "remainingRows": item.remaining_rows,
        })).collect::<Vec<_>>(),
    });
    if succeeded {
        ok(&success_message, payload)
    } else {
        failed(&failure_message, payload)
    }
}

#[tauri::command]
pub async fn load_ads() -> CommandResult<AdsPayload> {
    match codex_plus_core::ads::fetch_ad_list().await {
        Ok(payload) => ok("推荐内容已加载。", ads_payload(payload)),
        Err(error) => failed(
            &format!("推荐内容加载失败：{error}"),
            AdsPayload {
                version: 1,
                ads: Vec::new(),
                top_ad: None,
                top_ads: Vec::new(),
            },
        ),
    }
}

/// 读拓展市场清单。`force` 省略或为 false 时用内存缓存（进页面、装完拓展后刷新都走这条），
/// 只有用户点「刷新列表」才传 true 重新下载。
#[tauri::command]
pub async fn refresh_script_market(force: Option<bool>) -> CommandResult<ScriptMarketPayload> {
    match script_market::cached_market_manifest(force.unwrap_or(false)).await {
        Ok(manifest) => ok(
            "脚本市场已刷新。",
            script_market_payload_from_manifest(&manifest, "ok", "脚本市场已刷新。"),
        ),
        Err(error) => failed(
            &format!("脚本市场加载失败：{error:#}"),
            failed_script_market_payload(&format!("脚本市场加载失败：{error:#}")),
        ),
    }
}

#[tauri::command]
pub async fn list_native_installed_plugins() -> Result<Vec<Value>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        codex_plus_core::plugin_market::native_installed_plugins(
            &codex_plus_core::codex_home::default_codex_home_dir(),
        )
        .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn refresh_plugin_market(source: String, refresh: bool) -> Value {
    match codex_plus_core::plugin_market::list_plugins(
        &codex_plus_core::codex_home::default_codex_home_dir(),
        &source,
        refresh,
    )
    .await
    {
        Ok(payload) => payload,
        Err(error) => json!({"status": "failed", "message": error.to_string(), "plugins": []}),
    }
}

#[tauri::command]
pub async fn install_plugin_market_item(
    source: String,
    id: String,
    config_key: Option<String>,
) -> Value {
    match codex_plus_core::plugin_market::install_plugin_checked(
        &codex_plus_core::codex_home::default_codex_home_dir(),
        &source,
        &id,
        config_key.as_deref(),
    )
    .await
    {
        Ok(payload) => payload,
        Err(error) => json!({"status": "failed", "message": error.to_string()}),
    }
}

#[tauri::command]
pub async fn uninstall_plugin_market_item(
    source: String,
    id: String,
    config_key: Option<String>,
) -> Value {
    // 只撤销插件市场安装时写入的目录与配置条目（#2701）；删目录放到阻塞线程，避免卡住界面。
    match tauri::async_runtime::spawn_blocking(move || {
        codex_plus_core::plugin_market::uninstall_plugin_checked(
            &codex_plus_core::codex_home::default_codex_home_dir(),
            &source,
            &id,
            config_key.as_deref(),
        )
    })
    .await
    {
        Ok(Ok(payload)) => payload,
        Ok(Err(error)) => json!({"status": "failed", "message": error.to_string()}),
        Err(error) => json!({"status": "failed", "message": format!("插件卸载失败：{error}")}),
    }
}

#[tauri::command]
pub fn plugin_market_install_status(source: String, id: String) -> Value {
    match codex_plus_core::plugin_market::install_status(
        &codex_plus_core::codex_home::default_codex_home_dir(),
        &source,
        &id,
    ) {
        Ok(payload) => payload,
        Err(error) => json!({"status": "failed", "message": error.to_string(), "busy": false}),
    }
}

// 主实例在前，多开沿用现有进程身份校验。没有本管理器的启动记录时不猜测默认端口。
pub(crate) async fn user_script_debug_ports() -> anyhow::Result<Vec<u16>> {
    let listed = list_codex_multi_instances().await;
    anyhow::ensure!(listed.status == "ok", "{}", listed.message);
    Ok(listed.payload.instances.into_iter()
        .filter(|instance| instance.running)
        .map(|instance| instance.debug_port)
        .collect())
}

// 刷新和热重载都按脚本 key 合并。整页刷新只返回磁盘清单，不能覆盖其他页面已确认的状态。
fn merge_script_report(current: &mut Value, incoming: Value) {
    let priority = |script: &Value| match script["status"].as_str() {
        Some("failed") => 4,
        Some("unknown") => 3,
        Some("loaded") => 2,
        Some(_) => 1,
        None => 0,
    };
    if priority(&incoming) > priority(current) {
        *current = incoming;
    } else if current["status"] == "failed" && incoming["status"] == "failed" {
        let previous = current["error"].as_str().unwrap_or_default();
        let error = incoming["error"].as_str().unwrap_or_default();
        if !error.is_empty() && !previous.split("\n\n").any(|part| part == error) {
            current["error"] = json!(if previous.is_empty() {
                error.to_owned()
            } else {
                format!("{previous}\n\n{error}")
            });
        }
    }
}

#[tauri::command]
pub async fn refresh_user_script_inventory() -> CommandResult<SettingsPayload> {
    let ports = match user_script_debug_ports().await {
        Ok(ports) => ports,
        Err(error) => return failed(&error.to_string(), fallback_settings_payload()),
    };
    let manager = default_user_script_manager();
    // 装了新拓展、手改了清单之后界面都会重读一次清单：顺带把 Claude 页面的注入计划换成新的。
    let _ = tauri::async_runtime::spawn_blocking(codex_plus_core::claude_localization::refresh_page_injection).await;
    let mut runtime = None;
    for port in ports {
        if let Ok(Value::Object(status)) = codex_plus_core::user_scripts::live_runtime_status(port).await {
            let scripts = runtime.get_or_insert_with(|| json!({}));
            for (key, report) in status {
                merge_script_report(&mut scripts[&key], report);
            }
        }
    }
    let message = if runtime.is_some() {
        "已同步 Codex 用户脚本运行状态。"
    } else {
        "Codex 未运行或暂不可连接，已显示本地脚本状态。"
    };
    match manager.inventory_with_runtime_status(runtime.as_ref()) {
        Ok(inventory) => ok(message, settings_with_user_scripts(inventory)),
        Err(error) => failed(&error.to_string(), settings_with_user_scripts(inventory_read_error(error))),
    }
}

// 连接异常不能提前终止后续实例的重载，也不能丢失已返回的脚本错误或整页刷新请求。
fn summarize_user_script_reload(
    results: Vec<(u16, anyhow::Result<Value>)>,
    fallback: impl FnOnce() -> Value,
) -> CommandResult<Value> {
    if results.is_empty() {
        return failed("用户脚本热重载失败：Codex 未运行或暂不可连接", fallback());
    }
    let multiple = results.len() > 1;
    let mut inventory = None;
    let mut scripts = Vec::new();
    let mut indices = BTreeMap::new();
    let mut messages = Vec::new();
    let mut page_reload = false;
    let mut timed_out = false;
    let mut hard_error = false;
    for (port, result) in results {
        match result {
            Ok(mut value) => {
                page_reload |= value["reload_mode"] == "page";
                if let Value::Array(rows) = value["scripts"].take() {
                    for row in rows {
                        let key = row["key"].as_str().unwrap_or_default();
                        let index = *indices.entry(key.to_owned()).or_insert_with(|| {
                            scripts.push(Value::Null);
                            scripts.len() - 1
                        });
                        merge_script_report(&mut scripts[index], row);
                    }
                }
                inventory.get_or_insert(value);
            }
            Err(error) => {
                let detail = if error.is::<codex_plus_core::user_scripts::ReloadOutcomeUnknown>() {
                    timed_out = true;
                    error.to_string()
                } else {
                    hard_error = true;
                    format!("用户脚本热重载失败：{error}")
                };
                messages.push(if multiple { format!("Codex ({port})：{detail}") } else { detail });
            }
        }
    }
    let script_failed = scripts.iter().any(|script| script["status"] == "failed");
    // 各实例回执的开关可能早于用户刚保存的修改。运行状态按实例合并，整体开关只读最终磁盘值。
    let latest = fallback();
    if let Some(error) = latest["error"].as_str().map(str::to_owned) {
        return failed(&error, latest);
    }
    let mut payload = if let Some(mut value) = inventory {
        if timed_out || hard_error {
            for script in &mut scripts {
                if script["status"] != "failed" && script["status"] != "disabled" {
                    script["status"] = json!("unknown");
                }
            }
        }
        value["scripts"] = Value::Array(scripts);
        for field in ["enabled", "claude_enabled", "skip_next_start"] {
            if latest[field].is_boolean() {
                value[field] = latest[field].clone();
            }
        }
        value
    } else {
        let mut value = latest;
        if timed_out {
            codex_plus_core::user_scripts::mark_inventory_runtime_unknown(&mut value);
        }
        value
    };
    if script_failed {
        messages.push("部分脚本执行失败，请查看本地脚本状态。".to_owned());
    }
    if page_reload {
        payload["reload_mode"] = json!("page");
        messages.push("已请求刷新 Codex 页面以安全重载旧脚本。".to_owned());
    }
    if messages.is_empty() {
        return ok("用户脚本已热重载。", payload);
    }
    let status = if hard_error || script_failed {
        "failed"
    } else if timed_out {
        "warning"
    } else {
        "ok"
    };
    CommandResult { status: status.to_owned(), message: messages.join("\n"), payload }
}

fn with_extension_sync(mut result: CommandResult<SettingsPayload>, report: Value) -> CommandResult<SettingsPayload> {
    if let Some(error) = report["error"].as_str() {
        result.payload.user_scripts["sync_error"] = json!(error);
        if result.status == "ok" {
            result.status = "warning".to_owned();
        }
        result.message.push_str(&format!("资源同步未完成：{error}。修复后请热重载拓展重试。"));
    }
    result
}

#[tauri::command]
pub async fn reload_user_scripts() -> CommandResult<SettingsPayload> {
    let manager = default_user_script_manager();
    // 手动改过拓展文件后热重载：顺带让 Codex 钩子条目与拓展声明一致。
    let report = codex_plus_core::extension_hooks::sync_default(&manager);
    let ports = match user_script_debug_ports().await {
        Ok(ports) => ports,
        Err(error) => return with_extension_sync(
            failed(&format!("用户脚本热重载失败：{error}"), fallback_settings_payload()), report,
        ),
    };
    let mut results = Vec::new();
    for port in ports {
        results.push((port, codex_plus_core::user_scripts::reload_live_scripts(port, &manager).await));
    }
    let result = summarize_user_script_reload(results, user_script_inventory);
    with_extension_sync(CommandResult {
        status: result.status,
        message: result.message,
        payload: settings_with_user_scripts(result.payload),
    }, report)
}

#[tauri::command]
pub async fn install_market_script(id: String) -> CommandResult<ScriptMarketPayload> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return failed(
            "脚本 id 不能为空。",
            failed_script_market_payload("脚本 id 不能为空。"),
        );
    }
    let manifest =
        match script_market::fetch_market_manifest(script_market::DEFAULT_MARKET_INDEX_URL).await {
            Ok(manifest) => manifest,
            Err(error) => {
                return failed(
                    &format!("脚本市场加载失败：{error:#}"),
                    failed_script_market_payload(&format!("脚本市场加载失败：{error:#}")),
                );
            }
        };
    let Some(script) = manifest.scripts.iter().find(|script| script.id == trimmed) else {
        return failed(
            "市场清单中未找到该脚本。",
            script_market_payload_from_manifest(&manifest, "failed", "市场清单中未找到该脚本。"),
        );
    };
    let manager = default_user_script_manager();
    match script_market::install_market_script(&manager, script).await {
        Ok(()) => ok(
            "脚本已安装。",
            script_market_payload_from_manifest(&manifest, "ok", "脚本已安装。"),
        ),
        Err(error) => failed(
            &format!("安装脚本失败：{error:#}"),
            script_market_payload_from_manifest(
                &manifest,
                "failed",
                &format!("安装脚本失败：{error:#}"),
            ),
        ),
    }
}

#[tauri::command(async)]
pub fn set_user_scripts_enabled(enabled: bool, host: Option<String>) -> CommandResult<SettingsPayload> {
    let claude = match host.as_deref() {
        None | Some("codex") => false,
        Some("claude") => true,
        Some(_) => return failed("不支持的拓展宿主。", fallback_settings_payload()),
    };
    let manager = default_user_script_manager();
    let result = if claude {
        manager.set_claude_extensions_enabled(enabled)
    } else {
        manager.set_global_enabled(enabled).map(|_| ())
    };
    let report = if !claude && result.is_ok() {
        codex_plus_core::extension_hooks::sync_default(&manager)
    } else {
        Value::Null
    };
    // Claude 页面里的拓展脚本跟着两个总开关走：重新生成注入计划，刷新 Claude 页面就按新的来。
    codex_plus_core::claude_localization::refresh_page_injection();
    let response = match result {
        Ok(_) => settings_payload(
            if claude && enabled {
                "Claude Desktop 拓展已开启：页面里的脚本刷新 Claude 页面后生效，Code 会话里的按钮和工具重新启动 Claude 后加载。"
            } else if claude {
                "Claude Desktop 拓展已关闭，刷新 Claude 页面后生效。"
            } else if enabled {
                "本地拓展整体已开启。"
            } else {
                "本地拓展整体已关闭。"
            },
            "本地拓展整体开关设置失败",
        ),
        Err(error) => failed(
            &format!("本地拓展整体开关设置失败：{error}"),
            fallback_settings_payload(),
        ),
    };
    with_extension_sync(response, report)
}

/// 记下管理器的启动引导已经出现过（#2902）：页面本地存储之外再在设置文件里留个记号，本地存储丢了也不会重复弹。
/// 这个字段原来记的是使用模式（已取消，所有功能始终显示），所以取值还是那三个模式名，前端现在只写 "all"、只看非空。
#[tauri::command]
pub fn set_manager_agent_focus(mode: String) -> CommandResult<SettingsPayload> {
    let mode = mode.trim();
    if !matches!(mode, "codex" | "enhance" | "all") {
        return failed(&format!("未知的使用模式：{mode}"), fallback_settings_payload());
    }
    match SettingsStore::default().update(serde_json::json!({ "managerAgentFocus": mode })) {
        Ok(_) => settings_payload("已记下使用模式。", "记下使用模式失败"),
        Err(error) => failed(&format!("记下使用模式失败：{error}"), fallback_settings_payload()),
    }
}

/// 切换侧栏聚焦的 Agent（纯 UI 状态）：仅增量更新 settings.json 的 `activeTool`，
/// 不重传整份 `relayProfiles`，避免无关的旧供应商快照阻断侧栏切换并刷爆日志（#3930）。
#[tauri::command]
pub fn set_active_tool(tool_id: String) -> CommandResult<SettingsPayload> {
    let tool_id = tool_id.trim();
    if tool_id.is_empty() {
        return failed("无效的工具标识。", fallback_settings_payload());
    }
    let parsed = codex_plus_core::tools::ToolId::parse(tool_id);
    match SettingsStore::default().update(serde_json::json!({ "activeTool": parsed })) {
        Ok(_) => settings_payload("已切换工具。", "切换工具失败"),
        Err(error) => failed(
            &format!("切换工具失败：{error:#}"),
            fallback_settings_payload(),
        ),
    }
}

#[tauri::command]
pub fn set_user_scripts_skip_next_start(skip: bool) -> CommandResult<SettingsPayload> {
    let manager = default_user_script_manager();
    match manager.set_skip_next_start(skip) {
        Ok(_) => settings_payload(
            if skip {
                "下次启动将跳过本地拓展。"
            } else {
                "已取消下次启动跳过本地拓展。"
            },
            "设置下次启动安全模式失败",
        ),
        Err(error) => failed(
            &format!("设置下次启动安全模式失败：{error}"),
            fallback_settings_payload(),
        ),
    }
}

/// 拓展的管理器面板（codexpp.json 的 `manager.page`）或设置页（`settings.page`，`kind` 为 "settings"）：
/// 设置页在拓展停用时也能打开。新版前端预留独立文档，旧调用仍可取得原始 HTML。
#[tauri::command]
pub(crate) fn extension_manager_page(
    key: String,
    kind: Option<String>,
    document: Option<crate::extension_panel::PanelInit>,
    documents: tauri::State<'_, crate::extension_panel::PanelDocuments>,
) -> Result<Value, String> {
    let manager = default_user_script_manager();
    let page = if kind.as_deref() == Some("settings") {
        manager.extension_settings_page(key.trim())
    } else {
        manager.extension_manager_page(key.trim())
    };
    let (title, html) = page.map_err(|error| format!("{error:#}"))?;
    if let Some(document) = document {
        documents.prepare(document, &html)?;
        return Ok(serde_json::json!({ "title": title }));
    }
    Ok(serde_json::json!({ "title": title, "html": html }))
}

/// 管理器面板的 `codexPlusManager.asset(path)`：只读本拓展包 assets/ 里的资源（设置页在拓展停用时也能取）。
#[tauri::command]
pub fn extension_manager_asset(key: String, path: String, kind: Option<String>) -> Result<String, String> {
    default_user_script_manager()
        .extension_asset_for(key.trim(), &path, kind.as_deref() != Some("settings"))
        .map_err(|error| format!("{error:#}"))
}
/// 设置页 / 管理器面板的 `codexPlusManager.call(route, payload)`：只认开放给拓展页面、且本拓展清单声明过的数据路由。
#[tauri::command]
pub async fn extension_page_call(key: String, route: String, payload: Value) -> Result<Value, String> {
    default_user_script_manager()
        .extension_page_route(key.trim(), route.trim(), &payload)
        .await
        .map_err(|error| format!("{error:#}"))
}

/// 新增管理器公共数据出口：后端复核声明、逐字段投影，不转发任意命令或内部配置。
#[tauri::command]
pub async fn extension_manager_data(key: String, name: String, params: Option<Value>) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        default_user_script_manager().authorize_manager_data(key.trim(), &name)
            .map_err(|_| "拓展未启用、清单无效或未声明这项管理器数据".to_string())?;
        let params = params.unwrap_or(Value::Null);
        let read = || -> anyhow::Result<Value> {
            use codex_plus_core::{extension_manager_data as public, gateway};
            match name.as_str() {
                "gatewayProviders" | "gatewayRouting" | "gatewayHealth" | "gatewayQuota" => {
                    let gateway = gateway::store::GatewayStore::default().load()?;
                    Ok(match name.as_str() {
                        "gatewayProviders" => public::gateway_providers(&gateway),
                        "gatewayRouting" => public::gateway_routing(&gateway),
                        "gatewayHealth" => public::gateway_health(&gateway, &gateway::key_pool::snapshot(std::time::Instant::now()), &gateway::speed::snapshot(), &gateway::activity::snapshot()),
                        _ => public::gateway_quota(&gateway, gateway::quota::get),
                    })
                }
                "installedSkills" => Ok(public::installed_skills(&default_skills_manager()?.try_local_inventory()?)),
                "installedPlugins" => codex_plus_core::plugin_market::installed_summary(&codex_plus_core::codex_home::default_codex_home_dir()),
                "agentCollaboration" => {
                    let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(50).clamp(1, 200) as usize;
                    codex_plus_core::agent_collaboration::Store::default().extension_summary(limit)
                }
                _ => anyhow::bail!("未开放的数据源"),
            }
        };
        // 不把底层错误中的配置路径、上游响应或原始文件内容带进 iframe。
        read().map_err(|_| "无法读取管理器数据".to_string())
    }).await.map_err(|_| "管理器数据读取任务失败".to_string())?
}

/// 管理器面板的 `codexPlusManager.backend.call(method, params)`：只调本拓展自己的常驻后台。
#[tauri::command]
pub async fn extension_manager_backend_call(key: String, method: String, params: Value) -> Result<Value, String> {
    let manager = default_user_script_manager();
    codex_plus_core::extension_backend::call(
        &manager,
        key.trim(),
        method.trim(),
        params,
        std::time::Duration::from_secs(30),
        Some("manager"),
    )
    .await
    .map_err(|error| format!("{error:#}"))
}

/// 保存拓展包的配置（清单 config 里声明的项）。页面侧要热重载后才读到新值，由前端随后触发。
/// `merge`：只覆盖给出的项、其余已存的值保留。拓展自己的面板调 `codexPlusManager.config.set(values)` 时用，
/// 它常常只传改动的那一项；设置表单提交的是整份，照旧整份替换。
#[tauri::command(async)]
pub fn set_extension_config(key: String, values: serde_json::Map<String, Value>, merge: Option<bool>) -> CommandResult<SettingsPayload> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return failed("拓展 key 不能为空。", fallback_settings_payload());
    }
    let manager = default_user_script_manager();
    let saved = if merge.unwrap_or(false) {
        manager.update_extension_config(trimmed, &values)
    } else {
        manager.set_extension_config(trimmed, &values)
    };
    // 配置也给 Claude 页面里的拓展脚本和它的后台用：注入计划跟着换。
    codex_plus_core::claude_localization::refresh_page_injection();
    match saved {
        Ok(_) => {
            let report = codex_plus_core::extension_hooks::sync_default(&manager);
            with_extension_sync(settings_payload("拓展配置已保存。", "拓展配置保存失败"), report)
        }
        Err(error) => failed(&format!("拓展配置保存失败：{error:#}"), fallback_settings_payload()),
    }
}

/// 保存配置后先试着在 Codex 页面里原地生效（拓展用 ctx.onConfigUpdate 接住时不必热重载）。返回 "applied" 或 "reload"。
#[tauri::command]
pub async fn update_extension_config_live(key: String) -> Result<String, String> {
    let ports = user_script_debug_ports().await.map_err(|error| error.to_string())?;
    let manager = default_user_script_manager();
    if ports.is_empty() {
        return Ok("reload".to_string());
    }
    for port in ports {
        let result = codex_plus_core::user_scripts::update_live_config(port, &manager, key.trim())
            .await.map_err(|error| error.to_string())?;
        if result != "applied" {
            return Ok("reload".to_string());
        }
    }
    Ok("applied".to_string())
}

#[tauri::command(async)]
pub fn set_user_script_enabled(key: String, enabled: bool, host: Option<String>) -> CommandResult<SettingsPayload> {
    let claude = match host.as_deref() {
        None | Some("codex") => false,
        Some("claude") => true,
        Some(_) => return failed("不支持的拓展宿主。", fallback_settings_payload()),
    };
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return failed("脚本 key 不能为空。", fallback_settings_payload());
    }
    let manager = default_user_script_manager();
    let result = if claude {
        manager.set_claude_script_enabled(trimmed, enabled)
    } else {
        manager.set_script_enabled(trimmed, enabled)
    };
    let report = if !claude && result.is_ok() {
        codex_plus_core::extension_hooks::sync_default(&manager)
    } else {
        Value::Null
    };
    codex_plus_core::claude_localization::refresh_page_injection();
    let response = match result {
        Ok(_) => settings_payload(
            if claude && enabled {
                "Claude Desktop 拓展已启用：页面里的脚本刷新 Claude 页面后生效，Code 会话里的按钮和工具重新启动 Claude 后加载。"
            } else if claude {
                "Claude Desktop 拓展已停用，刷新 Claude 页面后生效。"
            } else if enabled {
                "脚本已启用。"
            } else {
                "脚本已禁用。"
            },
            "脚本启停失败",
        ),
        Err(error) => failed(
            &format!("脚本启停失败：{error}"),
            fallback_settings_payload(),
        ),
    };
    with_extension_sync(response, report)
}

#[tauri::command(async)]
pub fn delete_user_script(key: String) -> CommandResult<SettingsPayload> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return failed("脚本 key 不能为空。", fallback_settings_payload());
    }
    let manager = default_user_script_manager();
    let result = manager.delete_user_script(trimmed);
    codex_plus_core::claude_localization::refresh_page_injection();
    match result {
        Ok(_) => {
            let report = codex_plus_core::extension_hooks::sync_default(&manager);
            with_extension_sync(settings_payload("脚本已删除。", "脚本删除失败"), report)
        }
        Err(error) => failed(
            &format!("脚本删除失败：{error}"),
            fallback_settings_payload(),
        ),
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillCatalogPayload {
    pub catalog: Vec<codex_plus_core::skills::RemoteSkill>,
    pub repos: Vec<codex_plus_core::skills::SkillRepo>,
    pub repo_errors: Vec<String>,
    pub repo_counts: std::collections::BTreeMap<String, usize>,
}

/// 发现只发布仓库快照，不重新扫描本地安装和备份，也不携带可能过期的开关状态。
///
/// 单个仓库失败（限流、网络、仓库删了）不影响其它仓库，错误单独收集回前端。
#[tauri::command]
pub async fn refresh_skill_catalog() -> Result<CommandResult<SkillCatalogPayload>, String> {
    let manager = default_skills_manager().map_err(|error| format!("{error:#}"))?;
    let repos = manager.list_repos();
    let mut repo_errors = Vec::new();

    for repo in repos.iter().filter(|repo| repo.enabled) {
        let (guard, snapshot) = {
            let _guard = skills_repo_coordination();
            let Ok(guard) = manager.capture_repo_guard(&repo.key()) else {
                continue;
            };
            if guard.repo != *repo || !guard.repo.enabled {
                continue;
            }
            (guard, repo_skill_cache_snapshot(&repo.key()))
        };
        match codex_plus_core::skills::resolve_repo_skills(repo.clone(), &snapshot.skills).await {
            Ok((resolved, skills)) => {
                let _coordination = skills_repo_coordination();
                if !manager.repo_guard_is_current(&guard).unwrap_or(false) {
                    continue;
                }
                if resolved.key() != repo.key() {
                    match manager.save_resolved_repo_if_unchanged(&guard, resolved.clone()) {
                        Ok(true) => {
                            forget_repo_skills(&repo.key());
                            store_repo_skills(&resolved.key(), &skills);
                        }
                        Ok(false) => continue,
                        Err(error) => {
                            repo_errors.push(format!("{}/{}：{error:#}", repo.owner, repo.name));
                        }
                    }
                } else {
                    store_repo_skills_if_current(&resolved.key(), &skills, &snapshot);
                }
            }
            Err(error) => {
                let _coordination = skills_repo_coordination();
                if manager.repo_guard_is_current(&guard).unwrap_or(false) {
                    repo_errors.push(format!("{}/{}：{error:#}", repo.owner, repo.name));
                }
            }
        }
    }

    let message = if repo_errors.is_empty() {
        "Skills 列表已刷新。".to_string()
    } else {
        format!("Skills 列表已刷新，{} 个仓库拉取失败。", repo_errors.len())
    };
    tauri::async_runtime::spawn_blocking(move || {
        let repos = manager.list_repos();
        let cache = repo_skill_cache().lock().unwrap_or_else(|e| e.into_inner());
        let mut catalog = Vec::new();
        let mut repo_counts = std::collections::BTreeMap::new();
        for repo in &repos {
            let key = repo.key();
            if let Some(skills) = cache.entries.get(&key) {
                repo_counts.insert(key, skills.len());
                catalog.extend(skills.values().cloned());
            }
        }
        let payload = SkillCatalogPayload { catalog, repos, repo_errors, repo_counts };
        if payload.repo_errors.is_empty() {
            ok(&message, payload)
        } else {
            failed(&message, payload)
        }
    }).await.map_err(|error| format!("读取 Skill 目录失败：{error}"))
}

/// 只读本地状态，不联网。切到 Skills 页时先用它把已装的列出来。
#[tauri::command]
pub async fn list_installed_skills(
    initial_only: Option<bool>,
    id: Option<String>,
    include_backups: Option<bool>,
) -> Result<CommandResult<SkillsPayload>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let manager = default_skills_manager().map_err(|error| format!("{error:#}"))?;
        let payload = if let Some(id) = id.as_deref() {
            collect_skills_payload(&manager, Some(&all_cached_repo_skills()), Vec::new(), Some(id), include_backups == Some(true))
        } else if initial_only == Some(true) {
            skills_payload(&manager, None, Vec::new())
        } else {
            current_skills_payload(&manager)
        };
        Ok(if payload.inventory_ok {
            ok("已加载本地 Skills。", payload)
        } else {
            failed(&format!("读取本地 Skills 失败：{}", payload.repo_errors.join("；")), payload)
        })
    }).await.map_err(|error| format!("读取本地 Skills 失败：{error}"))?
}

#[tauri::command]
pub async fn list_skill_file_times(id: String, root_kind: String, backup_id: Option<String>) -> Result<Vec<codex_plus_core::skills::SkillFileTime>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        default_skills_manager().and_then(|manager| manager.skill_file_times(&id, &root_kind, backup_id.as_deref()))
            .map_err(|error| format!("读取 Skill 文件时间失败：{error:#}"))
    }).await.map_err(|error| format!("读取 Skill 文件时间失败：{error}"))?
}

async fn resolve_skill_repo_for_operation(
    manager: &codex_plus_core::skills::SkillsManager,
    repo_key: &str,
) -> anyhow::Result<Vec<codex_plus_core::skills::RemoteSkill>> {
    let (guard, snapshot) = {
        let _coordination = skills_repo_coordination();
        (manager.capture_repo_guard(repo_key)?, repo_skill_cache_snapshot(repo_key))
    };
    let (resolved, skills) =
        codex_plus_core::skills::resolve_repo_skills(guard.repo.clone(), &snapshot.skills).await?;
    anyhow::ensure!(resolved.key() == repo_key, "仓库分支已变化，请先重新检查仓库");
    let _coordination = skills_repo_coordination();
    anyhow::ensure!(manager.repo_guard_is_current(&guard)?, "仓库在检查期间已改变，请重试");
    store_repo_skills_if_current(repo_key, &skills, &snapshot);
    Ok(skills)
}

#[tauri::command]
pub async fn find_skill_repository_matches(
    repo_key: String,
    id: Option<String>,
    local_path: Option<String>,
    just_saved: Option<bool>,
) -> CommandResult<codex_plus_core::skills::SkillRepositoryMatchPreview> {
    let result = async {
        let manager = default_skills_manager()?;
        // 新增仓库时已验证并发布过完整目录。只在这一次预览复用，提交关联仍重新验证。
        let skills = if just_saved == Some(true) {
            repo_skill_cache_snapshot(&repo_key).skills.into_values().collect()
        } else {
            resolve_skill_repo_for_operation(&manager, &repo_key).await?
        };
        let repo = manager.list_repos().into_iter().find(|repo| repo.key() == repo_key)
            .ok_or_else(|| anyhow::anyhow!("仓库已不存在"))?;
        tauri::async_runtime::spawn_blocking(move || {
            match (id.as_deref(), local_path.as_deref()) {
                (Some(id), Some(path)) => manager.preview_repository_matches_for_instance(
                    &repo, &skills, id, std::path::Path::new(path),
                ),
                (None, Some(_)) => anyhow::bail!("选择安装位置时必须指定 Skill"),
                (_, None) => manager.preview_repository_matches(&repo, &skills, id.as_deref()),
            }
        }).await?
    }.await;
    match result {
        Ok(preview) => ok("来源候选已检查，请确认后关联。", preview),
        Err(error) => failed(
            &format!("匹配 Skill 来源失败：{error:#}"),
            codex_plus_core::skills::SkillRepositoryMatchPreview::default(),
        ),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillRepositoryApplyPayload {
    #[serde(flatten)]
    skills: SkillsPayload,
    applied: Vec<codex_plus_core::skills::SkillRepositoryMatchApplied>,
    errors: Vec<String>,
}

#[tauri::command]
pub async fn apply_skill_repository_matches(
    selections: Vec<codex_plus_core::skills::SkillRepositoryMatchSelection>,
) -> Result<CommandResult<SkillRepositoryApplyPayload>, String> {
    let manager = default_skills_manager().map_err(|error| format!("{error:#}"))?;
    let keys: std::collections::BTreeSet<_> = selections.iter()
        .map(|selection| selection.repo_key.clone()).collect();
    let mut remote = Vec::new();
    let mut errors = Vec::new();
    let mut available = std::collections::BTreeSet::new();
    for key in keys {
        match resolve_skill_repo_for_operation(&manager, &key).await {
            Ok(skills) => {
                available.insert(key);
                remote.extend(skills);
            }
            Err(error) => errors.push(format!("{key}：{error:#}")),
        }
    }
    let valid: Vec<_> = selections.into_iter()
        .filter(|selection| available.contains(&selection.repo_key)).collect();
    tauri::async_runtime::spawn_blocking(move || {
        let applied = match manager.apply_repository_matches(&valid, &remote) {
            Ok(outcome) => {
                errors.extend(outcome.errors);
                outcome.applied
            }
            Err(error) => {
                errors.push(format!("{error:#}"));
                Vec::new()
            }
        };
        let payload = SkillRepositoryApplyPayload {
            skills: current_skills_payload(&manager),
            applied,
            errors,
        };
        if payload.errors.is_empty() {
            ok("已关联所选来源，更新方式未改变。", payload)
        } else {
            failed(&format!("部分来源未关联：{}", payload.errors.join("；")), payload)
        }
    }).await.map_err(|error| format!("关联 Skill 来源失败：{error}"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSourceEvidencePayload {
    evidence: Vec<codex_plus_core::skills::SkillSourceEvidence>,
}

#[tauri::command]
pub async fn discover_skill_source_evidence(id: String, local_path: Option<String>) -> Result<CommandResult<SkillSourceEvidencePayload>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let evidence = default_skills_manager().and_then(|manager| match local_path.as_deref() {
            Some(path) => manager.discover_skill_source_evidence_for_instance(id.trim(), std::path::Path::new(path)),
            None => manager.discover_skill_source_evidence(id.trim()),
        });
        match evidence {
            Ok(evidence) => ok("已检查本地来源线索。", SkillSourceEvidencePayload { evidence }),
            Err(error) => failed(
                &format!("检查来源线索失败：{error:#}"),
                SkillSourceEvidencePayload { evidence: Vec::new() },
            ),
        }
    }).await.map_err(|error| format!("检查来源线索失败：{error}"))
}

#[tauri::command]
pub async fn preview_skill_duplicates() -> Result<CommandResult<codex_plus_core::skills::SkillDuplicatePreview>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        match default_skills_manager().and_then(|manager| manager.preview_skill_duplicates()) {
            Ok(preview) => ok("重复副本已检查。", preview),
            Err(error) => failed(
                &format!("检查重复副本失败：{error:#}"),
                codex_plus_core::skills::SkillDuplicatePreview {
                    preview_id: String::new(),
                    candidates: Vec::new(),
                },
            ),
        }
    }).await.map_err(|error| format!("检查重复副本失败：{error}"))
}

#[tauri::command]
pub async fn archive_skill_duplicate(preview_id: String, id: String, kind: Option<String>) -> Result<CommandResult<SkillsPayload>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let manager = match default_skills_manager() {
            Ok(manager) => manager,
            Err(error) => return failed(&format!("{error:#}"), SkillsPayload::default()),
        };
        let result = match kind.as_deref() {
            None | Some("shared") => manager.archive_skill_duplicate(&preview_id, &id),
            Some("source") => manager.archive_skill_managed_source(&preview_id, &id),
            Some(_) => Err(anyhow::anyhow!("未知的重复副本类型")),
        };
        match result {
            Ok(_) => ok("重复副本已归档，可恢复至原位置。", current_skills_payload(&manager)),
            Err(error) => failed(&format!("归档重复副本失败：{error:#}"), current_skills_payload(&manager)),
        }
    }).await.map_err(|error| format!("归档重复副本失败：{error}"))
}

#[tauri::command]
pub async fn preview_skill_in_place_update(
    id: String,
    repo_key: String,
    local_path: Option<String>,
) -> CommandResult<codex_plus_core::skills::SkillInPlaceUpdatePreview> {
    let result = async {
        let (manager, id, local_path, repo_path, guard, snapshot) = tauri::async_runtime::spawn_blocking(move || {
            let manager = default_skills_manager()?;
            let local_path = local_path.map(PathBuf::from);
            let repo_path = manager.in_place_update_repo_path(&id, local_path.as_deref(), &repo_key)?;
            let _coordination = skills_repo_coordination();
            let guard = manager.capture_repo_guard(&repo_key)?;
            let normalized = codex_plus_core::skills::normalize_repo(guard.repo.clone())?;
            anyhow::ensure!(normalized.key() == repo_key, "仓库配置已变化，请先重新检查仓库");
            Ok::<_, anyhow::Error>((manager, id, local_path, repo_path, guard, repo_skill_cache_snapshot(&repo_key)))
        }).await??;
        // 预览本就需要压缩包；直接从同一份内容读取目录与版本，避免先查整棵树、再抓取逐个清单。
        let zip = codex_plus_core::skills::download_repo_zip(&guard.repo).await?;
        tauri::async_runtime::spawn_blocking(move || {
            let skills = codex_plus_core::skills::parse_skills_from_zip(&guard.repo, &zip, &snapshot.skills)?;
            {
                let _coordination = skills_repo_coordination();
                anyhow::ensure!(manager.repo_guard_is_current(&guard)?, "仓库在检查期间已改变，请重试");
                store_repo_skills_if_current(&guard.repo.key(), &skills, &snapshot);
            }
            let remote = skills.into_iter().find(|skill| skill.repo_path == repo_path)
                .ok_or_else(|| anyhow::anyhow!("仓库中已找不到该 Skill 路径"))?;
            match local_path {
                Some(path) => manager.preview_skill_in_place_update_for_instance(&id, &path, remote, zip),
                None => manager.preview_skill_in_place_update(&id, remote, zip),
            }
        }).await?
    }.await;
    match result {
        Ok(preview) => ok("请检查原目录及更新版本。", preview),
        Err(error) => failed(
            &format!("预览原位更新失败：{error:#}"),
            codex_plus_core::skills::SkillInPlaceUpdatePreview::default(),
        ),
    }
}

#[tauri::command]
pub fn discard_skill_in_place_update_preview(preview_id: String) {
    codex_plus_core::skills::SkillsManager::discard_in_place_update_preview(&preview_id);
}

#[tauri::command]
pub async fn execute_skill_in_place_update(
    preview_id: String,
    allow_local_changes: Option<bool>,
    scoped: Option<bool>,
) -> Result<CommandResult<SkillsPayload>, String> {
    static EXECUTING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let (manager, revision) = tauri::async_runtime::spawn_blocking(skill_update_manager)
        .await.map_err(|error| format!("初始化 Skill 管理器失败：{error}"))?
        .map_err(|error| format!("{error:#}"))?;
    let mut scoped_id = None;
    let result = async {
        let permit = EXECUTING.try_acquire().map_err(|_| anyhow::anyhow!("已有 4 个更新在执行，请稍后重试"))?;
        let worker = manager.clone();
        let (expected, update) = tauri::async_runtime::spawn_blocking(move ||
            worker.take_in_place_update_preview(&preview_id)
        ).await??;
        if scoped == Some(true) { scoped_id = Some(update.local_id().to_owned()); }
        let observed = resolve_skill_repo_for_operation(&manager, &expected.repo_key).await?
            .into_iter().find(|skill| skill.repo_path == expected.repo_path)
            .ok_or_else(|| anyhow::anyhow!("预览后仓库中已找不到该 Skill，请重新预览"))?;
        let worker = manager.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let _permit = permit;
            with_current_skill_paths(&worker, revision, |current| {
                current.execute_claimed_skill_update(update, &observed, allow_local_changes == Some(true))
            })
        }).await.map_err(|error| anyhow::anyhow!("原位更新任务失败：{error}"))??;
        Ok::<_, anyhow::Error>(())
    }.await;
    let payload = tauri::async_runtime::spawn_blocking(move || refreshed_skill_write_payload(scoped_id.as_deref()))
        .await.map_err(|error| format!("读取更新后的 Skill 列表失败：{error}"))??;
    Ok(match result {
        Ok(()) => ok("Skill 已原位更新，原版本已备份。", payload),
        Err(error) => failed(&format!("原位更新失败：{error:#}"), payload),
    })
}

/// 导入 cc-switch 已安装的 Skills。cc-switch 的 Skill 文件位于
/// `%USERPROFILE%/.cc-switch/skills/<id>/SKILL.md`，不在其 SQLite 数据库中。
#[tauri::command]
pub fn import_ccs_skills() -> CommandResult<SkillsPayload> {
    let manager = match default_skills_manager() {
        Ok(manager) => manager,
        Err(error) => return failed(&format!("{error:#}"), SkillsPayload::default()),
    };
    let root = codex_plus_core::ccs_import::default_ccs_skills_dir();
    let Ok(dir) = std::fs::read_dir(&root) else {
        return failed(
            &format!("未找到 cc-switch Skills 目录：{}", root.display()),
            current_skills_payload(&manager),
        );
    };
    let mut imported = 0usize;
    let mut errors = Vec::new();
    for entry in dir.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(id) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        match manager.import_from_directory(&id, &path) {
            Ok(_) => imported += 1,
            Err(error) => errors.push(format!("{id}：{error}")),
        }
    }
    let payload = current_skills_payload(&manager);
    if errors.is_empty() {
        ok(
            &format!("已从 cc-switch 导入 {imported} 个 Skill。"),
            payload,
        )
    } else {
        failed(
            &format!(
                "已从 cc-switch 导入 {imported} 个 Skill，{} 个失败：{}",
                errors.len(),
                errors.join("；")
            ),
            payload,
        )
    }
}

/// 从用户选择的本地目录导入 Skills（#511）。选中的目录本身含 `SKILL.md` 时导入这一个；
/// 否则把它当作一组 Skills 的父目录，导入其中含 `SKILL.md` 的子目录。导入是复制，默认停用。
#[tauri::command]
pub async fn import_local_skills(path: String) -> CommandResult<SkillsPayload> {
    tauri::async_runtime::spawn_blocking(move || import_local_skills_blocking(&path))
        .await
        .unwrap_or_else(|error| {
            failed(
                &format!("本地导入 Skill 失败：{error}"),
                SkillsPayload::default(),
            )
        })
}

fn import_local_skills_blocking(path: &str) -> CommandResult<SkillsPayload> {
    let manager = match default_skills_manager() {
        Ok(manager) => manager,
        Err(error) => return failed(&format!("{error:#}"), SkillsPayload::default()),
    };
    let dir = std::path::PathBuf::from(path.trim());
    let candidates = match codex_plus_core::skills::local_skill_import_candidates(&dir) {
        Ok(candidates) => candidates,
        Err(error) => {
            return failed(
                &format!("本地导入 Skill 失败：{error}"),
                current_skills_payload(&manager),
            );
        }
    };
    let mut imported = 0usize;
    let mut errors = Vec::new();
    for (id, path) in candidates {
        match manager.import_from_local_directory(&id, &path) {
            Ok(_) => imported += 1,
            Err(error) => errors.push(format!("{id}：{error:#}")),
        }
    }
    let payload = current_skills_payload(&manager);
    if errors.is_empty() {
        ok(
            &format!("已从本地导入 {imported} 个 Skill，默认停用，可在列表中勾选启用。"),
            payload,
        )
    } else {
        failed(
            &format!(
                "已从本地导入 {imported} 个 Skill，{} 个失败：{}",
                errors.len(),
                errors.join("；")
            ),
            payload,
        )
    }
}

/// 把选中的 Skill 连同分组、各 Agent 的启用状态导出成迁移包（#2852）。
#[tauri::command]
pub async fn export_skill_bundle(
    path: String,
    skills: Vec<codex_plus_core::skills::SkillBundleSelection>,
    groups: Vec<String>,
    versions: Option<BTreeMap<String, codex_plus_core::skills::SkillBundleVersionChoice>>,
) -> CommandResult<codex_plus_core::skills::SkillBundleExport> {
    tauri::async_runtime::spawn_blocking(move || {
        let destination = std::path::PathBuf::from(path.trim());
        match default_skills_manager().and_then(|manager| {
            manager.export_skill_bundle_with_versions(&skills, &groups, &destination, &versions.unwrap_or_default())
        }) {
            Ok(outcome) if outcome.errors.is_empty() => ok(
                &format!("已导出 {} 个 Skill：{}", outcome.exported.len(), destination.display()),
                outcome,
            ),
            Ok(outcome) => failed(
                &format!(
                    "已导出 {} 个 Skill，{} 个未导出：{}",
                    outcome.exported.len(),
                    outcome.errors.len(),
                    outcome.errors.join("；")
                ),
                outcome,
            ),
            Err(error) => failed(&format!("导出 Skill 迁移包失败：{error:#}"), Default::default()),
        }
    })
    .await
    .unwrap_or_else(|error| failed(&format!("导出 Skill 迁移包失败：{error}"), Default::default()))
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillBundleImportPayload {
    #[serde(flatten)]
    skills: SkillsPayload,
    bundle: codex_plus_core::skills::SkillBundleImport,
}

/// 导入 Skill 迁移包（#2852）。本机已有的同名 Skill 不覆盖文件；分组由界面按返回的清单恢复。
#[tauri::command]
pub async fn import_skill_bundle(path: String) -> CommandResult<SkillBundleImportPayload> {
    tauri::async_runtime::spawn_blocking(move || {
        let manager = match default_skills_manager() {
            Ok(manager) => manager,
            Err(error) => return failed(&format!("{error:#}"), SkillBundleImportPayload::default()),
        };
        let result = manager.import_skill_bundle(std::path::Path::new(path.trim()));
        let skills = current_skills_payload(&manager);
        match result {
            Ok(bundle) => {
                let summary = format!(
                    "已导入 {} 个 Skill，{} 个本机已有（未覆盖文件）",
                    bundle.imported.len(),
                    bundle.existing.len()
                );
                if bundle.errors.is_empty() {
                    ok(&format!("{summary}。"), SkillBundleImportPayload { skills, bundle })
                } else {
                    let message = format!("{summary}；{} 项失败：{}", bundle.errors.len(), bundle.errors.join("；"));
                    failed(&message, SkillBundleImportPayload { skills, bundle })
                }
            }
            Err(error) => failed(
                &format!("导入 Skill 迁移包失败：{error:#}"),
                SkillBundleImportPayload { skills, bundle: Default::default() },
            ),
        }
    })
    .await
    .unwrap_or_else(|error| {
        failed(
            &format!("导入 Skill 迁移包失败：{error}"),
            SkillBundleImportPayload::default(),
        )
    })
}

#[tauri::command]
pub async fn install_skill(repo_key: String, id: String, scoped: Option<bool>) -> Result<CommandResult<SkillsPayload>, String> {
    install_or_update_skill(repo_key, id, "Skill 已安装。", "安装 Skill 失败", true, scoped == Some(true)).await
}

#[tauri::command]
pub async fn update_skill(repo_key: String, id: String, scoped: Option<bool>) -> Result<CommandResult<SkillsPayload>, String> {
    install_or_update_skill(repo_key, id, "Skill 已更新。", "更新 Skill 失败", false, scoped == Some(true)).await
}

fn skill_install_failure_message(failure_prefix: &str, error: &anyhow::Error) -> String {
    format!("{failure_prefix}：{error:#}")
}

async fn install_or_update_skill(
    repo_key: String,
    id: String,
    success_message: &str,
    failure_prefix: &str,
    install_only: bool,
    scoped: bool,
) -> Result<CommandResult<SkillsPayload>, String> {
    let (manager, revision) = tauri::async_runtime::spawn_blocking(skill_update_manager)
        .await.map_err(|error| format!("初始化 Skill 管理器失败：{error}"))?
        .map_err(|error| format!("{error:#}"))?;
    let result = async {
        anyhow::ensure!(codex_plus_core::skills::parse_repo_key(&repo_key).is_some(), "仓库标识无法解析（{repo_key}）。");
        let worker = manager.clone();
        let check_id = id.clone();
        let (guard, cache_snapshot) = tauri::async_runtime::spawn_blocking(move || {
            let guard = worker.capture_download_guard(&check_id, &repo_key, install_only)?;
            Ok::<_, anyhow::Error>((guard, repo_skill_cache_snapshot(&repo_key)))
        }).await??;
        let zip = codex_plus_core::skills::download_repo_zip(&guard.repo).await?;
        let worker = manager.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let skill = with_current_skill_paths(&worker, revision, |current| {
                current.install_downloaded_zip(&zip, &guard)
            })?;
            // 只发布已读取目标；不能用部分结果清空同仓库的其他 Skill。
            store_installed_skill_if_current(&skill, &cache_snapshot);
            Ok::<_, anyhow::Error>(())
        }).await?
    }.await;
    let payload = tauri::async_runtime::spawn_blocking(move || refreshed_skill_write_payload(scoped.then_some(id.as_str())))
        .await.map_err(|error| format!("读取操作后的 Skill 列表失败：{error}"))??;
    Ok(match result {
        Ok(()) => ok(success_message, payload),
        Err(error) => failed(&skill_install_failure_message(failure_prefix, &error), payload),
    })
}

#[tauri::command]
pub async fn set_skill_enabled(id: String, enabled: bool) -> Result<CommandResult<SkillsPayload>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let manager = match default_skills_manager() {
            Ok(manager) => manager,
            Err(error) => return failed(&format!("{error:#}"), SkillsPayload::default()),
        };
        match manager.set_enabled(id.trim(), enabled) {
            Ok(()) => ok(
                if enabled {
                    "Skill 已启用，下次对话生效。"
                } else {
                    "Skill 已停用。"
                },
                current_skills_payload(&manager),
            ),
            Err(error) => failed(
                &format!("Skill 启停失败：{error}"),
                current_skills_payload(&manager),
            ),
        }
    }).await.map_err(|error| format!("Skill 启停任务失败：{error}"))
}

#[tauri::command]
pub fn uninstall_skill(id: String) -> CommandResult<SkillsPayload> {
    let manager = match default_skills_manager() {
        Ok(manager) => manager,
        Err(error) => return failed(&format!("{error:#}"), SkillsPayload::default()),
    };
    match manager.uninstall(id.trim()) {
        Ok(_) => ok(
            "Skill 已卸载，源目录已备份，可随时恢复。",
            current_skills_payload(&manager),
        ),
        Err(error) => failed(
            &format!("卸载 Skill 失败：{error}"),
            current_skills_payload(&manager),
        ),
    }
}

#[tauri::command]
pub async fn list_skill_versions(id: String) -> Result<Vec<codex_plus_core::skills::LocalSkillVersion>, String> {
    tauri::async_runtime::spawn_blocking(move || default_skills_manager().and_then(|manager| manager.local_versions(&id)).map_err(|e| format!("{e:#}")))
        .await.map_err(|e| e.to_string())?
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SkillVersionAction {
    Backup { id: String, root: String, revision: String },
    RestoreTo { backup: String, root: String, revision: Option<String> },
    Unify { id: String, root: String, revisions: BTreeMap<String, String> },
    Separate { id: String, revisions: BTreeMap<String, String> },
    Archive { id: String, root: String, revision: String },
    Enable { id: String, root: String, revision: String, agent: String },
    Reconcile { id: String, root: String, revisions: BTreeMap<String, String> },
    SyncCopies { id: String, revisions: BTreeMap<String, String> },
    KeepLocal { id: String, revisions: BTreeMap<String, String> },
    Export { backup: String, directory: PathBuf },
}

#[tauri::command]
pub async fn manage_skill_version(action: SkillVersionAction) -> Result<CommandResult<SkillsPayload>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _paths = match codex_plus_core::management_agents::lock_paths() {
            Ok(lock) => lock,
            Err(error) => return failed(&format!("{error:#}"), SkillsPayload::default()),
        };
        let manager = match default_skills_manager() {
            Ok(manager) => manager,
            Err(error) => return failed(&format!("{error:#}"), SkillsPayload::default()),
        };
        let message = match &action {
            SkillVersionAction::Backup { .. } => "已创建 Skill 备份。",
            SkillVersionAction::RestoreTo { .. } => "已恢复到所选位置，备份仍保留。",
            SkillVersionAction::Unify { .. } => "已同步各位置的内容和更新来源。",
            SkillVersionAction::Separate { .. } => "各安装位置已独立管理。",
            _ => "Skill 版本操作已完成。",
        };
        let result = match action {
            SkillVersionAction::Backup { id, root, revision } => manager.backup_local_version(&id, &root, &revision),
            SkillVersionAction::RestoreTo { backup, root, revision } => manager.restore_skill_backup_to(&backup, &root, revision.as_deref()),
            SkillVersionAction::Unify { id, root, revisions } => manager.unify_local_versions(&id, &root, revisions),
            SkillVersionAction::Separate { id, revisions } => manager.separate_local_versions(&id, revisions),
            SkillVersionAction::Archive { id, root, revision } => manager.archive_local_version(&id, &root, &revision),
            SkillVersionAction::Enable { id, root, revision, agent } => manager.enable_local_version(&id, &root, &revision, &agent),
            SkillVersionAction::Reconcile { id, root, revisions } => manager.reconcile_managed_versions(&id, &root, revisions),
            SkillVersionAction::SyncCopies { id, revisions } => manager.sync_installed_copies(&id, revisions),
            SkillVersionAction::KeepLocal { id, revisions } => manager.keep_local_versions(&id, revisions),
            SkillVersionAction::Export { backup, directory } => manager.export_skill_backup(&backup, &directory),
        };
        let payload = current_skills_payload(&manager);
        match result { Ok(()) => ok(message, payload), Err(e) => failed(&format!("Skill 版本操作失败：{e:#}"), payload) }
    }).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn restore_skill_backup(backup_id: String) -> Result<CommandResult<SkillsPayload>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _paths = match codex_plus_core::management_agents::lock_paths() {
            Ok(lock) => lock,
            Err(error) => return failed(&format!("{error:#}"), SkillsPayload::default()),
        };
        let manager = match default_skills_manager() {
            Ok(manager) => manager,
            Err(error) => return failed(&format!("{error:#}"), SkillsPayload::default()),
        };
        match manager.restore_backup(backup_id.trim()) {
            Ok(_) => ok("Skill 已从备份恢复。", current_skills_payload(&manager)),
            Err(error) => failed(
                &format!("从备份恢复失败：{error:#}"),
                current_skills_payload(&manager),
            ),
        }
    }).await.map_err(|error| format!("从备份恢复失败：{error}"))
}

#[tauri::command]
pub async fn delete_skill_backup(backup_id: String, missing_only: Option<bool>) -> Result<CommandResult<SkillsPayload>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _paths = match codex_plus_core::management_agents::lock_paths() {
            Ok(lock) => lock,
            Err(error) => return failed(&format!("{error:#}"), SkillsPayload::default()),
        };
        let manager = match default_skills_manager() {
            Ok(manager) => manager,
            Err(error) => return failed(&format!("{error:#}"), SkillsPayload::default()),
        };
        let missing_only = missing_only.unwrap_or(false);
        let result = if missing_only {
            manager.delete_missing_backup(backup_id.trim())
        } else {
            manager.delete_backup(backup_id.trim())
        };
        match result {
            Ok(_) => ok(
                if missing_only { "已清除丢失的备份记录。" } else { "备份已删除。" },
                current_skills_payload(&manager),
            ),
            Err(error) => failed(
                &format!("删除备份失败：{error:#}"),
                current_skills_payload(&manager),
            ),
        }
    }).await.map_err(|error| format!("删除备份失败：{error}"))
}

#[tauri::command]
pub async fn upsert_skill_repo(
    repo: codex_plus_core::skills::SkillRepo,
    previous_key: Option<String>,
) -> CommandResult<SkillsPayload> {
    let manager = match default_skills_manager() {
        Ok(manager) => manager,
        Err(error) => return failed(&format!("{error:#}"), SkillsPayload::default()),
    };
    let repo_key = repo.key();
    let (repo_guard, snapshot) = {
        let _coordination = skills_repo_coordination();
        match manager.update_repo_enabled_if_unchanged(&repo, previous_key.as_deref()) {
            Ok(true) => return ok("仓库启用状态已保存。", current_skills_payload(&manager)),
            Ok(false) => {}
            Err(error) => {
                return failed(
                    &format!("保存仓库状态失败：{error}"),
                    current_skills_payload(&manager),
                );
            }
        }
        let previous = previous_key.as_deref().unwrap_or(&repo_key);
        let guard = manager.capture_repo_guard(previous).ok();
        if previous_key.is_some() && guard.is_none() {
            return failed("原仓库已不存在，请刷新后重试。", current_skills_payload(&manager));
        }
        (guard, repo_skill_cache_snapshot(&repo_key))
    };
    let (repo, skills) = match codex_plus_core::skills::resolve_repo_skills(repo, &snapshot.skills).await {
        Ok(result) => result,
        Err(error) => {
            return failed(
                &format!("仓库验证失败，未保存：{error:#}"),
                current_skills_payload(&manager),
            );
        }
    };
    let resolved_key = repo.key();
    let _coordination = skills_repo_coordination();
    if let Some(guard) = &repo_guard {
        if !manager.repo_guard_is_current(guard).unwrap_or(false) {
            return failed("仓库在验证期间已改变，请重新检查。", current_skills_payload(&manager));
        }
    } else if manager.list_repos().iter().any(|item| item.key() == repo_key) {
        return failed("仓库在验证期间已添加，请刷新后重试。", current_skills_payload(&manager));
    }
    let old_key = previous_key.as_deref().or_else(|| repo_guard.as_ref().map(|_| repo_key.as_str()));
    if skill_repo_target_conflicts(&manager.list_repos(), &resolved_key, old_key) {
        return failed("目标仓库已存在，请刷新后重试。", current_skills_payload(&manager));
    }
    match manager.save_repo(repo, old_key) {
        Ok(_) => {
            if let Some(old_key) = old_key {
                if old_key != resolved_key {
                    forget_repo_skills(old_key);
                }
            }
            if resolved_key == repo_key {
                store_repo_skills_if_current(&resolved_key, &skills, &snapshot);
            } else {
                store_repo_skills(&resolved_key, &skills);
            }
            let count = skills.len();
            ok(
                &format!("仓库已验证并保存，发现 {count} 个 Skill。"),
                current_skills_payload(&manager),
            )
        }
        Err(error) => failed(
            &format!("保存仓库源失败：{error}"),
            current_skills_payload(&manager),
        ),
    }
}

fn skill_repo_target_conflicts(
    repos: &[codex_plus_core::skills::SkillRepo],
    resolved_key: &str,
    previous_key: Option<&str>,
) -> bool {
    previous_key != Some(resolved_key) && repos.iter().any(|repo| repo.key() == resolved_key)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillRepositoryPayload {
    repo: codex_plus_core::skills::SkillRepo,
    skills: Vec<codex_plus_core::skills::SkillEntry>,
    skill_count: usize,
}

#[tauri::command]
pub async fn inspect_skill_repo(
    repo: codex_plus_core::skills::SkillRepo,
) -> CommandResult<SkillRepositoryPayload> {
    let manager = match default_skills_manager() {
        Ok(manager) => manager,
        Err(error) => return failed(&format!("{error:#}"), SkillRepositoryPayload { repo, skills: Vec::new(), skill_count: 0 }),
    };
    let (guard, snapshot) = {
        let _coordination = skills_repo_coordination();
        (manager.capture_repo_guard(&repo.key()).ok(), repo_skill_cache_snapshot(&repo.key()))
    };
    match codex_plus_core::skills::resolve_repo_skills(repo.clone(), &snapshot.skills).await {
        Ok((resolved, skills)) => {
            let count = skills.len();
            let worker_manager = manager.clone();
            let worker_skills = skills.clone();
            let entries = match tauri::async_runtime::spawn_blocking(move || {
                worker_manager.try_merge_entries(&worker_skills)
            }).await.map_err(|error| format!("读取 Skill 状态任务失败：{error}"))
                .and_then(|result| result.map_err(|error| format!("{error:#}"))) {
                Ok(entries) => entries,
                Err(error) => return failed(
                    &format!("读取 Skill 状态失败：{error}"),
                    SkillRepositoryPayload { repo: resolved, skills: Vec::new(), skill_count: count },
                ),
            };
            // 预览未保存仓库不会修改仓库设置。
            {
                let _coordination = skills_repo_coordination();
                if resolved.key() == repo.key()
                    && guard.as_ref().is_some_and(|guard| manager.repo_guard_is_current(guard).unwrap_or(false))
                {
                    store_repo_skills_if_current(&resolved.key(), &skills, &snapshot);
                }
            }
            let repository_skills = skill_catalog_entries(&skills, &entries);
            ok(
                &format!("已解析仓库，发现 {count} 个 Skill。"),
                SkillRepositoryPayload {
                    repo: resolved,
                    skills: repository_skills,
                    skill_count: count,
                },
            )
        }
        Err(error) => failed(
            &format!("解析仓库失败：{error:#}"),
            SkillRepositoryPayload {
                repo,
                skills: Vec::new(),
                skill_count: 0,
            },
        ),
    }
}

#[tauri::command]
pub fn delete_skill_repo(key: String) -> CommandResult<SkillsPayload> {
    let manager = match default_skills_manager() {
        Ok(manager) => manager,
        Err(error) => return failed(&format!("{error:#}"), SkillsPayload::default()),
    };
    let _coordination = skills_repo_coordination();
    match manager.delete_repo(key.trim()) {
        Ok(_) => {
            forget_repo_skills(key.trim());
            ok("仓库源已删除。", current_skills_payload(&manager))
        }
        Err(error) => failed(
            &format!("删除仓库源失败：{error}"),
            current_skills_payload(&manager),
        ),
    }
}

// 本地目录可保留安装前的名字，仓库与子目录才是发现列表中的稳定身份。
fn skill_catalog_entries(
    remote: &[codex_plus_core::skills::RemoteSkill],
    entries: &[codex_plus_core::skills::SkillEntry],
) -> Vec<codex_plus_core::skills::SkillEntry> {
    use codex_plus_core::skills::SkillEntry;
    let mut installed = std::collections::HashMap::new();
    for entry in entries.iter().filter(|s| s.installed && !s.bundled) {
        // 多副本可能只有具体安装位置绑定了仓库。展示分组不能当成安装来源。
        for location in &entry.locations {
            if !location.repo_key.is_empty() && !location.repo_path.is_empty() {
                installed.entry((&location.repo_key, &location.repo_path)).or_insert(entry);
            }
        }
        if !entry.repo_key.is_empty() && !entry.repo_path.is_empty() {
            installed.insert((&entry.repo_key, &entry.repo_path), entry);
        }
    }
    remote.iter().map(|item| {
        let mut entry = match installed.get(&(&item.repo_key, &item.repo_path)) {
            Some(local) => (*local).clone(),
            None => SkillEntry {
                id: item.id.clone(),
                instance_key: item.id.clone(),
                remote_hash: item.content_hash.clone(),
                ..Default::default()
            },
        };
        entry.name.clone_from(&item.name);
        entry.description.clone_from(&item.description);
        entry.repo_key.clone_from(&item.repo_key);
        entry.repo_path.clone_from(&item.repo_path);
        entry.display_group_repo_key = None;
        entry
    }).collect()
}

fn skills_payload(
    manager: &codex_plus_core::skills::SkillsManager,
    catalog: Option<&[codex_plus_core::skills::RemoteSkill]>,
    repo_errors: Vec<String>,
) -> SkillsPayload {
    collect_skills_payload(manager, catalog, repo_errors, None, catalog.is_some())
}

fn collect_skills_payload(
    manager: &codex_plus_core::skills::SkillsManager,
    catalog: Option<&[codex_plus_core::skills::RemoteSkill]>,
    mut repo_errors: Vec<String>,
    scoped_id: Option<&str>,
    include_backups: bool,
) -> SkillsPayload {
    let repos = manager.list_repos();
    // 首屏不触碰持久化发现缓存。完整读取时两个视图使用同一份仓库快照。
    let all_remote = catalog.unwrap_or_default();
    let enabled = repos.iter().filter(|repo| repo.enabled).map(|repo| repo.key())
        .collect::<std::collections::HashSet<_>>();
    let filtered;
    let remote = if all_remote.iter().all(|skill| enabled.contains(&skill.repo_key)) {
        all_remote
    } else {
        filtered = all_remote.iter().filter(|skill| enabled.contains(&skill.repo_key)).cloned().collect::<Vec<_>>();
        &filtered
    };
    let mut reused_inventory = None;
    let repository_skills = if scoped_id.is_some() || all_remote.is_empty() {
        Vec::new()
    } else {
        match manager.try_merge_entries(all_remote) {
            Ok(entries) => {
                let repository = skill_catalog_entries(all_remote, &entries);
                if remote == all_remote {
                    reused_inventory = Some(Ok(entries));
                }
                repository
            }
            Err(error) => {
                if remote == all_remote {
                    reused_inventory = Some(Err(error));
                } else {
                    repo_errors.push(format!("读取 Skill 状态失败：{error:#}"));
                }
                Vec::new()
            }
        }
    };
    let repo_counts = catalog.filter(|_| scoped_id.is_none())
        .map(|_| {
            let cache = repo_skill_cache().lock().unwrap_or_else(|e| e.into_inner());
            repos
                .iter()
                .filter_map(|repo| {
                    cache
                        .entries
                        .get(&repo.key())
                        .map(|skills| (repo.key(), skills.len()))
                })
                .collect()
        })
        .unwrap_or_default();
    let skills = reused_inventory.unwrap_or_else(|| {
        if let Some(id) = scoped_id {
            manager.try_installed_skill(id, remote)
        } else if catalog.is_none() {
            manager.try_local_overview()
        } else if remote.is_empty() {
            manager.try_local_inventory()
        } else {
            manager.try_merge_entries(remote)
        }
    });
    let inventory_ok = skills.is_ok();
    let skills = match skills {
        Ok(skills) => skills,
        Err(error) => {
            let message = format!("读取 Skill 状态失败：{error:#}");
            if !repo_errors.contains(&message) {
                repo_errors.push(message);
            }
            Vec::new()
        }
    };
    let backups = if include_backups { manager.try_list_backups_for(scoped_id) } else { Ok(Vec::new()) };
    let backups_ok = include_backups && backups.is_ok();
    let backups = match backups {
        Ok(backups) => backups,
        Err(error) => {
            repo_errors.push(format!("读取 Skill 备份失败：{error:#}"));
            Vec::new()
        }
    };
    SkillsPayload {
        overview_only: catalog.is_none(),
        scoped_id: scoped_id.map(str::to_owned),
        skills,
        inventory_ok,
        repos,
        repository_skills,
        repo_counts,
        backups,
        backups_ok,
        repo_errors,
        skills_dir: manager.source_dir().to_string_lossy().to_string(),
        codex_skills_dir: manager.linked_dir().to_string_lossy().to_string(),
        shared_skills_dir: manager.shared_skills_dir().map(Path::to_path_buf),
        agent_skills_dirs: manager
            .agent_dirs()
            .iter()
            .map(|(agent, dir)| (agent.clone(), dir.to_string_lossy().to_string()))
            .collect(),
    }
}

fn current_skills_payload(manager: &codex_plus_core::skills::SkillsManager) -> SkillsPayload {
    skill_write_payload(manager, None)
}

fn skill_write_payload(manager: &codex_plus_core::skills::SkillsManager, scoped_id: Option<&str>) -> SkillsPayload {
    collect_skills_payload(manager, Some(&all_cached_repo_skills()), Vec::new(), scoped_id, true)
}

fn refreshed_skill_write_payload(scoped_id: Option<&str>) -> Result<SkillsPayload, String> {
    let _paths = codex_plus_core::management_agents::lock_paths().map_err(|error| error.to_string())?;
    let manager = default_skills_manager().map_err(|error| format!("{error:#}"))?;
    Ok(skill_write_payload(&manager, scoped_id))
}

fn skill_update_manager() -> anyhow::Result<(codex_plus_core::skills::SkillsManager, u64)> {
    let revision = codex_plus_core::management_agents::lock_paths()?;
    Ok((default_skills_manager()?, *revision))
}

fn check_skill_update_paths(
    previous: &codex_plus_core::skills::SkillsManager,
    revision: u64,
    current: &codex_plus_core::skills::SkillsManager,
    current_revision: u64,
) -> anyhow::Result<()> {
    anyhow::ensure!(revision == current_revision && previous.agent_dirs() == current.agent_dirs()
        && previous.shared_skills_dir() == current.shared_skills_dir()
        && previous.linked_dir() == current.linked_dir() && previous.source_dir() == current.source_dir(),
        "Agent 路径在更新期间已改变，请刷新后重试");
    Ok(())
}

// 网络请求期间不持锁。提交前重新解析全部路径，直至文件事务结束都禁止改绑。
fn with_current_skill_paths<T>(
    previous: &codex_plus_core::skills::SkillsManager,
    revision: u64,
    commit: impl FnOnce(&codex_plus_core::skills::SkillsManager) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let current_revision = codex_plus_core::management_agents::lock_paths()?;
    let current = default_skills_manager()?;
    check_skill_update_paths(previous, revision, &current, *current_revision)?;
    commit(&current)
}

pub(crate) fn default_skills_manager() -> anyhow::Result<codex_plus_core::skills::SkillsManager> {
    skills_manager_for_target(None)
}

fn skills_manager_for_target(target: Option<(&str, Option<&str>)>) -> anyhow::Result<codex_plus_core::skills::SkillsManager> {
    let catalog = codex_plus_core::management_agents::list()?;
    if let Some(error) = catalog.iter().find(|a| a.id == "codex").and_then(|a| a.skills_error.as_ref()) {
        anyhow::bail!("Codex Skills：{error}");
    }
    if let Some((id, expected)) = target {
        let agent = catalog.iter().find(|a| a.id == id).ok_or_else(|| anyhow::anyhow!("未知 Agent"))?;
        if let Some(error) = &agent.skills_error { anyhow::bail!("{error}"); }
        if agent.custom_skills || expected.is_some() {
            anyhow::ensure!(expected.is_some() && agent.skills.as_deref() == expected.map(Path::new),
                "Agent 的 Skills 目录已改变或未确认，请刷新后重试");
        }
    }
    let agent_dirs = catalog.into_iter()
        .filter(|agent| agent.id != "codex" && agent.skills_error.is_none())
        .filter_map(|agent| agent.skills.map(|dir| (agent.id.to_string(), dir)))
        .collect();
    let manager = codex_plus_core::skills::SkillsManager::new(
        codex_plus_core::paths::default_skills_source_dir(),
        codex_plus_core::paths::default_skill_backups_dir(),
        codex_plus_core::paths::default_skills_state_path(),
        codex_plus_core::codex_home::default_codex_home_dir(),
    )
    // 多个 Agent 均按 `<dir>/<id>/SKILL.md` 读 Skill，同一份源软链过去。
    .with_agent_dirs(agent_dirs);
    Ok(match codex_plus_core::management_agents::shared_skills_dir() {
        Some(path) => manager.with_shared_skills_dir(path),
        None => manager,
    })
}

/// 把 Skill 启用到 / 停用于已登记 Skills 目录的 Agent。
#[tauri::command]
pub async fn set_skill_enabled_for(
    agent: String,
    id: String,
    enabled: bool,
    include_inventory: Option<bool>,
    expected_skills_dir: Option<String>,
) -> Result<CommandResult<Option<SkillsPayload>>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _paths = match codex_plus_core::management_agents::lock_paths() {
            Ok(lock) => lock,
            Err(error) => return failed(&format!("{error:#}"), None),
        };
        let manager = match skills_manager_for_target(Some((agent.trim(), expected_skills_dir.as_deref()))) {
            Ok(manager) => manager,
            Err(error) => return failed(&format!("{error:#}"), None),
        };
        let name = codex_plus_core::gateway::agents::spec(&agent).map(|spec| spec.name).unwrap_or(&agent);
        let result = manager.set_enabled_for(agent.trim(), id.trim(), enabled);
        let payload = include_inventory.unwrap_or(true).then(|| current_skills_payload(&manager));
        match result {
            Ok(()) => ok(
                &if enabled {
                    format!("已启用到 {name}，下次对话生效。")
                } else {
                    format!("已在 {name} 停用。")
                },
                payload,
            ),
            Err(error) => failed(
                &format!("Skill 启停失败：{error:#}"),
                payload,
            ),
        }
    }).await.map_err(|error| format!("Skill 启停失败：{error}"))
}

/// 上一次成功拉取的远端清单，按仓库 key 存。
///
/// 两个用途：拉取时传给 `fetch_repo_skills` 跳过没变的 SKILL.md 请求；
/// 以及在只读命令里还原出完整视图，不必每次都联网。进程内缓存，重启即失效。
fn skills_repo_coordination() -> std::sync::MutexGuard<'static, ()> {
    static COORDINATION: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    COORDINATION
        .get_or_init(std::sync::Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

type RepoSkillEntries = std::collections::HashMap<
    String,
    std::collections::BTreeMap<String, codex_plus_core::skills::RemoteSkill>,
>;

#[derive(Default)]
struct RepoSkillCache {
    entries: RepoSkillEntries,
    generations: std::collections::HashMap<String, u64>,
    last_published: std::collections::HashMap<String, u64>,
    last_skill_published: std::collections::HashMap<(String, String), u64>,
    next_request: u64,
}

struct RepoSkillCacheSnapshot {
    generation: u64,
    request: u64,
    skills: std::collections::BTreeMap<String, codex_plus_core::skills::RemoteSkill>,
}

impl RepoSkillCache {
    fn snapshot(&mut self, repo_key: &str) -> RepoSkillCacheSnapshot {
        self.next_request = self.next_request.saturating_add(1);
        RepoSkillCacheSnapshot {
            generation: self.generations.get(repo_key).copied().unwrap_or_default(),
            request: self.next_request,
            skills: self.entries.get(repo_key).cloned().unwrap_or_default(),
        }
    }

    fn invalidate(&mut self, repo_key: &str) {
        let generation = self.generations.entry(repo_key.to_string()).or_default();
        *generation = generation.wrapping_add(1);
    }

    fn publish_installed_skill(
        &mut self, skill: &codex_plus_core::skills::RemoteSkill, snapshot: &RepoSkillCacheSnapshot,
    ) -> bool {
        let key = (&skill.repo_key, &skill.repo_path);
        if self.generations.get(key.0).copied().unwrap_or_default() != snapshot.generation
            || self.last_published.get(key.0).copied().unwrap_or_default() > snapshot.request
            || self.last_skill_published.get(&(key.0.clone(), key.1.clone())).copied().unwrap_or_default() > snapshot.request
        { return false; }
        let entries = self.entries.entry(skill.repo_key.clone()).or_default();
        // core 返回可重新安装的稳定远端 ID；同路径旧 ID 一并替换。
        entries.retain(|_, entry| entry.repo_path != skill.repo_path);
        entries.insert(skill.id.clone(), skill.clone());
        self.last_skill_published.insert((skill.repo_key.clone(), skill.repo_path.clone()), snapshot.request);
        true
    }

    fn publish_download(
        &mut self,
        repo_key: &str,
        skills: &[codex_plus_core::skills::RemoteSkill],
        snapshot: &RepoSkillCacheSnapshot,
    ) -> bool {
        if self.generations.get(repo_key).copied().unwrap_or_default() != snapshot.generation
            || self.last_published.get(repo_key).copied().unwrap_or_default() > snapshot.request
        {
            return false;
        }
        let mut entries: std::collections::BTreeMap<_, _> = skills.iter()
            .map(|skill| (skill.id.clone(), skill.clone())).collect();
        if let Some(current) = self.entries.get(repo_key) {
            for skill in current.values() {
                if self.last_skill_published.get(&(repo_key.to_string(), skill.repo_path.clone()))
                    .copied().unwrap_or_default() > snapshot.request {
                    entries.retain(|_, entry| entry.repo_path != skill.repo_path);
                    entries.insert(skill.id.clone(), skill.clone());
                }
            }
        }
        self.entries.insert(repo_key.to_string(), entries);
        self.last_published.insert(repo_key.to_string(), snapshot.request);
        true
    }
}

fn repo_skill_cache() -> &'static std::sync::Mutex<RepoSkillCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<RepoSkillCache>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        let cache = std::fs::read(
            codex_plus_core::paths::default_app_state_dir().join("skill-catalog.json"),
        )
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
        std::sync::Mutex::new(RepoSkillCache {
            entries: cache,
            ..Default::default()
        })
    })
}

fn store_installed_skill_if_current(
    skill: &codex_plus_core::skills::RemoteSkill, snapshot: &RepoSkillCacheSnapshot,
) {
    if let Ok(mut cache) = repo_skill_cache().lock() {
        if cache.publish_installed_skill(skill, snapshot) { persist_repo_skill_cache(&cache.entries); }
    }
}

fn repo_skill_cache_snapshot(repo_key: &str) -> RepoSkillCacheSnapshot {
    repo_skill_cache()
        .lock()
        .map(|mut cache| cache.snapshot(repo_key))
        .unwrap_or_else(|_| RepoSkillCache::default().snapshot(repo_key))
}

fn all_cached_repo_skills() -> Vec<codex_plus_core::skills::RemoteSkill> {
    repo_skill_cache()
        .lock()
        .ok()
        .map(|cache| {
            cache
                .entries
                .values()
                .flat_map(|skills| skills.values().cloned())
                .collect()
        })
        .unwrap_or_default()
}

fn store_repo_skills(repo_key: &str, skills: &[codex_plus_core::skills::RemoteSkill]) {
    if let Ok(mut cache) = repo_skill_cache().lock() {
        cache.invalidate(repo_key);
        cache.entries.insert(
            repo_key.to_string(),
            skills
                .iter()
                .map(|skill| (skill.id.clone(), skill.clone()))
                .collect(),
        );
        persist_repo_skill_cache(&cache.entries);
    }
}

fn store_repo_skills_if_current(
    repo_key: &str,
    skills: &[codex_plus_core::skills::RemoteSkill],
    snapshot: &RepoSkillCacheSnapshot,
) -> bool {
    if let Ok(mut cache) = repo_skill_cache().lock() {
        if cache.publish_download(repo_key, skills, snapshot) {
            persist_repo_skill_cache(&cache.entries);
            return true;
        }
    }
    false
}

fn forget_repo_skills(repo_key: &str) {
    if let Ok(mut cache) = repo_skill_cache().lock() {
        cache.invalidate(repo_key);
        cache.entries.remove(repo_key);
        persist_repo_skill_cache(&cache.entries);
    }
}

fn persist_repo_skill_cache(cache: &RepoSkillEntries) {
    if let Ok(bytes) = serde_json::to_vec(cache) {
        let path = codex_plus_core::paths::default_app_state_dir().join("skill-catalog.json");
        let _ = codex_plus_core::settings::atomic_write(&path, &bytes);
    }
}

#[tauri::command]
pub async fn open_local_project_thread(project: String) -> CommandResult<Value> {
    match tauri::async_runtime::spawn_blocking(move || {
        codex_plus_core::task_board::open_local_project_thread(&project)
    })
    .await
    {
        Ok(Ok(())) => ok("", json!({})),
        Ok(Err(error)) => failed(&error.to_string(), json!({})),
        Err(error) => failed(&error.to_string(), json!({})),
    }
}

#[tauri::command]
pub fn open_external_url(url: String) -> CommandResult<Value> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return failed("只允许打开 http 或 https 链接。", json!({}));
    }
    match open_url(trimmed) {
        Ok(()) => ok("已在系统浏览器打开链接。", json!({ "url": trimmed })),
        Err(error) => failed(&format!("打开链接失败：{error}"), json!({ "url": trimmed })),
    }
}

#[tauri::command]
pub async fn repair_shortcuts() -> InstallActionResult {
    tauri::async_runtime::spawn_blocking(install::repair_shortcuts)
        .await
        .unwrap_or_else(|error| install_background_failure("修复快捷方式", error))
}

/// 更新提示里的「跳过此版本」（#1272）：只写 settings.json 的 `updateSkippedVersion` 一个键，
/// 不经前端整份表单保存，避免把其他未保存的草稿一起写进去。返回最新设置供前端合并版本号。
#[tauri::command]
pub fn skip_update_version(version: String) -> CommandResult<SettingsPayload> {
    let version = version.trim().to_string();
    if version.is_empty() {
        return failed("要跳过的版本号为空。", fallback_settings_payload());
    }
    match SettingsStore::default().update(json!({ "updateSkippedVersion": version })) {
        Ok(_) => settings_payload(
            &format!("已跳过 {version}，出现更新的版本时再提示。"),
            "保存跳过版本后重新读取设置失败",
        ),
        Err(error) => failed(
            &format!("保存跳过版本失败：{error}"),
            fallback_settings_payload(),
        ),
    }
}

fn configured_update_channel() -> codex_plus_core::update::UpdateChannel {
    SettingsStore::default()
        .load()
        .map(|settings| codex_plus_core::update::UpdateChannel::parse(&settings.update_channel))
        .unwrap_or_default()
}

fn configured_update_download_options() -> codex_plus_core::update::UpdateDownloadOptions {
    let download_mirror = SettingsStore::default()
        .load()
        .ok()
        .map(|settings| settings.update_download_mirror.trim().to_string())
        .filter(|value| !value.is_empty());
    codex_plus_core::update::UpdateDownloadOptions { download_mirror }
}

#[tauri::command]
pub async fn check_update() -> CommandResult<Value> {
    let channel = configured_update_channel();
    match codex_plus_core::update::check_for_update_with_channel(
        codex_plus_core::version::VERSION,
        channel,
    )
    .await
    {
        Ok(update) => {
            let status = if update.update_available {
                "ok"
            } else {
                "not_checked"
            };
            let (downloaded, downloading) = update_download_state(&update);
            CommandResult {
                status: status.to_string(),
                message: if update.update_available {
                    if update.prerelease {
                        "发现可用预发布更新（Beta）。".to_string()
                    } else {
                        "发现可用更新。".to_string()
                    }
                } else {
                    "当前已是最新版本。".to_string()
                },
                payload: json!({
                    "currentVersion": update.current_version,
                    "latestVersion": update.latest_version,
                    "releaseSummary": update.release_summary,
                    "assetName": update.asset_name,
                    "assetUrl": update.asset_url,
                    "assetSha256": update.asset_sha256,
                    "checksumsUrl": update.checksums_url,
                    "prerelease": update.prerelease,
                    "channel": update.channel,
                    "updateAvailable": update.update_available,
                    "portableReleaseUrl": update.portable_release_url,
                    // 安装包是否已经在后台下好：界面据此显示「安装」而不是「下载并安装」。
                    "downloaded": downloaded,
                    "downloading": downloading,
                    "autoRestart": cfg!(target_os = "macos"),
                    "progress": 0
                }),
            }
        }
        Err(error) => failed(
            &format!("检查更新失败：{error}"),
            json!({
                "currentVersion": codex_plus_core::version::VERSION,
                "latestVersion": Value::Null,
                "releaseSummary": "",
                "assetName": Value::Null,
                "assetUrl": Value::Null,
                "assetSha256": Value::Null,
                "checksumsUrl": Value::Null,
                "prerelease": false,
                "channel": channel.as_str(),
                "updateAvailable": false,
                "progress": 0
            }),
        ),
    }
}

fn update_download_dir() -> std::path::PathBuf {
    codex_plus_core::paths::default_app_state_dir().join("updates")
}

fn update_download_state(update: &codex_plus_core::update::UpdateCheck) -> (bool, bool) {
    if !update.update_available || update.portable_release_url.is_some() {
        return (false, false);
    }
    let release = codex_plus_core::update::Release {
        version: update.latest_version.clone().unwrap_or_default(),
        url: String::new(),
        body: String::new(),
        asset_name: update.asset_name.clone(),
        asset_url: update.asset_url.clone(),
        asset_sha256: update.asset_sha256.clone(),
        checksums_url: update.checksums_url.clone(),
        prerelease: update.prerelease,
    };
    let dir = update_download_dir();
    let downloading = codex_plus_core::update::update_download_in_progress(&release, &dir);
    let downloaded =
        !downloading && codex_plus_core::update::downloaded_installer(&release, &dir).is_some();
    (downloaded, downloading)
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct BackgroundUpdateProgress<'a> {
    version: &'a str,
    asset_name: Option<&'a str>,
    asset_sha256: Option<&'a str>,
    #[serde(flatten)]
    progress: codex_plus_core::update::UpdateProgress,
}

/// 只下载安装包、不安装（「有可用更新时自动下载」）。下载进度走 `update-download-progress` 事件，
/// 和安装时的 `update-progress` 分开，后台下载不会弹出安装进度。已经下好的直接返回。
#[tauri::command]
pub async fn download_update(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    release: Option<codex_plus_core::update::Release>,
    wait_only: Option<bool>,
) -> CommandResult<Value> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed("请从管理器主窗口操作。", json!({ "downloaded": false }));
    }
    let Some(release) = release else {
        return failed(
            "请先检查更新并选择可下载的 Release asset。",
            json!({ "downloaded": false }),
        );
    };
    if codex_plus_core::update::is_windows_portable() {
        return failed(
            "Windows 便携版请从发布页下载 ZIP 并手动覆盖。",
            json!({ "downloaded": false }),
        );
    }
    let dir = update_download_dir();
    let download = if wait_only == Some(true) {
        codex_plus_core::update::wait_for_update_download(&release, &dir).await
    } else {
        let options = configured_update_download_options();
        codex_plus_core::update::download_update_with_options(&release, &dir, &options, |progress| {
            let _ = app.emit(
                "update-download-progress",
                BackgroundUpdateProgress {
                    version: &release.version,
                    asset_name: release.asset_name.as_deref(),
                    asset_sha256: release.asset_sha256.as_deref(),
                    progress,
                },
            );
        })
        .await
    };
    match download {
        Ok(path) => ok(
            &format!("新版本 {} 已下载并完成校验，点「安装」即可更新。", release.version),
            json!({
                "downloaded": true,
                "latestVersion": release.version,
                "installerPath": path.to_string_lossy(),
            }),
        ),
        Err(error) => failed(
            &format!("后台下载更新失败：{error}"),
            json!({ "downloaded": false, "latestVersion": release.version }),
        ),
    }
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
#[tauri::command]
pub async fn perform_update(
    window: tauri::WebviewWindow,
    app: tauri::AppHandle,
    release: Option<codex_plus_core::update::Release>,
) -> CommandResult<Value> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed(
            "请从管理器主窗口操作。",
            json!({
                "currentVersion": codex_plus_core::version::VERSION,
                "progress": 0
            }),
        );
    }
    // 轻量模式重建窗口后，旧窗口发起的安装仍可能在运行。
    static INSTALL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(install) = INSTALL.try_lock() else {
        return failed("正在安装更新，请稍候。", json!({ "progress": 0 }));
    };
    let emitter = app.clone();
    let result = perform_update_inner(release, move |progress| {
        let _ = emitter.emit("update-progress", progress);
    })
    .await;
    if result.status == "ok" {
        // 返回下载结果后正常退出，安装器等待后台服务清理完成再替换程序。
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(750));
            app.exit(0);
            drop(install);
        });
    }
    result
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
#[tauri::command]
pub async fn perform_update(
    window: tauri::WebviewWindow,
    release: Option<codex_plus_core::update::Release>,
) -> CommandResult<Value> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed(
            "请从管理器主窗口操作。",
            json!({
                "currentVersion": codex_plus_core::version::VERSION,
                "progress": 0
            }),
        );
    }
    perform_update_inner(release, |_| {}).await
}

// 无需 app runtime 的业务核心；其它平台测试不应引入 Wry 析构依赖。
async fn perform_update_inner<F>(
    release: Option<codex_plus_core::update::Release>,
    mut on_progress: F,
) -> CommandResult<Value>
where
    F: FnMut(codex_plus_core::update::UpdateProgress) + Send,
{
    let Some(release) = release else {
        return failed(
            "请先检查更新并选择可下载的 Release asset。",
            json!({
                "currentVersion": codex_plus_core::version::VERSION,
                "progress": 0
            }),
        );
    };
    if codex_plus_core::update::is_windows_portable() {
        return failed(
            "Windows 便携版请从发布页下载 ZIP 并手动覆盖。",
            json!({ "currentVersion": codex_plus_core::version::VERSION, "progress": 0 }),
        );
    }
    let download_dir = update_download_dir();
    let options = configured_update_download_options();
    let mut restore = None;
    match codex_plus_core::update::perform_update_with_preparation(
        &release,
        &download_dir,
        &options,
        &mut on_progress,
        || {
            restore = Some(crate::gateway_commands::restore_for_update()?);
            Ok(())
        },
    )
    .await
    {
        Ok(result) => ok(
            if cfg!(target_os = "macos") {
                "安装包已验证，Codex++ 将关闭以安装更新，完成后自动重启；失败时保留旧版。"
            } else {
                "安装包已打开，请完成安装后重新打开 Codex++。"
            },
            json!({
            "currentVersion": codex_plus_core::version::VERSION,
            "latestVersion": result.release.version,
            "releaseSummary": result.release.body,
            "installedPath": result.installer_path.to_string_lossy(),
            "launched": result.launched,
            "progress": 100
            }),
        ),
        Err(error) => {
            let mut message = format!("安装更新失败：{error:#}");
            if let Some(restore) = restore
                && let Err(rollback) = restore.undo()
            {
                message.push_str(&format!("；重新接入本地服务失败：{rollback:#}"));
            }
            failed(
                &message,
                json!({
                    "currentVersion": codex_plus_core::version::VERSION,
                    "latestVersion": release.version,
                    "releaseSummary": release.body,
                    "progress": 0
                }),
            )
        }
    }
}

#[tauri::command]
pub fn load_watcher_state() -> CommandResult<WatcherPayload> {
    ok("开机启动状态已加载。", watcher_payload())
}

/// 界面上的「开机打开 Codex++」开关：开启 = 注册并启用，关闭 = 注销并禁用。
#[tauri::command]
pub fn set_watcher_enabled(
    window: tauri::WebviewWindow,
    enabled: bool,
) -> CommandResult<WatcherPayload> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed("请从管理器主窗口操作。", watcher_payload());
    }
    let launcher_path =
        codex_plus_core::install::companion_binary_path(codex_plus_core::install::SILENT_BINARY);
    match codex_plus_core::watcher::set_watcher_enabled(
        enabled,
        &launcher_path,
        default_debug_port(),
    ) {
        Ok(()) if enabled => ok("开机启动已开启。", watcher_payload()),
        Ok(()) => ok("开机启动已关闭。", watcher_payload()),
        Err(error) if enabled => failed(&format!("开启开机启动失败：{error}"), watcher_payload()),
        Err(error) => failed(&format!("关闭开机启动失败：{error}"), watcher_payload()),
    }
}

#[tauri::command]
pub fn set_watcher_start_minimized(minimized: bool) -> CommandResult<WatcherPayload> {
    match codex_plus_core::watcher::set_watcher_start_minimized(minimized) {
        Ok(()) if minimized => ok("开机启动时将自动最小化。", watcher_payload()),
        Ok(()) => ok("已取消开机启动自动最小化。", watcher_payload()),
        Err(error) => failed(
            &format!("设置开机启动自动最小化失败：{error}"),
            watcher_payload(),
        ),
    }
}

#[tauri::command]
pub fn set_watcher_start_codex(start_codex: bool) -> CommandResult<WatcherPayload> {
    match codex_plus_core::watcher::set_watcher_start_codex(start_codex) {
        Ok(()) if start_codex => ok("登录时将自动启动 Codex。", watcher_payload()),
        Ok(()) => ok("已取消登录时自动启动 Codex。", watcher_payload()),
        Err(error) => failed(
            &format!("设置登录时自动启动 Codex 失败：{error}"),
            watcher_payload(),
        ),
    }
}

#[tauri::command]
pub fn set_watcher_start_codex_on_open(enabled: bool) -> CommandResult<WatcherPayload> {
    match codex_plus_core::watcher::set_watcher_start_codex_on_open(enabled) {
        Ok(()) if enabled => ok("打开 Codex++ 时将自动启动 Codex。", watcher_payload()),
        Ok(()) => ok("已取消打开 Codex++ 时自动启动 Codex。", watcher_payload()),
        Err(error) => failed(
            &format!("设置打开 Codex++ 时自动启动失败：{error}"),
            watcher_payload(),
        ),
    }
}

#[tauri::command]
pub fn load_relay_proxy(profile_id: String) -> CommandResult<Value> {
    let profile_id = profile_id.trim().to_string();
    let (proxy, configured) = match codex_plus_core::relay_proxy::read_profile_proxy(&profile_id) {
        Ok(value) => value,
        Err(error) => return failed(&format!("供应商代理读取失败：{error}"), json!({ "profileId": profile_id })),
    };
    ok(
        "供应商代理已读取。",
        json!({
            "profileId": profile_id,
            "proxyUrl": proxy.unwrap_or_default(),
            "configured": configured
        }),
    )
}

/// 仅允许管理器主窗口控制 SSH。此命令不注册到注入、脚本或远程控制路由。
#[tauri::command]
pub async fn ssh_provider_session(
    window: tauri::WebviewWindow,
    action: String,
    destination: Option<String>,
    port: Option<u16>,
) -> Result<codex_plus_core::ssh_provider::Status, String> {
    if window.label() != "main" {
        return Err("请从管理器主窗口操作".into());
    }
    codex_plus_core::ssh_provider::control(&action, destination.as_deref().unwrap_or_default(), port)
        .await.map_err(str::to_string)
}

/// 仅供管理器的自管模式使用。与手动切换共用锁，确认时重读设置与文件。
#[tauri::command]
pub async fn release_codex_model_catalog(
    window: tauri::WebviewWindow,
    revision: Option<String>,
) -> CommandResult<Value> {
    if window.label() != "main" {
        return failed("请从管理器主窗口操作", json!({}));
    }
    tauri::async_runtime::spawn_blocking(move || {
        let run = || -> anyhow::Result<_> {
            let _guard = relay_switch_mutex().lock()
                .map_err(|_| anyhow::anyhow!("供应商切换锁已损坏，请重启管理器后再试。"))?;
            let settings = SettingsStore::default().load()
                .map_err(|_| anyhow::anyhow!("无法读取供应商配置。"))?;
            codex_plus_core::relay_config::release_managed_catalog_in_home(
                &codex_plus_core::relay_config::default_codex_home_dir(),
                &settings,
                revision.as_deref(),
            )
        };
        match run() {
            Ok(None) if revision.is_some() => failed("配置或目录已变更，请重新预览。", json!({})),
            Ok(preview) => ok("", json!({ "preview": preview })),
            Err(error) => failed(&error.to_string(), json!({})),
        }
    }).await.unwrap_or_else(|_| failed("无法检查 Codex 配置文件。", json!({})))
}

/// 一次读出多个供应商的独立代理（「Codex 连接 → 高级」里的供应商列表用），不再每个供应商单独请求一次。
#[tauri::command]
pub fn load_relay_proxies(profile_ids: Vec<String>) -> CommandResult<Value> {
    let proxies: serde_json::Map<String, Value> = profile_ids
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty())
        .map(|id| {
            (
                id.to_string(),
                json!({
                    "proxyUrl": codex_plus_core::relay_proxy::proxy_for_profile(id).unwrap_or_default(),
                    "configured": codex_plus_core::relay_proxy::configured_proxy_for_profile(id).is_some()
                }),
            )
        })
        .collect();
    ok("供应商代理已读取。", json!({ "proxies": proxies }))
}

// 下面两个读请求日志的命令都被页面定时轮询：放到阻塞线程池里做，读文件、查会话库期间不卡界面线程。
/// 实时请求流：托盘「流量」页签和总览拓扑图的光点动画每秒轮询它。
/// 只读日志末尾和进行中的请求，不补会话标题和费用，保持轻量。
#[tauri::command]
pub async fn load_request_flow(limit: Option<usize>, include_thread_titles: Option<bool>) -> CommandResult<Value> {
    let limit = limit.unwrap_or(30).clamp(1, 200);
    let result = tauri::async_runtime::spawn_blocking(move || {
        let entries = codex_plus_core::request_log::read_recent_request_logs(limit)?;
        let count = entries.len();
        let entries = if include_thread_titles.unwrap_or(false) {
            json!(decorate_request_log_entries(&entries))
        } else {
            json!(entries)
        };
        Ok::<_, std::io::Error>((count, entries))
    })
    .await
    .unwrap_or_else(|error| Err(std::io::Error::other(error.to_string())));
    match result {
        Ok((count, entries)) => ok(
            &format!("已读取 {count} 条请求。"),
            json!({ "entries": entries }),
        ),
        Err(error) => failed(
            &format!("读取请求日志失败：{error}"),
            json!({ "entries": [] }),
        ),
    }
}

/// 读请求日志。带上次返回的 `cursor` 时只读之后新写入的记录（自动刷新用），
/// 返回 `incremental: true`，前端把新记录并进已有列表；游标对不上（清空、裁剪过）时照常整页返回。
#[tauri::command]
pub async fn load_request_logs(
    limit: Option<usize>,
    since_ms: Option<u64>,
    until_ms: Option<u64>,
    agent: Option<String>,
    relay_id: Option<String>,
    relay_unknown: Option<bool>,
    model: Option<String>,
    model_unknown: Option<bool>,
    cursor: Option<codex_plus_core::request_log::RequestLogCursor>,
) -> CommandResult<Value> {
    tauri::async_runtime::spawn_blocking(move || {
        load_request_logs_blocking(
            limit, (since_ms, until_ms), agent, relay_id, relay_unknown, (model, model_unknown), cursor,
        )
    })
    .await
    .unwrap_or_else(|error| {
        failed(
            &format!("读取请求日志失败：{error}"),
            json!({ "entries": [] }),
        )
    })
}

fn load_request_logs_blocking(
    limit: Option<usize>,
    (since_ms, until_ms): (Option<u64>, Option<u64>),
    agent: Option<String>,
    relay_id: Option<String>,
    relay_unknown: Option<bool>,
    (model, model_unknown): (Option<String>, Option<bool>),
    cursor: Option<codex_plus_core::request_log::RequestLogCursor>,
) -> CommandResult<Value> {
    let limit = limit.unwrap_or(200).clamp(1, 1000);
    let present = |value: Option<String>| value.filter(|value| !value.trim().is_empty());
    let filter = codex_plus_core::request_log::RequestLogFilter {
        since_ms,
        until_ms,
        agent: present(agent),
        relay_id: present(relay_id),
        relay_unknown: relay_unknown.unwrap_or(false),
        model: if model_unknown == Some(true) { Some(String::new()) } else { present(model) },
    };
    if let Some(cursor) = cursor {
        match codex_plus_core::request_log::read_request_logs_after(&filter, &cursor) {
            Ok(Some(delta)) => {
                let entries = decorate_request_log_entries(&delta.entries);
                return ok(
                    &format!("已读取 {} 条新请求日志。", entries.len()),
                    json!({ "entries": entries, "incremental": true, "cursor": delta.cursor, "oldestMs": delta.oldest_ms }),
                );
            }
            // 游标失效：落到下面整页重读。
            Ok(None) => {}
            Err(error) => {
                return failed(
                    &format!("读取请求日志失败：{error}"),
                    json!({ "entries": [] }),
                );
            }
        }
    }
    match codex_plus_core::request_log::read_request_log_page(limit, &filter) {
        Ok(page) => {
            let entries = decorate_request_log_entries(&page.entries);
            ok(
                &format!("已读取 {} 条请求日志。", entries.len()),
                json!({ "entries": entries, "more": page.more, "oldestMs": page.oldest_ms, "cursor": page.cursor }),
            )
        }
        Err(error) => failed(
            &format!("读取请求日志失败：{error}"),
            json!({ "entries": [] }),
        ),
    }
}

/// 给请求日志补上展示用的会话标题和估算费用；没有记录时不读网关配置、不开会话库。
fn decorate_request_log_entries(
    entries: &[codex_plus_core::request_log::RequestLogEntry],
) -> Vec<Value> {
    if entries.is_empty() {
        return Vec::new();
    }
    // 费用按供应商里现在填的价格估算，和用量统计一致。
    let gateway = codex_plus_core::gateway::store::GatewayStore::default()
        .load()
        .unwrap_or_default();
    // 会话标题来自 Codex 本地会话库，只用于展示；查不到时前端退回短 id。
    let thread_ids: Vec<String> = entries
        .iter()
        .filter_map(|entry| entry.thread_id.clone())
        .collect();
    let titles = if thread_ids.is_empty() {
        std::collections::HashMap::new()
    } else {
        let home = codex_plus_core::codex_sqlite::default_codex_home_dir();
        let db_paths = codex_plus_core::codex_sqlite::codex_session_db_paths_from_home(&home);
        codex_plus_data::local_session_titles(&db_paths, &thread_ids)
    };
    let captured_ids = codex_plus_core::gateway::capture::captured_ids();
    entries
        .iter()
        .map(|entry| {
            let mut value = serde_json::to_value(entry).unwrap_or_else(|_| json!({}));
            if let Some(title) = entry
                .thread_id
                .as_ref()
                .and_then(|thread_id| titles.get(thread_id))
                && let Some(object) = value.as_object_mut()
            {
                object.insert("threadTitle".to_string(), json!(title));
            }
            if let Some(cost) = codex_plus_core::gateway::usage::entry_cost(entry, &gateway)
                && let Some(object) = value.as_object_mut()
            {
                object.insert("cost".to_string(), json!(cost));
            }
            if captured_ids.contains(&entry.id)
                && let Some(object) = value.as_object_mut()
            {
                object.insert("hasCapture".to_string(), json!(true));
            }
            value
        })
        .collect()
}

#[tauri::command]
pub fn clear_request_logs() -> CommandResult<Value> {
    match codex_plus_core::request_log::clear_request_logs() {
        Ok(()) => ok("请求日志已清空。", json!({})),
        Err(error) => failed(&format!("清空请求日志失败：{error}"), json!({})),
    }
}

/// 在文件管理器里显示日志文件（#3567）：`request` 是请求日志，`diagnostic` 是诊断日志（codex-plus.log）。
/// 报问题时要附日志片段，用户常常不知道文件在哪。
#[tauri::command]
pub fn reveal_log_file(kind: String) -> CommandResult<Value> {
    let path = match kind.as_str() {
        "request" => codex_plus_core::request_log::request_log_path(),
        "diagnostic" => codex_plus_core::diagnostic_log::diagnostic_log_path(),
        _ => return failed("未知的日志类型。", json!({ "kind": kind })),
    };
    let result = (|| -> anyhow::Result<()> {
        // 文件还没写过时打开所在目录。
        let target = if path.exists() {
            path.clone()
        } else {
            path.parent()
                .filter(|dir| dir.exists())
                .map(std::path::Path::to_path_buf)
                .ok_or_else(|| anyhow::anyhow!("{} 还不存在", path.display()))?
        };
        #[cfg(target_os = "macos")]
        {
            let mut command = std::process::Command::new("open");
            if target.is_file() {
                command.arg("-R");
            }
            command.arg(&target).status()?;
        }
        #[cfg(target_os = "windows")]
        {
            let native: std::path::PathBuf = target.components().collect();
            use std::os::windows::process::CommandExt;
            let mut command = std::process::Command::new("explorer");
            command.creation_flags(codex_plus_core::windows_create_no_window());
            if native.is_file() {
                command.arg("/select,");
            }
            command.arg(native).status()?;
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let dir = if target.is_file() { target.parent().unwrap_or(&target) } else { &target };
            std::process::Command::new("xdg-open").arg(dir).status()?;
        }
        Ok(())
    })();
    let payload = json!({ "kind": kind, "path": path.display().to_string() });
    match result {
        Ok(()) => ok("已在文件管理器中显示。", payload),
        Err(error) => failed(&format!("打开日志位置失败：{error}"), payload),
    }
}

#[tauri::command]
pub fn cancel_request_log_live(id: String) -> CommandResult<Value> {
    if codex_plus_core::request_log::cancel_live_request(&id) {
        ok("已发送取消信号，正在中断上游请求。", json!({ "id": id, "cancelled": true }))
    } else {
        failed("该请求已结束或不存在。", json!({ "id": id, "cancelled": false }))
    }
}

#[tauri::command]
pub fn set_relay_proxy(
    profile_id: String,
    proxy_url: String,
    linked_proxy: Option<codex_plus_core::gateway::apply::LinkedProxyChange>,
    expected_proxy: Option<String>,
) -> CommandResult<Value> {
    let result = match linked_proxy {
        Some(change) => codex_plus_core::gateway::apply::set_linked_provider_proxies(
            &codex_plus_core::gateway::store::GatewayStore::default(),
            &profile_id,
            &proxy_url,
            &change,
        ),
        None => codex_plus_core::relay_proxy::set_proxy_if_current(
            &profile_id, &proxy_url, expected_proxy.as_deref(),
        ),
    };
    match result {
        Ok(()) => ok(
            if proxy_url.trim().is_empty() {
                "供应商独立代理已清除。请保存并重新应用该供应商，然后重启 Codex 使会话请求生效。"
            } else {
                "供应商独立代理已保存。请保存并重新应用该供应商，然后重启 Codex 使会话请求生效。"
            },
            json!({
                "profileId": profile_id.trim(),
                "proxyUrl": proxy_url.trim(),
                "configured": codex_plus_core::relay_proxy::configured_proxy_for_profile(&profile_id).is_some()
            }),
        ),
        Err(error) => failed(&format!("保存供应商代理失败：{error}"), json!({})),
    }
}

#[tauri::command]
pub fn load_relay_feature(profile_id: String) -> CommandResult<Value> {
    let profile_id = profile_id.trim().to_string();
    let enabled = match codex_plus_core::relay_features::read_stabilize_prompt_prefix(&profile_id) {
        Ok(value) => value,
        Err(error) => return failed(&format!("供应商功能开关读取失败：{error}"), json!({ "profileId": profile_id })),
    };
    ok(
        "供应商功能开关已读取。",
        json!({
            "profileId": profile_id,
            "stabilizePromptPrefix": enabled
        }),
    )
}

#[tauri::command]
pub fn set_relay_feature(
    profile_id: String,
    stabilize_prompt_prefix: bool,
) -> CommandResult<Value> {
    match codex_plus_core::relay_features::set_stabilize_prompt_prefix(
        &profile_id,
        stabilize_prompt_prefix,
    ) {
        Ok(()) => ok(
            if stabilize_prompt_prefix {
                "供应商前缀稳定层已开启。"
            } else {
                "供应商前缀稳定层已关闭。"
            },
            json!({
                "profileId": profile_id.trim(),
                "stabilizePromptPrefix": stabilize_prompt_prefix
            }),
        ),
        Err(error) => failed(&format!("保存供应商功能开关失败：{error}"), json!({})),
    }
}

// 同步 tauri 命令跑在主线程上，Windows 下主线程就是 WebView2 的界面线程：读日志、
// 生成诊断报告（要枚举进程、探 helper 和调试端口，各带 1 秒超时）期间整个窗口都不响应，
// 进「日志与诊断」时就会卡一下（#2922）。这几个命令都放到阻塞线程池里做。
#[tauri::command]
pub async fn read_latest_logs(request: LogRequest) -> CommandResult<LogsPayload> {
    let path = codex_plus_core::paths::default_diagnostic_log_path();
    let lines = request.lines;
    let task_path = path.clone();
    match tauri::async_runtime::spawn_blocking(move || read_latest_logs_at(&task_path, request))
        .await
    {
        Ok(result) => result,
        Err(error) => failed(
            &format!("读取日志失败：{error}"),
            LogsPayload {
                path: path.to_string_lossy().to_string(),
                text: String::new(),
                lines,
                truncated: false,
                file_size: 0,
            },
        ),
    }
}

fn read_latest_logs_at(path: &Path, request: LogRequest) -> CommandResult<LogsPayload> {
    match read_tail(path, request.lines) {
        Ok(tail) => ok(
            "日志已读取。",
            LogsPayload {
                path: path.to_string_lossy().to_string(),
                text: tail.text,
                lines: request.lines,
                truncated: tail.truncated,
                file_size: tail.file_size,
            },
        ),
        Err(error) => failed(
            &format!("读取日志失败：{error}"),
            LogsPayload {
                path: path.to_string_lossy().to_string(),
                text: String::new(),
                lines: request.lines,
                truncated: false,
                file_size: 0,
            },
        ),
    }
}

#[tauri::command]
pub async fn clear_logs() -> CommandResult<LogsPayload> {
    let path = codex_plus_core::paths::default_diagnostic_log_path();
    // 清理要拿日志全局锁，别在界面线程上等。
    let cleared =
        tauri::async_runtime::spawn_blocking(codex_plus_core::diagnostic_log::clear_diagnostic_log)
            .await
            .unwrap_or_else(|error| Err(std::io::Error::other(error.to_string())));
    match cleared {
        Ok(()) => ok(
            "日志已清理。",
            LogsPayload {
                path: path.to_string_lossy().to_string(),
                text: String::new(),
                lines: 0,
                truncated: false,
                file_size: 0,
            },
        ),
        Err(error) => failed(
            &format!("清理日志失败：{error}"),
            LogsPayload {
                path: path.to_string_lossy().to_string(),
                text: String::new(),
                lines: 0,
                truncated: false,
                file_size: 0,
            },
        ),
    }
}

#[tauri::command]
pub async fn copy_diagnostics(
    include_windows_crashes: Option<bool>,
    include_layout: Option<bool>,
) -> CommandResult<DiagnosticsPayload> {
    let layout = if include_layout == Some(true) {
        Some(crate::layout_snapshot::collect().await)
    } else {
        None
    };
    #[cfg(windows)]
    let crashes = if include_windows_crashes == Some(true) {
        Some(crate::windows_crash_summary::collect().await)
    } else {
        None
    };
    #[cfg(not(windows))]
    let crashes = {
        let _ = include_windows_crashes;
        None
    };
    match tauri::async_runtime::spawn_blocking(move || diagnostics_report(crashes, layout)).await {
        Ok(report) => ok("诊断报告已生成。", DiagnosticsPayload { report }),
        Err(error) => failed(
            &format!("生成诊断报告失败：{error}"),
            DiagnosticsPayload {
                report: String::new(),
            },
        ),
    }
}

#[tauri::command]
pub fn export_settings(
    window: tauri::WebviewWindow,
    path: String,
    settings: BackendSettings,
) -> CommandResult<Value> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed("请从管理器主窗口操作。", json!({}));
    }
    let path = PathBuf::from(path.trim());
    if path.as_os_str().is_empty() {
        return failed("导出路径为空。", json!({}));
    }
    let contents = match encode_settings_backup(settings) {
        Ok(contents) => contents,
        Err(error) => return failed(&format!("序列化配置失败：{error}"), json!({})),
    };
    match SettingsStore::default().export_backup(&path, &contents) {
        Ok(()) => ok(
            "配置已导出。导出文件包含供应商密钥等敏感信息，请妥善保管。",
            json!({ "path": path.to_string_lossy() }),
        ),
        Err(error) => failed(&format!("写入配置导出文件失败：{error}"), json!({})),
    }
}

fn encode_settings_backup(mut settings: BackendSettings) -> anyhow::Result<Vec<u8>> {
    settings.settings_revision.clear();
    settings.sync_tool_shards();
    settings.validate_backup_size()?;
    let bytes = serde_json::to_vec_pretty(&SettingsExportDocument {
        schema: SETTINGS_BACKUP_SCHEMA,
        exported_at_ms: current_timestamp_ms(),
        settings,
    })?;
    anyhow::ensure!(bytes.len() <= MAX_SETTINGS_BACKUP_BYTES, "配置备份超过大小上限。");
    Ok(bytes)
}

fn read_settings_backup(path: &Path) -> anyhow::Result<(BackendSettings, bool)> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_SETTINGS_BACKUP_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() <= MAX_SETTINGS_BACKUP_BYTES, "配置备份超过大小上限。");
    let mut document: Value = serde_json::from_slice(&bytes)?;
    if let Some(version) = document.get("schema") {
        anyhow::ensure!(
            version.as_u64() == Some(SETTINGS_BACKUP_SCHEMA.into()) && document.get("settings").is_some(),
            "不支持此配置备份版本。"
        );
    }
    // 旧版既有裸 settings.json，也有无 schema 的包装。必须先辨认字段组合，
    // 否则 serde(default) 会把任意 JSON 对象（例如 MCP 清单）解成整套默认设置。
    let value = match document.get_mut("settings") {
        Some(inner) => inner.take(),
        None => document,
    };
    let recognizable = value.get("relayProfiles").and_then(Value::as_array).is_some_and(|profiles| {
        !profiles.is_empty() && profiles.iter().all(|profile| {
            profile.get("id").and_then(Value::as_str).is_some_and(|id| !id.trim().is_empty())
                && ["name", "baseUrl", "configContents", "authContents", "relayMode"]
                    .iter().any(|key| profile.get(key).is_some_and(Value::is_string))
        })
    })
        || (value.get("relayBaseUrl").is_some_and(Value::is_string)
            && value.get("relayApiKey").is_some_and(Value::is_string))
        || (value.get("enhancementsEnabled").is_some_and(Value::is_boolean)
            && value.get("codexAppAutoTakeover").is_some_and(Value::is_boolean));
    anyhow::ensure!(recognizable, "请选择 Codex++ 导出的配置备份或旧版 settings.json。");
    let has_rules = value.get("sessionSourceRules").is_some();
    let settings = serde_json::from_value(value)
        .map_err(|_| anyhow::anyhow!("配置备份中的设置格式无效。"))?;
    Ok((settings, has_rules))
}

#[tauri::command]
pub fn preview_import_settings(
    window: tauri::WebviewWindow,
    path: String,
) -> CommandResult<SettingsPayload> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed("请从管理器主窗口操作。", fallback_settings_payload());
    }
    preview_import_settings_inner(path)
}

fn preview_import_settings_inner(path: String) -> CommandResult<SettingsPayload> {
    let (mut settings, has_rules) = match read_settings_backup(Path::new(path.trim())) {
        Ok(backup) => backup,
        Err(error) => {
            return failed(
                &format!("读取配置导入文件失败：{error}"),
                fallback_settings_payload(),
            );
        }
    };
    let current = match SettingsStore::default().load() {
        Ok(current) => current,
        Err(error) => {
            return failed(
                &format!("读取当前设置失败：{error}"),
                fallback_settings_payload(),
            );
        }
    };
    // 清理授权仅在本机有效，导入其他配置时保留本机策略，规则变化由保存流程撤销授权。
    settings.session_retention_policies = current.session_retention_policies;
    if !has_rules {
        settings.session_source_rules = current.session_source_rules;
    }
    settings.settings_revision = current.settings_revision;
    settings.sync_tool_shards();
    if let Err(error) = SettingsStore::default().validate_save(&settings) {
        return failed(&format!("配置备份无法写入：{error}"), fallback_settings_payload());
    }
    ok(
        "配置预览已就绪，自动清理策略保留本机设置。",
        SettingsPayload {
            revision: settings.settings_revision.clone(),
            settings,
            settings_path: codex_plus_core::paths::default_settings_path()
                .to_string_lossy()
                .to_string(),
            user_scripts: user_script_inventory(),
        },
    )
}

#[tauri::command]
pub fn set_settings_path(
    window: tauri::WebviewWindow,
    path: String,
) -> CommandResult<SettingsPayload> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed("请从管理器主窗口操作。", fallback_settings_payload());
    }
    let target = PathBuf::from(path.trim());
    if let Err(error) = SettingsStore::default().relocate(Some(&target)) {
        return failed(&format!("更改配置路径失败：{error:#}"), fallback_settings_payload());
    }
    codex_plus_launcher::sync_usage_history_capture();
    let message = if codex_plus_core::agent_cache::in_managed_cache(&target) {
        "配置已移至缓存或临时目录。其他清理工具可能删除此文件，建议改用长期保存的目录。重新打开管理器后所有组件都会使用新路径。"
    } else {
        "配置文件路径已更新；重新打开管理器后所有组件都会使用新路径。"
    };
    settings_payload(message, "路径更新后重新读取失败")
}

#[tauri::command]
pub fn reset_settings_path() -> CommandResult<SettingsPayload> {
    if let Err(error) = SettingsStore::default().relocate(None) {
        return failed(&format!("恢复默认配置路径失败：{error:#}"), fallback_settings_payload());
    }
    codex_plus_launcher::sync_usage_history_capture();
    settings_payload("已恢复默认配置文件路径。", "恢复默认路径后重新读取失败")
}

#[tauri::command]
pub fn reset_settings() -> CommandResult<SettingsPayload> {
    let store = SettingsStore::default();
    let mut settings = BackendSettings::default();
    let reset = store.load().and_then(|current| {
        settings.settings_revision = current.settings_revision;
        store.save(&settings)
    });
    match reset {
        Ok(()) => {
            codex_plus_launcher::sync_usage_history_capture();
            settings_payload("设置已重置为默认值。", "设置重置后重新读取失败")
        }
        Err(error) => failed(
            &format!("重置设置失败：{error}"),
            SettingsPayload {
                revision: settings.settings_revision.clone(),
                settings,
                settings_path: codex_plus_core::paths::default_settings_path()
                    .to_string_lossy()
                    .to_string(),
                user_scripts: user_script_inventory(),
            },
        ),
    }
}

#[tauri::command]
pub fn relay_status() -> CommandResult<RelayPayload> {
    let status = codex_plus_core::relay_config::default_relay_status();
    let message = if status.authenticated {
        "已检测到 ChatGPT 登录状态。"
    } else {
        "未检测到 ChatGPT 登录状态，请先在 Codex/ChatGPT 中正常登录。"
    };
    ok(message, relay_payload(status, None))
}

#[tauri::command]
pub fn read_relay_files(window: tauri::WebviewWindow) -> CommandResult<RelayFilesPayload> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed(
            "请从管理器主窗口操作。",
            RelayFilesPayload {
                config_path: String::new(),
                auth_path: String::new(),
                config_contents: String::new(),
                auth_contents: String::new(),
            },
        );
    }
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    match relay_files_payload_from_home(&home) {
        Ok(payload) => ok("配置文件内容已读取。", payload),
        Err(error) => failed(
            &format!("读取配置文件失败：{error}"),
            RelayFilesPayload {
                config_path: home.join("config.toml").to_string_lossy().to_string(),
                auth_path: home.join("auth.json").to_string_lossy().to_string(),
                config_contents: String::new(),
                auth_contents: String::new(),
            },
        ),
    }
}

#[tauri::command]
pub fn check_env_conflicts() -> CommandResult<EnvConflictsPayload> {
    let codex_home = codex_plus_core::relay_config::default_codex_home_dir();
    let conflicts = codex_plus_core::env_conflicts::detect_env_conflicts_for_home(&codex_home);
    // Codex++ 不往 SSH 远端写配置；远端 Codex 若沿用本机 127.0.0.1 中转地址会连到服务器自己，
    // 这里只读检测并把 ssh -R 转发做法交给供应商页提示。
    let ssh_remote_loopback =
        codex_plus_core::ssh_remote_loopback::inspect_ssh_remote_loopback_for_home(&codex_home);
    let message = if conflicts.is_empty() {
        "未检测到会覆盖 Codex 供应商配置的 OPENAI 环境变量。"
    } else {
        "检测到可能覆盖 Codex 供应商配置的 OPENAI 环境变量。"
    };
    ok(
        message,
        EnvConflictsPayload {
            conflicts,
            ssh_remote_loopback,
        },
    )
}

#[tauri::command]
pub fn check_relay_environment() -> CommandResult<RelayEnvironmentReport> {
    let report = codex_plus_core::relay_environment::inspect_relay_environment();
    let message = if report.all_passed() {
        "中转站环境配置检测全部通过。"
    } else {
        "检测到可能影响中转站配置的环境问题。"
    };
    ok(message, report)
}

#[tauri::command]
pub fn remove_env_conflicts(
    request: RemoveEnvConflictsRequest,
) -> CommandResult<RemoveEnvConflictsPayload> {
    let backup_dir = codex_plus_core::paths::default_app_state_dir().join("backups");
    match codex_plus_core::env_conflicts::remove_env_conflicts(&request.names, backup_dir) {
        Ok(result) => {
            let remaining = codex_plus_core::env_conflicts::detect_env_conflicts_for_home(
                &codex_plus_core::relay_config::default_codex_home_dir(),
            );
            ok(
                "环境变量已按确认项删除；重新启动 Codex 后生效。",
                RemoveEnvConflictsPayload {
                    removed: result.removed,
                    backup_path: result.backup_path,
                    remaining,
                },
            )
        }
        Err(error) => failed(
            &format!("删除环境变量失败：{error}"),
            RemoveEnvConflictsPayload {
                removed: Vec::new(),
                backup_path: None,
                remaining: codex_plus_core::env_conflicts::detect_env_conflicts_for_home(
                    &codex_plus_core::relay_config::default_codex_home_dir(),
                ),
            },
        ),
    }
}

#[tauri::command]
pub fn save_relay_file(
    window: tauri::WebviewWindow,
    request: SaveRelayFileRequest,
) -> CommandResult<RelayFilesPayload> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed(
            "请从管理器主窗口操作。",
            RelayFilesPayload {
                config_path: String::new(),
                auth_path: String::new(),
                config_contents: String::new(),
                auth_contents: String::new(),
            },
        );
    }
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    let Ok(_guard) = relay_switch_mutex().lock() else {
        return failed(
            "供应商切换锁已损坏，请重启管理器后再试。",
            relay_files_payload_from_home(&home).unwrap_or_else(|_| RelayFilesPayload {
                config_path: home.join("config.toml").to_string_lossy().to_string(),
                auth_path: home.join("auth.json").to_string_lossy().to_string(),
                config_contents: String::new(),
                auth_contents: String::new(),
            }),
        );
    };
    let active_profile = SettingsStore::default()
        .load()
        .unwrap_or_default()
        .active_relay_profile();
    let contents =
        match prepare_relay_file_contents(&request.kind, &request.contents, &active_profile) {
            Ok(contents) => contents,
            Err(error) => {
                return failed(
                    &format!("保存配置文件失败：{error}"),
                    relay_files_payload_from_home(&home).unwrap_or_else(|_| RelayFilesPayload {
                        config_path: home.join("config.toml").to_string_lossy().to_string(),
                        auth_path: home.join("auth.json").to_string_lossy().to_string(),
                        config_contents: String::new(),
                        auth_contents: String::new(),
                    }),
                );
            }
        };
    match save_relay_file_in_home(&home, &request.kind, &contents)
        .and_then(|_| relay_files_payload_from_home(&home))
    {
        Ok(payload) => ok("配置文件已保存。", payload),
        Err(error) => failed(
            &format!("保存配置文件失败：{error}"),
            relay_files_payload_from_home(&home).unwrap_or_else(|_| RelayFilesPayload {
                config_path: home.join("config.toml").to_string_lossy().to_string(),
                auth_path: home.join("auth.json").to_string_lossy().to_string(),
                config_contents: String::new(),
                auth_contents: String::new(),
            }),
        ),
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayProfileSwitchRequest {
    pub settings: BackendSettings,
    #[serde(default)]
    pub previous_active_relay_id: String,
    /// 用户在冲突弹窗里的选择；不传等于照旧停下。
    #[serde(default)]
    pub live_conflict_resolution: codex_plus_core::relay_switch::LiveConflictResolution,
}

#[tauri::command]
pub fn switch_relay_profile(
    request: RelayProfileSwitchRequest,
) -> CommandResult<RelaySwitchPayload> {
    let Ok(_guard) = relay_switch_mutex().lock() else {
        let status = codex_plus_core::relay_config::default_relay_status();
        return failed(
            "供应商切换锁已损坏，请重启管理器后再试。",
            relay_switch_payload(
                SettingsStore::default().load().unwrap_or_default(),
                status,
                None,
            ),
        );
    };
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    let store = SettingsStore::default();
    let previous_active_relay_id = request.previous_active_relay_id;
    let settings = normalize_settings_before_save(request.settings);
    let resolution = request.live_conflict_resolution;
    // Codex 被网关接管时不能在这里直接切走：先断开并还原，网关才能把接入前的配置恢复干净。
    if codex_plus_core::gateway::apply::codex_switch_blocked_by_gateway(
        &store,
        &settings.active_relay_id,
    ) {
        return failed(
            "Codex 正由 Codex++ 本地服务接管：先在「供应商配置」顶部或「Agent 接入」里点「断开并还原」，再切换供应商。",
            relay_switch_payload(
                store.load().unwrap_or_default(),
                codex_plus_core::relay_config::relay_status_from_home(&home),
                None,
            ),
        );
    }
    log_manager_event(
        "manager.switch_relay_profile.start",
        json!({
            "previousActiveRelayId": previous_active_relay_id,
            "targetRelayId": settings.active_relay_id,
            "liveConflictResolution": format!("{resolution:?}")
        }),
    );
    match codex_plus_core::relay_switch::switch_relay_profile_in_home_resolving_conflict(
        &store,
        &home,
        settings,
        &previous_active_relay_id,
        resolution,
    ) {
        Ok((result, outcome)) => {
            let status = codex_plus_core::relay_config::relay_status_from_home(&home);
            log_manager_event(
                "manager.switch_relay_profile.ok",
                json!({
                    "targetRelayId": result.settings.active_relay_id,
                    "configured": status.configured,
                    "backupPath": result.backup_path.as_ref(),
                    "importedProfileId": outcome.imported_profile_id.as_ref(),
                    "liveBackupPath": outcome.live_backup_path.as_ref()
                }),
            );
            // 在 Codex 供应商页切到别的供应商等于断开网关，切回「Codex++ 本地服务」等于重新接入。
            let binding_update = codex_plus_core::gateway::apply::note_codex_switched(
                &codex_plus_core::gateway::store::GatewayStore::default(),
                &result.settings.active_relay_id,
                &previous_active_relay_id,
            );
            // 新配置已经写进 config.toml：需要本地代理时立即让它常驻，
            // 这样不经过 Codex++ 启动的客户端也能直接用。
            let helper = sync_resident_helper();
            if result.settings.active_relay_id == codex_plus_core::gateway::apply::CODEX_GATEWAY_RELAY_ID {
                if let Err(error) = binding_update {
                    return failed(
                        &format!("供应商已切换，但网关绑定更新失败：{error:#}"),
                        relay_switch_payload(result.settings, status, result.backup_path),
                    );
                }
                if helper.is_none() {
                    return failed(
                        "供应商已切换，但本地网关没能启动，请查看诊断日志",
                        relay_switch_payload(result.settings, status, result.backup_path),
                    );
                }
                if let Err(error) = codex_plus_core::gateway::connection_generation::publish(&home) {
                    return failed(
                        &format!("供应商已切换，但通知网关重新连接失败：{error:#}"),
                        relay_switch_payload(result.settings, status, result.backup_path),
                    );
                }
            }
            let imported_name = outcome.imported_profile_id.as_ref().and_then(|id| {
                result
                    .settings
                    .relay_profiles
                    .iter()
                    .find(|profile| &profile.id == id)
                    .map(|profile| profile.name.clone())
            });
            let message = match (imported_name, outcome.live_backup_path.as_ref()) {
                (Some(name), _) => format!("已把实时配置导入为新供应商「{name}」，并完成切换。"),
                (None, Some(path)) => {
                    format!("供应商已切换。实时配置的改动已放弃，原文件备份在：{path}")
                }
                (None, None) => "供应商已切换。".to_string(),
            };
            // 切到官方登录 / 内置 OpenAI 供应商后本地账号用不了：关掉「解锁更多入口」并说一声。
            let (message, settings) = match codex_plus_core::chatgpt_compat_apply::fall_back_when_blocked(&home, &store) {
                Ok(true) => {
                    crate::gateway_commands::notify_settings_changed();
                    (
                        format!("{message}{}", codex_plus_core::chatgpt_compat_apply::FELL_BACK_NOTICE),
                        store.load().unwrap_or(result.settings),
                    )
                }
                _ => (message, result.settings),
            };
            ok(
                &message,
                relay_switch_payload(settings, status, result.backup_path),
            )
        }
        Err(error) => {
            let status = codex_plus_core::relay_config::relay_status_from_home(&home);
            let settings = store.load().unwrap_or_default();
            let live_conflict = error
                .downcast_ref::<codex_plus_core::relay_switch::LiveEndpointConflict>()
                .map(|conflict| LiveConflictPayload {
                    profile_name: settings
                        .relay_profiles
                        .iter()
                        .find(|profile| profile.id == conflict.profile_id)
                        .map(|profile| profile.name.clone())
                        .unwrap_or_else(|| conflict.profile_id.clone()),
                    profile_id: conflict.profile_id.clone(),
                });
            log_manager_event(
                "manager.switch_relay_profile.failed",
                json!({
                    "previousActiveRelayId": previous_active_relay_id,
                    "activeRelayId": settings.active_relay_id,
                    // `{:#}` 带上完整错误链：只取最外层会只剩「保存供应商设置失败」，
                    // 看不到真正原因（#2651）。
                    "error": format!("{error:#}"),
                    "liveConflict": live_conflict.is_some()
                }),
            );
            let mut payload = relay_switch_payload(settings, status, None);
            payload.live_conflict = live_conflict;
            failed(&format!("供应商切换失败：{error:#}"), payload)
        }
    }
}

/// Codex 页面里「供应商」页的宿主实现（见 core `provider_page`）：直接复用管理器自己的
/// 保存与切换命令，页面和管理器走同一条路径（归一化、切换锁、live 文件、网关绑定、常驻 helper）。
pub fn provider_page_host() -> codex_plus_core::provider_page::ProviderPageHost {
    use codex_plus_core::provider_page::{ProviderLiveConflict, ProviderPageHost, ProviderSwitchResult};
    ProviderPageHost {
        save: std::sync::Arc::new(|settings, revision| {
            let result = save_settings_impl(settings, revision, None);
            if result.status == "failed" { Err(result.message) } else { Ok(result.message) }
        }),
        switch: std::sync::Arc::new(|settings, previous_active_relay_id, live_conflict_resolution| {
            let result = switch_relay_profile(RelayProfileSwitchRequest {
                settings,
                previous_active_relay_id,
                live_conflict_resolution,
            });
            ProviderSwitchResult {
                ok: result.status != "failed",
                message: result.message,
                live_conflict: result.payload.live_conflict.map(|conflict| ProviderLiveConflict {
                    profile_id: conflict.profile_id,
                    profile_name: conflict.profile_name,
                }),
            }
        }),
        gateway: std::sync::Arc::new(crate::gateway_commands::provider_page_gateway_call),
    }
}

const MAX_DIAGNOSTIC_DETAIL_BYTES: usize = 32 * 1024;

#[tauri::command]
pub fn write_diagnostic_event(event: String, detail: Value) -> CommandResult<Value> {
    let event = sanitize_manager_event(&event);
    let detail = match serde_json::to_string(&detail) {
        Ok(serialized) if serialized.len() > MAX_DIAGNOSTIC_DETAIL_BYTES => {
            let mut preview_limit = 1024.min(serialized.len());
            while preview_limit > 0 && !serialized.is_char_boundary(preview_limit) {
                preview_limit -= 1;
            }
            json!({
                "truncated": true,
                "originalBytes": serialized.len(),
                "maxBytes": MAX_DIAGNOSTIC_DETAIL_BYTES,
                "preview": &serialized[..preview_limit],
            })
        }
        _ => detail,
    };
    match codex_plus_core::diagnostic_log::append_diagnostic_log(&event, detail) {
        Ok(()) => ok("诊断日志已写入。", json!({})),
        Err(error) => failed(&format!("写入诊断日志失败：{error}"), json!({})),
    }
}

/// 预检 live config.toml 能否被回填流程解析（issue #618）。
///
/// core 侧的 `backfill_relay_profile_from_home_with_common` 会先做重复表头/重复
/// 根键的语义归一化（`normalize_duplicate_toml_text`，公开入口是
/// `normalize_config_text`），再对归一化结果做整份 TOML 解析。所以这里必须走同一
/// 条归一化路径，否则会对「只是有重复表头」的文件误报语法错误。
///
/// 返回 `Some(错误描述)` 表示回填注定失败：要么读文件失败，要么归一化后仍不是合法
/// TOML。返回 `None` 表示可以继续回填。文件不存在等同于空文件，属可回填。
fn live_config_backfill_blocking_error(home: &Path) -> Option<String> {
    let config_path = home.join("config.toml");
    let contents = match fs::read_to_string(&config_path) {
        Ok(contents) => contents,
        // 不存在按空文件处理，与 core 的 read_optional_text 一致。
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => return Some(format!("读取 {} 失败：{error}", config_path.display())),
    };
    // 与 core 的 parse_toml_document 一样先剥掉 BOM。
    let contents = contents.trim_start_matches('\u{feff}');
    if contents.trim().is_empty() {
        return None;
    }
    let normalized = codex_plus_core::relay_config::normalize_config_text(contents);
    match normalized.parse::<toml_edit::DocumentMut>() {
        Ok(_) => None,
        Err(error) => Some(format!("{error}")),
    }
}

#[tauri::command]
pub fn backfill_relay_profile_from_live(
    request: BackfillRelayProfileRequest,
) -> CommandResult<SettingsBackfillPayload> {
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    let mut settings = request.settings;
    let requested_profile_id = request.profile_id.clone();
    log_manager_event(
        "manager.backfill_relay_profile_from_live.start",
        json!({
            "profileId": requested_profile_id,
            "activeRelayId": settings.active_relay_id
        }),
    );
    let Some(profile_index) = settings
        .relay_profiles
        .iter()
        .position(|profile| profile.id == request.profile_id)
    else {
        log_manager_event(
            "manager.backfill_relay_profile_from_live.missing_profile",
            json!({
                "profileId": requested_profile_id
            }),
        );
        return failed(
            "当前供应商已不在配置列表中，已停止切换以避免覆盖用户改动。",
            SettingsBackfillPayload {
                settings,
                live_conflict: false,
            },
        );
    };

    // live 的 config.toml 只要有一处手写语法错误，core 的整份 TOML 解析就会失败
    // （relay_config.rs 的 parse_toml_document），回填因此无法进行。但「回填」只是
    // 切换前的一次快照采集，不是切换到新供应商的必要条件；让整条切换流程失败会
    // 把用户卡死在中转态（issue #618）。这里比照同文件 2089 / 2350 两处既有写法，
    // 在解析失败时降级：保留原 settings 不动、只提示用户先修 config.toml 语法。
    if let Some(error) = live_config_backfill_blocking_error(&home) {
        log_manager_event(
            "manager.backfill_relay_profile_from_live.degraded",
            json!({
                "profileId": requested_profile_id,
                "error": error
            }),
        );
        return degraded(
            &format!("config.toml 有语法错误，已跳过回填并保留原有配置（切换照常进行）：{error}"),
            SettingsBackfillPayload {
                settings,
                live_conflict: false,
            },
        );
    }

    if !request.adopt_provider_identity {
        match codex_plus_core::relay_config::live_config_matches_other_profile_in_home(
            &home,
            &settings,
            &request.profile_id,
        ) {
            Ok(true) => {
                return ok(
                    "实时配置属于其它已保存供应商，已保留原快照。",
                    SettingsBackfillPayload {
                        settings,
                        live_conflict: false,
                    },
                );
            }
            Ok(false) => {}
            Err(error) => {
                return failed(
                    &format!("读取实时配置归属失败，已保留原配置：{error}"),
                    SettingsBackfillPayload {
                        settings,
                        live_conflict: false,
                    },
                );
            }
        }
    }

    // 回填会就地改写 profile 与公共配置。先在副本上跑，成功才提交，避免中途
    // 失败时留下「改了一半」的 profile 被后续切换流程用上。
    let mut next_profile = settings.relay_profiles[profile_index].clone();
    let mut next_context = settings.relay_context_config_contents.clone();
    match codex_plus_core::relay_config::backfill_relay_profile_from_home_with_common_and_policy(
        &home,
        &mut next_profile,
        &mut next_context,
        if request.adopt_provider_identity {
            codex_plus_core::relay_config::RelayBackfillPolicy::AdoptLiveIdentity
        } else {
            codex_plus_core::relay_config::RelayBackfillPolicy::PreserveIdentity
        },
    ) {
        Ok(()) => {
            let changed = next_profile != settings.relay_profiles[profile_index]
                || next_context != settings.relay_context_config_contents;
            settings.relay_profiles[profile_index] = next_profile;
            settings.relay_context_config_contents = next_context;
            log_manager_event(
                "manager.backfill_relay_profile_from_live.ok",
                json!({
                    "profileId": requested_profile_id
                }),
            );
            ok(
                if !changed {
                    "实时配置没有需要回填的内容，已保留当前供应商快照。"
                } else if request.adopt_provider_identity {
                    "已采纳当前 URL 与认证，并重置旧自定义请求头。"
                } else {
                    "当前供应商配置已从 live 文件回填。"
                },
                SettingsBackfillPayload {
                    settings,
                    live_conflict: false,
                },
            )
        }
        Err(error) => {
            let live_conflict = codex_plus_core::relay_config::is_live_endpoint_conflict(&error);
            log_manager_event(
                "manager.backfill_relay_profile_from_live.failed",
                json!({
                    "profileId": requested_profile_id,
                    "error": error.to_string(),
                    "liveConflict": live_conflict
                }),
            );
            failed(
                &format!("回填当前供应商配置失败：{error}"),
                SettingsBackfillPayload {
                    settings,
                    live_conflict,
                },
            )
        }
    }
}

#[tauri::command]
pub fn list_context_entries(
    request: ContextSettingsRequest,
) -> CommandResult<ContextEntriesPayload> {
    match codex_plus_core::relay_config::list_context_entries_from_common_config(
        &request.settings.relay_context_config_contents,
    ) {
        Ok(entries) => ok(
            "MCP&插件列表已读取。",
            ContextEntriesPayload {
                settings: request.settings,
                entries,
            },
        ),
        Err(error) => failed(
            &format!("读取MCP&插件列表失败：{error}"),
            ContextEntriesPayload {
                settings: request.settings,
                entries: empty_context_entries(),
            },
        ),
    }
}

#[tauri::command]
pub fn read_live_context_entries() -> CommandResult<LiveContextEntriesPayload> {
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    let config_path = home.join("config.toml");
    match read_optional_text_file(&config_path).and_then(|config| {
        codex_plus_core::relay_config::list_context_entries_from_common_config(&config)
    }) {
        Ok(entries) => ok(
            "live MCP&插件已读取。",
            LiveContextEntriesPayload { entries },
        ),
        Err(error) => failed(
            &format!("读取 live MCP&插件失败（{}）：{error}", config_path.display()),
            LiveContextEntriesPayload {
                entries: empty_context_entries(),
            },
        ),
    }
}

/// 纯文本换算，但设置可能很大，放到后台线程，不占主线程。
#[tauri::command]
pub async fn upsert_context_entry(
    request: ContextEntryRequest,
) -> CommandResult<ContextEntriesPayload> {
    let fallback = request.settings.clone();
    tauri::async_runtime::spawn_blocking(move || upsert_context_entry_blocking(request))
        .await
        .unwrap_or_else(|error| {
            failed(
                &format!("保存MCP&插件后台任务失败：{error}"),
                ContextEntriesPayload {
                    settings: fallback,
                    entries: empty_context_entries(),
                },
            )
        })
}

fn upsert_context_entry_blocking(
    request: ContextEntryRequest,
) -> CommandResult<ContextEntriesPayload> {
    let mut settings = request.settings;
    if request.kind == "mcp" && !matches!(codex_plus_core::agent_mcp::is_sse(&request.toml_body), Ok(false)) {
        return failed("Codex 无法无损写入 SSE 或无法解析的服务，未修改配置。",
            ContextEntriesPayload { settings, entries: empty_context_entries() });
    }
    match codex_plus_core::relay_config::upsert_context_entry_in_common_config(
        &settings.relay_context_config_contents,
        &request.kind,
        &request.id,
        &request.toml_body,
    ) {
        Ok(common) => {
            settings.relay_context_config_contents = common;
            list_context_entries(ContextSettingsRequest { settings })
        }
        Err(error) => failed(
            &format!("保存MCP&插件失败：{error}"),
            ContextEntriesPayload {
                settings,
                entries: empty_context_entries(),
            },
        ),
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpFormPayload {
    pub form: codex_plus_core::mcp_config::McpServerForm,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTomlPayload {
    pub toml_body: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpImportRequest {
    pub settings: BackendSettings,
    pub json: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpImportPreviewPayload {
    pub entries: Vec<codex_plus_core::mcp_config::McpJsonEntry>,
    pub warnings: Vec<String>,
}

/// 把 TOML 表体拆成表单字段。纯转换，不碰 settings——
/// 打开编辑器时解析一次即可，不必每次按键都往返后端。
#[tauri::command]
pub fn parse_mcp_entry(toml_body: String) -> CommandResult<McpFormPayload> {
    match codex_plus_core::mcp_config::parse_mcp_toml_body(&toml_body) {
        Ok(form) => ok("已解析 MCP 配置。", McpFormPayload { form }),
        Err(error) => failed(
            &format!("解析 MCP 配置失败：{error}"),
            McpFormPayload {
                form: Default::default(),
            },
        ),
    }
}

/// 按需检查已知入口，后台执行且有时限；不启动 MCP、不写配置。
#[tauri::command]
pub async fn inspect_mcp_startup(
    form: codex_plus_core::mcp_config::McpServerForm,
) -> CommandResult<codex_plus_core::mcp_config::McpCommandInspection> {
    match codex_plus_core::mcp_config::inspect_current_mcp_startup(form).await {
        Ok(result) => {
            let message = result.message.clone();
            ok(&message, result)
        }
        Err(error) => failed(&error.to_string(), Default::default()),
    }
}

/// 表单字段拼回 TOML 表体。同样是纯转换。
#[tauri::command]
pub fn build_mcp_entry(
    form: codex_plus_core::mcp_config::McpServerForm,
) -> CommandResult<McpTomlPayload> {
    match codex_plus_core::mcp_config::build_mcp_toml_body(&form) {
        Ok(toml_body) => ok("已生成 MCP 配置。", McpTomlPayload { toml_body }),
        Err(error) => failed(
            &format!("生成 MCP 配置失败：{error}"),
            McpTomlPayload {
                toml_body: String::new(),
            },
        ),
    }
}

/// 只解析不写入，让用户先看清会导入哪几条、有哪些字段被改写。
#[tauri::command]
pub fn preview_mcp_servers_json(json: String) -> CommandResult<McpImportPreviewPayload> {
    match codex_plus_core::mcp_config::parse_codex_mcp_servers_json(&json) {
        Ok(import) => {
            let message = if import.warnings.is_empty() {
                format!("解析出 {} 个 MCP 服务器。", import.entries.len())
            } else {
                format!(
                    "解析出 {} 个 MCP 服务器，{} 处需要注意。",
                    import.entries.len(),
                    import.warnings.len()
                )
            };
            ok(
                &message,
                McpImportPreviewPayload {
                    entries: import.entries,
                    warnings: import.warnings,
                },
            )
        }
        Err(error) => failed(
            &format!("解析 JSON 失败：{error}"),
            McpImportPreviewPayload {
                entries: Vec::new(),
                warnings: Vec::new(),
            },
        ),
    }
}

/// 批量写入。一次性更新 settings，避免 N 条 MCP 就往返 N 次。
#[tauri::command]
pub fn import_mcp_servers_json(request: McpImportRequest) -> CommandResult<ContextEntriesPayload> {
    let mut settings = request.settings;
    let import = match codex_plus_core::mcp_config::parse_codex_mcp_servers_json(&request.json) {
        Ok(import) => import,
        Err(error) => {
            return failed(
                &format!("解析 JSON 失败：{error}"),
                ContextEntriesPayload {
                    settings,
                    entries: empty_context_entries(),
                },
            );
        }
    };

    let total = import.entries.len();
    let mut common = settings.relay_context_config_contents.clone();
    for entry in &import.entries {
        match codex_plus_core::relay_config::upsert_context_entry_in_common_config(
            &common,
            "mcp",
            &entry.id,
            &entry.toml_body,
        ) {
            Ok(updated) => common = updated,
            Err(error) => {
                return failed(
                    &format!("导入 {} 失败：{error}", entry.id),
                    ContextEntriesPayload {
                        settings,
                        entries: empty_context_entries(),
                    },
                );
            }
        }
    }

    settings.relay_context_config_contents = common;
    let mut result = list_context_entries(ContextSettingsRequest { settings });
    if result.status != "ok" {
        return result;
    }
    result.message = if import.warnings.is_empty() {
        format!("已导入 {total} 个 MCP 服务器。")
    } else {
        format!(
            "已导入 {total} 个 MCP 服务器：{}",
            import.warnings.join("；")
        )
    };
    result
}

/// 读写 live config.toml 并先做备份，放到后台线程执行。
#[tauri::command]
pub async fn sync_live_context_entries(
    request: ContextSettingsRequest,
) -> CommandResult<LiveContextEntriesPayload> {
    tauri::async_runtime::spawn_blocking(move || sync_live_context_entries_blocking(request, None))
        .await
        .unwrap_or_else(|error| {
            failed(
                &format!("同步 live MCP&插件后台任务失败：{error}"),
                LiveContextEntriesPayload {
                    entries: empty_context_entries(),
                },
            )
        })
}

fn check_codex_mcp_path() -> anyhow::Result<()> {
    let codex = codex_plus_core::management_agents::list()?.into_iter()
        .find(|agent| agent.id == "codex").ok_or_else(|| anyhow::anyhow!("缺少 Codex 路径"))?;
    if let Some(error) = codex.mcp_error { anyhow::bail!("Codex MCP：{error}"); }
    Ok(())
}

enum ContextSync {
    // 公共配置已无该条目，普通合并会把它当成用户手写的实时条目保留（#3923）。
    Remove { kind: String, id: String },
    TogglePlugin { id: String, enabled: bool },
}

fn sync_live_context_entries_blocking(
    request: ContextSettingsRequest,
    change: Option<ContextSync>,
) -> CommandResult<LiveContextEntriesPayload> {
    use codex_plus_core::relay_config;
    let sync = || -> anyhow::Result<_> {
        let _paths = codex_plus_core::management_agents::lock_paths()?;
        check_codex_mcp_path()?;
        let path = relay_config::default_codex_home_dir().join("config.toml");
        let submitted = &request.settings;
        SettingsStore::default().with_revision_lock(|revision, committed| {
            let common = &committed.relay_context_config_contents;
            // 旧调用方可能没有 revision，仍必须和当前已保存的模板一致。
            anyhow::ensure!(
                (submitted.settings_revision.is_empty() || submitted.settings_revision == revision)
                    && submitted.relay_context_config_contents == *common,
                "公共配置已变化，请刷新后重新检查 MCP 和插件配置。"
            );
            relay_config::update_live_context_config(&path, |current| match change {
                Some(ContextSync::TogglePlugin { id, enabled }) => {
                    let entries = relay_config::list_context_entries_from_common_config(common)?;
                    anyhow::ensure!(
                        entries
                            .plugins
                            .iter()
                            .any(|entry| entry.id == id && entry.enabled == enabled),
                        "插件配置已变化，请刷新插件列表重试"
                    );
                    relay_config::set_plugin_enabled_in_common_config(current, &id, common, enabled)
                }
                Some(ContextSync::Remove { kind, id }) => {
                    relay_config::ensure_context_entry_absent(common, &kind, &id)?;
                    let updated = relay_config::sync_live_config_context_entries(current, common)?;
                    relay_config::delete_context_entry_from_common_config(&updated, &kind, &id)
                }
                None => relay_config::sync_live_config_context_entries(current, common),
            })
        })
    };
    match sync() {
        Ok(entries) => ok(
            "live MCP&插件已同步。",
            LiveContextEntriesPayload { entries },
        ),
        Err(error) => failed(
            &format!("同步 live MCP&插件失败：{error:#}"),
            LiveContextEntriesPayload {
                entries: empty_context_entries(),
            },
        ),
    }
}

/// 新建和跨列复制具有“必须不存在”语义。实时文件已有同名项时一并撤销公共配置的新增。
fn create_context_entry(
    submitted: &BackendSettings,
    kind: &str,
    id: &str,
    body: &str,
) -> anyhow::Result<AppliedContextEntryPayload> {
    use codex_plus_core::relay_config;
    let _paths = codex_plus_core::management_agents::lock_paths()?;
    check_codex_mcp_path()?;
    let path = relay_config::default_codex_home_dir().join("config.toml");
    let store = SettingsStore::default();
    let mut settings = store.load()?;
    anyhow::ensure!(
        submitted.settings_revision == settings.settings_revision
            || (submitted.settings_revision.is_empty() && settings.settings_revision == "missing"),
        "settings_revision_conflict：公共配置已变化，请刷新后重新检查 MCP 和插件配置。"
    );
    relay_config::ensure_context_entry_absent(&submitted.relay_context_config_contents, kind, id)?;
    relay_config::ensure_context_entry_absent(&settings.relay_context_config_contents, kind, id)?;
    settings.relay_context_config_contents = relay_config::upsert_context_entry_in_common_config(
        &submitted.relay_context_config_contents,
        kind,
        id,
        body,
    )?;
    let added = relay_config::upsert_context_entry_in_common_config("", kind, id, body)?;
    let mut live_entries = None;
    store.save_with_commit(&settings, |_| {
        live_entries = Some(relay_config::update_live_context_config(&path, |live| {
            relay_config::ensure_context_entry_absent(live, kind, id)?;
            relay_config::sync_live_config_context_entries(live, &added)
        })?);
        Ok(())
    })?;
    let saved = settings_payload_value().map_err(|(error, _)| error)?;
    Ok(AppliedContextEntryPayload {
        saved: Some(saved),
        live_entries,
    })
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyContextEntryRequest {
    pub settings: BackendSettings,
    pub kind: String,
    pub id: String,
    /// 新的表体；为 None 表示删除这一条。
    #[serde(default)]
    pub toml_body: Option<String>,
    /// MCP 按 Agent 指定启停，插件只在切换开关时使用该字段。
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub toggle_only: bool,
    #[serde(default)]
    pub create_only: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedContextEntryPayload {
    /// 保存后的设置；改动没能写进设置时为 None。
    pub saved: Option<SettingsPayload>,
    /// 同步后 live config.toml 里的条目；没同步成功时为 None。
    pub live_entries: Option<codex_plus_core::relay_config::CodexContextEntries>,
}

/// MCP 页的一次开关 / 编辑 / 删除：改公共配置 → 保存设置 → 同步到 live config.toml，
/// 一次往返在后台线程里做完（原来前端要串行调三个命令）。
#[tauri::command]
pub async fn apply_context_entry(
    request: ApplyContextEntryRequest,
) -> CommandResult<AppliedContextEntryPayload> {
    tauri::async_runtime::spawn_blocking(move || apply_context_entry_blocking(request))
        .await
        .unwrap_or_else(|error| {
            failed(
                &format!("保存MCP&插件后台任务失败：{error}"),
                AppliedContextEntryPayload {
                    saved: None,
                    live_entries: None,
                },
            )
        })
}

fn apply_context_entry_blocking(
    mut request: ApplyContextEntryRequest,
) -> CommandResult<AppliedContextEntryPayload> {
    let unsaved = |message: &str| {
        failed(
            message,
            AppliedContextEntryPayload {
                saved: None,
                live_entries: None,
            },
        )
    };
    if let Err(error) = check_codex_mcp_path() {
        return unsaved(&error.to_string());
    }
    if request.create_only && (request.toggle_only || request.toml_body.is_none()) {
        return unsaved("新建条目需要完整配置");
    }
    let sync_change = match (&request.toml_body, request.toggle_only, request.enabled) {
        (None, _, _) => Some(ContextSync::Remove {
            kind: request.kind.clone(),
            id: request.id.clone(),
        }),
        (_, true, Some(enabled)) if request.kind == "plugin" => Some(ContextSync::TogglePlugin {
            id: request.id.clone(),
            enabled,
        }),
        _ => None,
    };
    let changed = match (request.toggle_only, request.toml_body, request.enabled) {
        (true, Some(body), Some(enabled)) if request.kind == "mcp" => {
            match codex_plus_core::relay_config::set_mcp_enabled_in_common_config(
                &request.settings.relay_context_config_contents,
                &request.id,
                &body,
                enabled,
            ) {
                Ok(contents) => request.settings.relay_context_config_contents = contents,
                Err(error) => return unsaved(&error.to_string()),
            }
            list_context_entries(ContextSettingsRequest {
                settings: request.settings,
            })
        }
        (true, Some(_), Some(enabled)) if request.kind == "plugin" => {
            let home = codex_plus_core::relay_config::default_codex_home_dir();
            let live = match read_optional_text_file(&home.join("config.toml")) {
                Ok(contents) => contents,
                Err(error) => return unsaved(&format!("读取 live config.toml 失败：{error}")),
            };
            match codex_plus_core::relay_config::set_plugin_enabled_in_common_config(
                &request.settings.relay_context_config_contents,
                &request.id,
                &live,
                enabled,
            ) {
                Ok(contents) => request.settings.relay_context_config_contents = contents,
                Err(error) => return unsaved(&error.to_string()),
            }
            list_context_entries(ContextSettingsRequest {
                settings: request.settings,
            })
        }
        (true, _, _) => return unsaved("缺少 MCP 或插件配置或启停状态"),
        (false, Some(mut toml_body), enabled) => {
            if request.kind == "mcp"
                && let Some(enabled) = enabled
            {
                match codex_plus_core::mcp_config::set_mcp_body_enabled(&toml_body, enabled) {
                    Ok(contents) => toml_body = contents,
                    Err(error) => return unsaved(&error.to_string()),
                }
            }
            if request.create_only {
                return match create_context_entry(&request.settings, &request.kind, &request.id, &toml_body) {
                    Ok(payload) => ok("MCP&插件已保存并同步。", payload),
                    Err(error) => unsaved(&format!("保存 MCP&插件失败：{error:#}")),
                };
            }
            upsert_context_entry_blocking(ContextEntryRequest {
                settings: request.settings,
                kind: request.kind,
                id: request.id,
                toml_body,
            })
        }
        (false, None, _) => delete_context_entry(ContextDeleteRequest {
            settings: request.settings,
            kind: request.kind,
            id: request.id,
        }),
    };
    if changed.status != "ok" {
        return unsaved(&changed.message);
    }
    let saved = save_settings_impl(changed.payload.settings, None, None);
    if saved.status != "ok" {
        return unsaved(&saved.message);
    }
    let synced = sync_live_context_entries_blocking(
        ContextSettingsRequest {
            settings: saved.payload.settings.clone(),
        },
        sync_change,
    );
    let synced_ok = synced.status == "ok";
    CommandResult {
        status: synced.status,
        message: if synced_ok {
            "MCP&插件已保存并同步。".to_string()
        } else {
            synced.message
        },
        payload: AppliedContextEntryPayload {
            saved: Some(saved.payload),
            live_entries: synced_ok.then_some(synced.payload.entries),
        },
    }
}

#[tauri::command]
pub fn delete_context_entry(request: ContextDeleteRequest) -> CommandResult<ContextEntriesPayload> {
    let mut settings = request.settings;
    match codex_plus_core::relay_config::delete_context_entry_from_settings(
        &mut settings,
        &request.kind,
        &request.id,
    ) {
        Ok(()) => {
            list_context_entries(ContextSettingsRequest { settings })
        }
        Err(error) => failed(
            &format!("删除MCP&插件失败：{error}"),
            ContextEntriesPayload {
                settings,
                entries: empty_context_entries(),
            },
        ),
    }
}

#[tauri::command]
pub fn extract_relay_common_config(
    request: ExtractRelayCommonConfigRequest,
) -> CommandResult<ExtractRelayCommonConfigPayload> {
    match codex_plus_core::relay_config::extract_common_config_from_config(&request.config_contents)
        .and_then(|common_config_contents| {
            let profile_config_contents =
                codex_plus_core::relay_config::strip_common_config_from_config(
                    &request.config_contents,
                    &common_config_contents,
                )?;
            Ok(ExtractRelayCommonConfigPayload {
                common_config_contents,
                profile_config_contents,
            })
        }) {
        Ok(payload) => ok("通用配置已按兼容切换规则提取。", payload),
        Err(error) => failed(
            &format!("提取通用配置失败：{error}"),
            ExtractRelayCommonConfigPayload {
                common_config_contents: String::new(),
                profile_config_contents: request.config_contents,
            },
        ),
    }
}

#[tauri::command]
pub async fn test_relay_profile(
    window: tauri::WebviewWindow,
    profile: RelayProfile,
) -> CommandResult<RelayProfileTestPayload> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed(
            "请从管理器主窗口操作。",
            RelayProfileTestPayload {
                http_status: 0,
                endpoint: String::new(),
                response_preview: String::new(),
                protocol_valid: false,
                completion_status: "client_error".to_string(),
            },
        );
    }
    test_relay_profile_impl(profile).await
}

async fn test_relay_profile_impl(profile: RelayProfile) -> CommandResult<RelayProfileTestPayload> {
    let profile_name = if profile.name.trim().is_empty() {
        "未命名供应商"
    } else {
        profile.name.trim()
    };
    let test_model = codex_plus_core::relay_config::relay_profile_test_model(&profile);
    match codex_plus_core::relay_config::test_relay_profile(&profile, &test_model).await {
        Ok(result) => {
            let status = if !result.protocol_valid {
                "failed"
            } else if result.completion_status != "completed" {
                "warning"
            } else {
                "ok"
            };
            let preview = result.response_preview.trim();
            let mut detail = if preview.is_empty() {
                "响应内容为空".to_string()
            } else {
                format!("响应：{preview}")
            };
            // #2754：鉴权失败时说明本次用的是哪个 Key，用户才能和上游报错里的尾号比对。
            if let Some(hint) = codex_plus_core::relay_config::relay_test_auth_failure_hint(
                &profile,
                result.http_status,
            ) {
                detail = format!("{detail} {hint}");
            }
            CommandResult {
                status: status.to_string(),
                message: format!(
                    "已向「{profile_name}」用模型「{test_model}」发送 hi，HTTP {}。{detail}",
                    result.http_status
                ),
                payload: RelayProfileTestPayload {
                    http_status: result.http_status,
                    endpoint: result.endpoint,
                    response_preview: result.response_preview,
                    protocol_valid: result.protocol_valid,
                    completion_status: result.completion_status,
                },
            }
        }
        Err(error) => failed(
            &format!("测试「{profile_name}」失败：{error}"),
            RelayProfileTestPayload {
                http_status: 0,
                endpoint: String::new(),
                response_preview: String::new(),
                protocol_valid: false,
                completion_status: "failed".into(),
            },
        ),
    }
}

#[tauri::command]
pub async fn test_stepwise_settings(
    settings: BackendSettings,
) -> CommandResult<StepwiseTestPayload> {
    let configured_protocol = codex_plus_core::settings::normalize_stepwise_protocol(
        &settings.codex_app_stepwise_protocol,
    );
    match codex_plus_core::stepwise::test_connection(&settings).await {
        Ok(result) => {
            let error = result
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let item_count = result
                .get("items")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or_default();
            let protocol = result
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or(&configured_protocol)
                .to_string();
            if error.is_empty() {
                ok(
                    &format!(
                        "下一步建议连接正常（{}），测试返回 {item_count} 条建议。",
                        stepwise_protocol_label(&protocol)
                    ),
                    StepwiseTestPayload { item_count, error },
                )
            } else {
                failed(
                    &format!("下一步建议测试失败：{error}"),
                    StepwiseTestPayload { item_count, error },
                )
            }
        }
        Err(error) => failed(
            &format!("下一步建议测试失败：{error}"),
            StepwiseTestPayload {
                item_count: 0,
                error: error.to_string(),
            },
        ),
    }
}

fn stepwise_protocol_label(protocol: &str) -> &str {
    match protocol {
        "chat_completions" => "Chat Completions",
        "responses" => "Responses",
        "anthropic_messages" => "Anthropic Messages",
        "auto" => "自动兼容",
        _ => protocol,
    }
}

#[tauri::command]
pub async fn fetch_relay_profile_models(
    profile: RelayProfile,
) -> CommandResult<RelayProfileModelsPayload> {
    let profile_name = if profile.name.trim().is_empty() {
        "未命名供应商"
    } else {
        profile.name.trim()
    };
    match codex_plus_core::model_catalog::fetch_relay_profile_model_ids(&profile).await {
        Ok((models, endpoint)) => ok(
            &format!("已从「{profile_name}」获取 {} 个模型。", models.len()),
            RelayProfileModelsPayload { models, endpoint },
        ),
        Err(error) => failed(
            &format!("从「{profile_name}」获取模型失败：{error}"),
            RelayProfileModelsPayload {
                models: Vec::new(),
                endpoint: String::new(),
            },
        ),
    }
}

/// 识别供应商是哪种中转站（sub2api / new-api），并顺带取回倍率和余额。供应商卡片在后台静默调用，
/// 识别不出也返回 ok，前端按 `platform` 决定是否显示。
#[tauri::command]
pub async fn probe_relay_billing(
    profile: RelayProfile,
) -> CommandResult<codex_plus_core::relay_billing::RelayBillingProbe> {
    let probe = codex_plus_core::relay_billing::probe_relay_billing(&profile).await;
    let message = match (&probe.platform, &probe.rate) {
        (Some(platform), Some(rate)) => format!(
            "已识别为 {platform}，倍率 {}x。",
            format_multiplier(rate.multiplier)
        ),
        (Some(platform), None) => format!("已识别为 {platform}。"),
        (None, _)
            if probe.outcome
                == codex_plus_core::relay_billing::RelayBillingOutcome::Unavailable =>
        {
            "暂时获取不到倍率和余额。".to_string()
        }
        (None, _) => "不是已知的中转站。".to_string(),
    };
    ok(&message, probe)
}

fn format_multiplier(value: f64) -> String {
    let mut text = format!("{value:.4}");
    while text.contains('.') && text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

#[tauri::command]
pub async fn diagnose_relay_profile(profile: RelayProfile) -> CommandResult<ProviderDoctorPayload> {
    let profile_name = if profile.name.trim().is_empty() {
        "未命名供应商".to_string()
    } else {
        profile.name.trim().to_string()
    };
    let test_model = codex_plus_core::relay_config::relay_profile_test_model(&profile);
    let mut checks = Vec::new();

    if profile.relay_mode == codex_plus_core::settings::RelayMode::Official
        && !profile.official_mix_api_key
    {
        checks.push(ProviderDoctorCheck {
            id: "config".to_string(),
            title: "配置完整性".to_string(),
            status: "ok".to_string(),
            detail: "官方登录供应商不需要 Base URL / API Key。".to_string(),
        });
        let payload = ProviderDoctorPayload {
            profile_name,
            model: test_model,
            summary: "官方登录供应商无需 API 诊断。".to_string(),
            recommendation: "如果 Codex 官方账号可用，直接使用官方登录模式即可。".to_string(),
            checks,
        };
        return ok("Provider Doctor：官方登录供应商无需 API 诊断。", payload);
    }

    if codex_plus_core::relay_config::relay_profile_base_url(&profile)
        .trim()
        .is_empty()
        || (!profile.uses_no_auth()
            && codex_plus_core::relay_config::relay_profile_api_key(&profile)
                .trim()
                .is_empty())
    {
        checks.push(ProviderDoctorCheck {
            id: "config".to_string(),
            title: "配置完整性".to_string(),
            status: "failed".to_string(),
            detail: "Base URL 为空，或需要认证但 API Key 为空。".to_string(),
        });
        let payload = ProviderDoctorPayload {
            profile_name,
            model: test_model,
            summary: "配置不完整，无法发起上游诊断。".to_string(),
            recommendation:
                "先填写 Base URL，并填写 API Key 或为可信上游开启无需认证；如果是官方账号，请切换到官方登录模式。"
                    .to_string(),
            checks,
        };
        return failed("Provider Doctor：配置不完整。", payload);
    }

    checks.push(ProviderDoctorCheck {
        id: "config".to_string(),
        title: "配置完整性".to_string(),
        status: "ok".to_string(),
        detail: format!(
            "{} / {}",
            codex_plus_core::relay_config::relay_profile_base_url(&profile),
            match profile.protocol {
                codex_plus_core::settings::RelayProtocol::Responses => "Responses API",
                codex_plus_core::settings::RelayProtocol::ChatCompletions => "Chat Completions",
                codex_plus_core::settings::RelayProtocol::AnthropicMessages => {
                    "Anthropic Messages"
                }
                codex_plus_core::settings::RelayProtocol::Gemini => "Google Gemini",
            }
        ),
    });

    match codex_plus_core::model_catalog::fetch_relay_profile_model_ids(&profile).await {
        Ok((models, endpoint)) => {
            let contains_model = !test_model.trim().is_empty()
                && models.iter().any(|model| model == test_model.trim());
            let status = if models.is_empty() {
                "failed"
            } else if contains_model || test_model.trim().is_empty() {
                "ok"
            } else {
                "warning"
            };
            let detail = if models.is_empty() {
                format!("{endpoint} 返回 0 个模型。")
            } else if contains_model || test_model.trim().is_empty() {
                format!("{endpoint} 返回 {} 个模型。", models.len())
            } else {
                format!(
                    "{endpoint} 返回 {} 个模型，但未看到测试模型「{}」。",
                    models.len(),
                    test_model
                )
            };
            checks.push(ProviderDoctorCheck {
                id: "models".to_string(),
                title: "模型列表".to_string(),
                status: status.to_string(),
                detail,
            });
        }
        Err(error) => checks.push(ProviderDoctorCheck {
            id: "models".to_string(),
            title: "模型列表".to_string(),
            status: "failed".to_string(),
            detail: error.to_string(),
        }),
    }

    match codex_plus_core::relay_config::test_relay_profile(&profile, &test_model).await {
        Ok(result) => {
            let status = if !result.protocol_valid {
                "failed"
            } else if result.completion_status != "completed" {
                "warning"
            } else {
                "ok"
            };
            let preview = result.response_preview.trim();
            checks.push(ProviderDoctorCheck {
                id: "request".to_string(),
                title: "真实请求".to_string(),
                status: status.to_string(),
                detail: {
                    let detail = if preview.is_empty() {
                        format!(
                            "{} 返回 HTTP {}，响应内容为空。",
                            result.endpoint, result.http_status
                        )
                    } else {
                        format!(
                            "{} 返回 HTTP {}：{}",
                            result.endpoint, result.http_status, preview
                        )
                    };
                    match codex_plus_core::relay_config::relay_test_auth_failure_hint(
                        &profile,
                        result.http_status,
                    ) {
                        Some(hint) => format!("{detail} {hint}"),
                        None => detail,
                    }
                },
            });
        }
        Err(error) => checks.push(ProviderDoctorCheck {
            id: "request".to_string(),
            title: "真实请求".to_string(),
            status: "failed".to_string(),
            detail: error.to_string(),
        }),
    }

    let failed_count = checks
        .iter()
        .filter(|check| check.status == "failed")
        .count();
    let warning_count = checks
        .iter()
        .filter(|check| check.status == "warning")
        .count();
    let status = if failed_count > 0 {
        "failed"
    } else if warning_count > 0 {
        "ok"
    } else {
        "ok"
    };
    let summary = if failed_count > 0 {
        format!("发现 {failed_count} 项失败，Codex 可能无法使用该供应商。")
    } else if warning_count > 0 {
        format!("基础连接可用，但有 {warning_count} 项需要确认。")
    } else {
        "供应商基础诊断通过。".to_string()
    };
    let recommendation = provider_doctor_recommendation(&checks);
    let message = format!("Provider Doctor：{summary}");
    CommandResult {
        status: status.to_string(),
        message,
        payload: ProviderDoctorPayload {
            profile_name,
            model: test_model,
            summary,
            recommendation,
            checks,
        },
    }
}

fn provider_doctor_recommendation(checks: &[ProviderDoctorCheck]) -> String {
    if checks
        .iter()
        .any(|check| check.id == "config" && check.status == "failed")
    {
        return "先补齐 Base URL 和 API Key；如果使用官方账号，请切换到官方登录模式。".to_string();
    }
    if checks
        .iter()
        .any(|check| check.id == "models" && check.status == "failed")
    {
        return "优先检查 Base URL 是否包含正确的 /v1 前缀，以及供应商是否支持 /v1/models。"
            .to_string();
    }
    if checks
        .iter()
        .any(|check| check.id == "request" && check.status == "failed")
    {
        return "优先检查测试模型名称、上游协议选择和 Key 权限；如果 Chat Completions 可用，请切到对应协议。".to_string();
    }
    // 只有模型列表告警才是「测试模型不在列表里」，其他告警不能套用这句（#2638）
    if checks
        .iter()
        .any(|check| check.id == "models" && check.status == "warning")
    {
        return "连接可用，但测试模型没有出现在模型列表里；建议改用上游返回的模型名。".to_string();
    }
    if checks.iter().any(|check| check.status == "warning") {
        return "连接可用，但上游返回了未完成的响应；请查看「真实请求」一项的详情，并在真实对话里确认是否正常。".to_string();
    }
    "可以作为 Codex 供应商使用；如果真实对话仍失败，请查看协议代理日志里的上游响应。".to_string()
}

#[tauri::command]
pub fn apply_relay_injection() -> CommandResult<RelayPayload> {
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    let Ok(_guard) = relay_switch_mutex().lock() else {
        let status = codex_plus_core::relay_config::relay_status_from_home(&home);
        return failed(
            "供应商切换锁已损坏，请重启管理器后再试。",
            relay_payload(status, None),
        );
    };
    let settings = SettingsStore::default().load().unwrap_or_default();
    if !settings.relay_profiles_enabled {
        let status = codex_plus_core::relay_config::relay_status_from_home(&home);
        return failed(
            "供应商配置总开关已关闭，未写入 config.toml / auth.json。",
            relay_payload(status, None),
        );
    }
    prepare_codex_app_state_before_provider_switch(&home, "manager.apply_relay_injection.before");
    let relay = settings.active_relay_profile();
    log_relay_apply_request("manager.apply_relay_injection", &settings, &relay);
    if let Some(aggregate) = settings.active_aggregate_relay_profile() {
        let response = apply_aggregate_relay_injection_to_home(&home, aggregate.session_provider);
        if response.status == "ok" {
            finish_codex_app_state_after_provider_switch(
                &home,
                "manager.apply_relay_injection.aggregate",
            );
            // 聚合也走本地代理：配置写好后立即常驻，供外部客户端直接使用。
            sync_resident_helper();
        }
        return response;
    }
    if relay_has_complete_files(&relay) {
        return match apply_relay_profile_honoring_preservation(&home, &relay, &settings) {
            Ok(result) => {
                finish_codex_app_state_after_provider_switch(
                    &home,
                    "manager.apply_relay_injection.profile",
                );
                let status = codex_plus_core::relay_config::relay_status_from_home(&home);
                log_relay_apply_result(
                    "manager.apply_relay_injection.ok",
                    &relay,
                    &status,
                    result.backup_path.as_ref(),
                    None,
                );
                sync_resident_helper();
                ok(
                    "已按兼容切换规则切换供应商。",
                    relay_payload(status, result.backup_path),
                )
            }
            Err(error) => {
                let status = codex_plus_core::relay_config::relay_status_from_home(&home);
                log_relay_apply_result(
                    "manager.apply_relay_injection.failed",
                    &relay,
                    &status,
                    None,
                    Some(error.to_string()),
                );
                failed(
                    &format!("切换完整中转配置失败：{error}"),
                    relay_payload(status, None),
                )
            }
        };
    }

    let auth = codex_plus_core::relay_config::chatgpt_auth_status_from_home(&home);
    if !auth.authenticated {
        let status = codex_plus_core::relay_config::relay_status_from_home(&home);
        log_relay_apply_result(
            "manager.apply_relay_injection.failed",
            &relay,
            &status,
            None,
            Some("未检测到 ChatGPT 登录状态".to_string()),
        );
        return failed(
            "未检测到 ChatGPT 登录状态，已停止写入中转配置。",
            relay_payload(status, None),
        );
    }

    match codex_plus_core::relay_config::apply_relay_config_to_home_with_session_provider(
        &home,
        &relay.base_url,
        &relay.api_key,
        relay.protocol,
        codex_plus_core::protocol_proxy::protocol_proxy_port(),
        codex_plus_core::relay_config::relay_session_provider_from_config(&relay.config_contents),
    ) {
        Ok(result) => {
            finish_codex_app_state_after_provider_switch(
                &home,
                "manager.apply_relay_injection.generated",
            );
            let status = codex_plus_core::relay_config::relay_status_from_home(&home);
            log_relay_apply_result(
                "manager.apply_relay_injection.ok",
                &relay,
                &status,
                result.backup_path.as_ref(),
                None,
            );
            sync_resident_helper();
            ok(
                "中转配置已写入，密钥未在界面明文显示。",
                relay_payload(status, result.backup_path),
            )
        }
        Err(error) => {
            let status = codex_plus_core::relay_config::relay_status_from_home(&home);
            log_relay_apply_result(
                "manager.apply_relay_injection.failed",
                &relay,
                &status,
                None,
                Some(error.to_string()),
            );
            failed(
                &format!("写入中转配置失败：{error}"),
                relay_payload(status, None),
            )
        }
    }
}

fn apply_aggregate_relay_injection_to_home(
    home: &Path,
    session_provider: RelaySessionProvider,
) -> CommandResult<RelayPayload> {
    // 模型聚合需要和普通供应商切换共用 catalog 写盘链路；旧的直接代理
    // 写入路径保留给未开启模型聚合的旧配置和无 settings 测试调用。
    if let Ok(settings) = SettingsStore::default().load() {
        let profile = settings.active_relay_profile();
        if profile.relay_mode == RelayMode::Aggregate
            && settings
                .active_aggregate_relay_profile()
                .is_some_and(|aggregate| aggregate.model_aggregation_enabled)
        {
            match apply_relay_profile_honoring_preservation(home, &profile, &settings) {
                Ok(result) => {
                    let status = codex_plus_core::relay_config::relay_status_from_home(home);
                    let mut message =
                        "聚合供应商配置和模型目录已写入，选中的模型会固定发送到对应成员。"
                            .to_string();
                    if let Some(warning) =
                        codex_plus_core::aggregate_catalog::subagent_conflict_warning(
                            home, &settings,
                        )
                    {
                        message.push_str("\n\n");
                        message.push_str(&warning);
                    }
                    return ok(&message, relay_payload(status, result.backup_path));
                }
                Err(error) => {
                    let status = codex_plus_core::relay_config::relay_status_from_home(home);
                    return failed(
                        &format!("写入聚合供应商配置失败：{error}"),
                        relay_payload(status, None),
                    );
                }
            }
        }
    }
    match codex_plus_core::relay_config::apply_relay_config_to_home_with_session_provider(
        home,
        &codex_plus_core::protocol_proxy::local_responses_proxy_base_url(
            codex_plus_core::protocol_proxy::protocol_proxy_port(),
        ),
        "codex-plus-aggregate",
        codex_plus_core::settings::RelayProtocol::Responses,
        codex_plus_core::protocol_proxy::protocol_proxy_port(),
        session_provider,
    ) {
        Ok(result) => {
            let status = codex_plus_core::relay_config::relay_status_from_home(home);
            ok(
                "聚合供应商配置已写入，真实请求会由本地代理按策略轮转。",
                relay_payload(status, result.backup_path),
            )
        }
        Err(error) => {
            let status = codex_plus_core::relay_config::relay_status_from_home(home);
            failed(
                &format!("写入聚合供应商配置失败：{error}"),
                relay_payload(status, None),
            )
        }
    }
}

#[tauri::command]
pub fn apply_pure_api_injection() -> CommandResult<RelayPayload> {
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    let Ok(_guard) = relay_switch_mutex().lock() else {
        let status = codex_plus_core::relay_config::relay_status_from_home(&home);
        return failed(
            "供应商切换锁已损坏，请重启管理器后再试。",
            relay_payload(status, None),
        );
    };
    let settings = SettingsStore::default().load().unwrap_or_default();
    if !settings.relay_profiles_enabled {
        let status = codex_plus_core::relay_config::relay_status_from_home(&home);
        return failed(
            "供应商配置总开关已关闭，未写入 config.toml / auth.json。",
            relay_payload(status, None),
        );
    }
    prepare_codex_app_state_before_provider_switch(
        &home,
        "manager.apply_pure_api_injection.before",
    );
    let relay = settings.active_relay_profile();
    log_relay_apply_request("manager.apply_pure_api_injection", &settings, &relay);
    if relay_has_complete_files(&relay) {
        return match apply_relay_profile_honoring_preservation(&home, &relay, &settings) {
            Ok(result) => {
                finish_codex_app_state_after_provider_switch(
                    &home,
                    "manager.apply_pure_api_injection.profile",
                );
                let status = codex_plus_core::relay_config::relay_status_from_home(&home);
                log_relay_apply_result(
                    "manager.apply_pure_api_injection.ok",
                    &relay,
                    &status,
                    result.backup_path.as_ref(),
                    None,
                );
                if !status.configured {
                    return failed(
                        "纯 API 配置写入后未检测到完整 custom provider，请检查 config.toml 和供应商 API Key。",
                        relay_payload(status, result.backup_path),
                    );
                }
                sync_resident_helper();
                ok(
                    "已按兼容切换规则切换供应商。",
                    relay_payload(status, result.backup_path),
                )
            }
            Err(error) => {
                let status = codex_plus_core::relay_config::relay_status_from_home(&home);
                log_relay_apply_result(
                    "manager.apply_pure_api_injection.failed",
                    &relay,
                    &status,
                    None,
                    Some(error.to_string()),
                );
                failed(
                    &format!("切换纯 API 配置失败：{error}"),
                    relay_payload(status, None),
                )
            }
        };
    }

    match codex_plus_core::relay_config::apply_pure_api_config_to_home_with_session_provider(
        &home,
        &relay.base_url,
        &relay.api_key,
        relay.protocol,
        codex_plus_core::protocol_proxy::protocol_proxy_port(),
        codex_plus_core::relay_config::relay_session_provider_from_config(&relay.config_contents),
    ) {
        Ok(result) => {
            finish_codex_app_state_after_provider_switch(
                &home,
                "manager.apply_pure_api_injection.generated",
            );
            let status = codex_plus_core::relay_config::relay_status_from_home(&home);
            log_relay_apply_result(
                "manager.apply_pure_api_injection.ok",
                &relay,
                &status,
                result.backup_path.as_ref(),
                None,
            );
            if !status.configured {
                return failed(
                    "纯 API 配置写入后未检测到完整 custom provider，请检查 config.toml 和供应商 API Key。",
                    relay_payload(status, result.backup_path),
                );
            }
            sync_resident_helper();
            ok(
                "纯 API 模式已写入：config.toml 已写入 custom provider，auth.json 已切换为当前供应商。",
                relay_payload(status, result.backup_path),
            )
        }
        Err(error) => {
            let status = codex_plus_core::relay_config::relay_status_from_home(&home);
            log_relay_apply_result(
                "manager.apply_pure_api_injection.failed",
                &relay,
                &status,
                None,
                Some(error.to_string()),
            );
            failed(
                &format!("写入纯 API 模式失败：{error}"),
                relay_payload(status, None),
            )
        }
    }
}

#[tauri::command]
pub fn clear_relay_injection() -> CommandResult<RelayPayload> {
    let home = codex_plus_core::relay_config::default_codex_home_dir();
    let Ok(_guard) = relay_switch_mutex().lock() else {
        let status = codex_plus_core::relay_config::relay_status_from_home(&home);
        return failed(
            "供应商切换锁已损坏，请重启管理器后再试。",
            relay_payload(status, None),
        );
    };
    let settings = SettingsStore::default().load().unwrap_or_default();
    let relay = settings.active_relay_profile();
    log_manager_event("manager.clear_relay_injection.start", json!({}));
    prepare_codex_app_state_before_provider_switch(&home, "manager.clear_relay_injection.before");
    let auth_contents = (relay.relay_mode == codex_plus_core::settings::RelayMode::Official
        && !relay.official_mix_api_key
        && !relay.auth_contents.trim().is_empty())
    .then_some(relay.auth_contents.as_str());
    match codex_plus_core::relay_config::clear_relay_config_to_home_with_auth(&home, auth_contents)
    {
        Ok(result) => {
            finish_codex_app_state_after_provider_switch(
                &home,
                "manager.clear_relay_injection.after",
            );
            let status = codex_plus_core::relay_config::relay_status_from_home(&home);
            log_manager_event(
                "manager.clear_relay_injection.ok",
                json!({
                    "configured": status.configured,
                    "backupPath": result.backup_path.as_ref()
                }),
            );
            ok(
                "已清除 custom 中转 API 模式，并切换到官方 ChatGPT 登录模式。",
                relay_payload(status, result.backup_path),
            )
        }
        Err(error) => {
            let status = codex_plus_core::relay_config::relay_status_from_home(&home);
            log_manager_event(
                "manager.clear_relay_injection.failed",
                json!({
                    "configured": status.configured,
                    "error": error.to_string()
                }),
            );
            failed(
                &format!("清除中转配置失败：{error}"),
                relay_payload(status, None),
            )
        }
    }
}

fn prepare_codex_app_state_before_provider_switch(home: &Path, source: &str) {
    codex_plus_core::codex_app_state::capture_app_state_snapshot_nonfatal(home, source);
}

fn finish_codex_app_state_after_provider_switch(home: &Path, source: &str) {
    codex_plus_core::codex_app_state::sync_app_state_after_provider_switch_nonfatal(home, source);
}

fn relay_has_complete_files(relay: &codex_plus_core::settings::RelayProfile) -> bool {
    if relay.relay_mode == codex_plus_core::settings::RelayMode::Official
        && relay.official_mix_api_key
    {
        return !relay.config_contents.trim().is_empty();
    }
    !relay.config_contents.trim().is_empty() && !relay.auth_contents.trim().is_empty()
}

fn log_relay_apply_request(
    event: &str,
    settings: &BackendSettings,
    relay: &codex_plus_core::settings::RelayProfile,
) {
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(
        event,
        json!({
            "activeRelayId": settings.active_relay_id,
            "relayId": relay.id,
            "relayName": relay.name,
            "relayMode": relay.relay_mode,
            "protocol": relay.protocol,
            "baseUrl": relay.base_url,
            "hasConfigContents": !relay.config_contents.trim().is_empty(),
            "hasAuthContents": !relay.auth_contents.trim().is_empty(),
            "configContainsProxy": relay.config_contents.contains("127.0.0.1:57321")
        }),
    );
}

fn log_relay_apply_result(
    event: &str,
    relay: &codex_plus_core::settings::RelayProfile,
    status: &codex_plus_core::relay_config::RelayStatus,
    backup_path: Option<&String>,
    error: Option<String>,
) {
    log_manager_event(
        event,
        json!({
            "relayId": relay.id,
            "relayName": relay.name,
            "relayMode": relay.relay_mode,
            "protocol": relay.protocol,
            "configured": status.configured,
            "requiresOpenaiAuth": status.requires_openai_auth,
            "hasBearerToken": status.has_bearer_token,
            "backupPath": backup_path,
            "error": error
        }),
    );
}

fn log_manager_event(event: &str, detail: Value) {
    let _ = codex_plus_core::diagnostic_log::append_diagnostic_log(event, detail);
}

fn sanitize_manager_event(event: &str) -> String {
    let suffix = event
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    let suffix = suffix.trim_matches(['.', '_', '-']).trim();
    if suffix.is_empty() {
        "manager.ui.event".to_string()
    } else if suffix.starts_with("manager.") {
        suffix.to_string()
    } else {
        format!("manager.ui.{suffix}")
    }
}

fn relay_payload(
    status: codex_plus_core::relay_config::RelayStatus,
    backup_path: Option<String>,
) -> RelayPayload {
    RelayPayload {
        authenticated: status.authenticated,
        auth_source: status.auth_source,
        account_label: status.account_label,
        config_path: status.config_path,
        configured: status.configured,
        requires_openai_auth: status.requires_openai_auth,
        has_bearer_token: status.has_bearer_token,
        backup_path,
    }
}

fn relay_switch_payload(
    settings: BackendSettings,
    status: codex_plus_core::relay_config::RelayStatus,
    backup_path: Option<String>,
) -> RelaySwitchPayload {
    RelaySwitchPayload {
        settings,
        relay: relay_payload(status, backup_path),
        settings_path: codex_plus_core::paths::default_settings_path()
            .to_string_lossy()
            .to_string(),
        user_scripts: user_script_inventory(),
        live_conflict: None,
    }
}

fn relay_switch_mutex() -> &'static Mutex<()> {
    static RELAY_SWITCH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    RELAY_SWITCH_LOCK.get_or_init(|| Mutex::new(()))
}

/// 串行化会改写 Codex live 配置的后台启动流程与用户发起的切换 / 重启。
///
/// 管理器启动时网关恢复和 Codex 自动启动可能同时进行。两条路径都可能写
/// `config.toml`，若没有同一把锁，app-server 可能在配置落盘前已经读取旧配置。
pub(crate) fn with_relay_switch_lock<T>(action: impl FnOnce() -> T) -> T {
    let guard = relay_switch_mutex()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let result = action();
    drop(guard);
    result
}

fn empty_context_entries() -> codex_plus_core::relay_config::CodexContextEntries {
    codex_plus_core::relay_config::CodexContextEntries {
        mcp_servers: Vec::new(),
        skills: Vec::new(),
        plugins: Vec::new(),
    }
}

fn relay_files_payload_from_home(home: &std::path::Path) -> anyhow::Result<RelayFilesPayload> {
    let config_path = home.join("config.toml");
    let auth_path = home.join("auth.json");
    Ok(RelayFilesPayload {
        config_path: config_path.to_string_lossy().to_string(),
        auth_path: auth_path.to_string_lossy().to_string(),
        config_contents: read_optional_text_file(&config_path)?,
        auth_contents: read_optional_text_file(&auth_path)?,
    })
}

fn save_relay_file_in_home(
    home: &std::path::Path,
    kind: &str,
    contents: &str,
) -> anyhow::Result<()> {
    let path = match kind {
        "config" => home.join("config.toml"),
        "auth" => home.join("auth.json"),
        other => anyhow::bail!("未知配置文件类型：{other}"),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // 与供应商切换同一写法：原子替换，避免运行中的 Codex 读到半截文件（#2621）。
    codex_plus_core::settings::atomic_write_secret(&path, contents.as_bytes())?;
    Ok(())
}

fn prepare_relay_file_contents(
    kind: &str,
    contents: &str,
    profile: &RelayProfile,
) -> anyhow::Result<String> {
    if kind == "config" {
        return codex_plus_core::relay_config::apply_deepseek_responses_compatibility(
            profile, contents,
        );
    }
    Ok(contents.to_string())
}

pub(crate) fn read_optional_text_file(path: &std::path::Path) -> anyhow::Result<String> {
    match std::fs::read_to_string(path) {
        Ok(contents) => Ok(contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error.into()),
    }
}

fn ads_payload(payload: Value) -> AdsPayload {
    AdsPayload {
        version: payload.get("version").and_then(Value::as_u64).unwrap_or(1),
        ads: payload
            .get("ads")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        top_ad: payload.get("topAd").cloned(),
        top_ads: payload
            .get("topAds")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    }
}

fn open_url(url: &str) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        codex_plus_core::windows_open_url(url)
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|error| anyhow::anyhow!("启动系统浏览器失败：{error}"))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|error| anyhow::anyhow!("启动系统浏览器失败：{error}"))
    }
}

fn settings_payload(message: &str, failure_context: &str) -> CommandResult<SettingsPayload> {
    match settings_payload_value() {
        Ok(payload) => ok(message, payload),
        Err((error, payload)) => failed(&format!("{failure_context}：{error}"), payload),
    }
}

fn settings_payload_value() -> Result<SettingsPayload, (anyhow::Error, SettingsPayload)> {
    let store = SettingsStore::default();
    let settings_path = codex_plus_core::paths::default_settings_path()
        .to_string_lossy()
        .to_string();
    match store.load() {
        Ok(settings) => Ok(SettingsPayload {
            revision: settings.settings_revision.clone(),
            settings,
            settings_path,
            user_scripts: user_script_inventory(),
        }),
        Err(error) => Err((
            error,
            SettingsPayload {
                revision: String::new(),
                settings: BackendSettings::default(),
                settings_path,
                user_scripts: user_script_inventory(),
            },
        )),
    }
}

fn fallback_settings_payload() -> SettingsPayload {
    settings_with_user_scripts(user_script_inventory())
}

fn settings_with_user_scripts(user_scripts: Value) -> SettingsPayload {
    SettingsPayload {
        revision: SettingsStore::default().revision().unwrap_or_default(),
        settings: SettingsStore::default().load().unwrap_or_default(),
        settings_path: codex_plus_core::paths::default_settings_path()
            .to_string_lossy()
            .to_string(),
        user_scripts,
    }
}

fn user_script_inventory() -> Value {
    default_user_script_manager().inventory().unwrap_or_else(inventory_read_error)
}

fn inventory_read_error(error: anyhow::Error) -> Value {
    json!({ "scripts": [], "error": error.to_string() })
}

fn failed_script_market_payload(message: &str) -> ScriptMarketPayload {
    ScriptMarketPayload {
        market: json!({
            "status": "failed",
            "message": message,
            "indexUrl": script_market::DEFAULT_MARKET_INDEX_URL,
            "updatedAt": "",
            "scripts": []
        }),
        user_scripts: user_script_inventory(),
    }
}

fn script_market_payload_from_manifest(
    manifest: &ScriptMarketManifest,
    status: &str,
    message: &str,
) -> ScriptMarketPayload {
    let user_scripts = user_script_inventory();
    let installed = installed_market_versions(&user_scripts);
    let scripts = manifest
        .scripts
        .iter()
        .map(|script| market_script_payload(script, &installed))
        .collect::<Vec<_>>();
    // 精选拓展包（含官方）与已装但被下架的拓展。
    let (packages, blocked_installed) =
        script_market::market_packages_payload(&default_user_script_manager(), manifest);
    ScriptMarketPayload {
        market: json!({
            "status": status,
            "message": message,
            "indexUrl": script_market::DEFAULT_MARKET_INDEX_URL,
            "updatedAt": manifest.updated_at.clone().unwrap_or_default(),
            "scripts": scripts,
            "packages": packages,
            "blocked": manifest.blocked,
            "blockedInstalled": blocked_installed
        }),
        user_scripts,
    }
}

fn installed_market_versions(user_scripts: &Value) -> BTreeMap<String, String> {
    user_scripts
        .get("scripts")
        .and_then(Value::as_array)
        .map(|scripts| {
            scripts
                .iter()
                .filter_map(|script| {
                    let id = script.get("market_id").and_then(Value::as_str)?;
                    if id.is_empty() {
                        return None;
                    }
                    let version = script
                        .get("version")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    Some((id.to_string(), version))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn market_script_payload(script: &MarketScript, installed: &BTreeMap<String, String>) -> Value {
    let installed_version = installed.get(&script.id).cloned().unwrap_or_default();
    let is_installed = !installed_version.is_empty();
    json!({
        "id": script.id,
        "name": script.name,
        "description": script.description,
        "version": script.version,
        "author": script.author,
        "tags": script.tags,
        "homepage": script.homepage,
        "script_url": script.script_url,
        "updatedAt": script.updated_at,
        "installed": is_installed,
        "installedVersion": installed_version,
        "updateAvailable": is_installed && installed.get(&script.id).map(|version| version != &script.version).unwrap_or(false)
    })
}

pub(crate) fn default_user_script_manager() -> UserScriptManager {
    // 目录算法统一在 core，启动器、本地代理、钩子分发共用同一份。
    codex_plus_core::user_scripts::default_user_script_manager()
}

fn diagnostics_report(windows_crashes: Option<Value>, layout: Option<Value>) -> String {
    let (codex_app_path, entrypoints, latest_launch, runtime_health) = load_overview_payload();
    let overview = ok(
        "概览已加载。",
        OverviewPayload {
            codex_version: codex_app_path
                .as_deref()
                .and_then(codex_plus_core::app_paths::codex_app_version),
            codex_app: path_state(codex_app_path),
            silent_shortcut: shortcut_state(entrypoints.silent_shortcut),
            management_shortcut: shortcut_state(entrypoints.management_shortcut),
            latest_launch,
            runtime_health,
            current_version: codex_plus_core::version::VERSION.to_string(),
            update_status: "not_checked".to_string(),
            settings_path: codex_plus_core::paths::default_settings_path()
                .to_string_lossy()
                .to_string(),
            logs_path: codex_plus_core::paths::default_diagnostic_log_path()
                .to_string_lossy()
                .to_string(),
        },
    );
    let settings = SettingsStore::default().load().unwrap_or_default();
    let generated_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let mut report = json!({
        "generatedAtMs": generated_at_ms,
        "version": codex_plus_core::version::VERSION,
        "overview": overview.payload,
        // 报告会被整段贴进 issue：设置里的 Key、登录 token 一律打码（#3129）。
        "settings": codex_plus_core::diagnostic_redaction::redact_report_value(
            serde_json::to_value(&settings).unwrap_or_default()
        ),
        "logs": {
            "diagnosticLogPath": codex_plus_core::paths::default_diagnostic_log_path(),
            "latestStatusPath": codex_plus_core::paths::default_latest_status_path()
        },
        "platform": {
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH
        }
    });
    if let Some(summary) = windows_crashes {
        report["windowsCrashes"] = summary;
    }
    if let Some(snapshot) = layout {
        report["codexLayout"] = snapshot;
    }
    serde_json::to_string_pretty(&report)
        .unwrap_or_else(|error| format!("诊断报告序列化失败：{error}"))
}

fn load_overview_payload() -> (
    Option<PathBuf>,
    install::EntryPointState,
    Option<LaunchStatus>,
    crate::runtime_health::RuntimeHealth,
) {
    let settings = SettingsStore::default().load().unwrap_or_default();
    let latest = StatusStore::default().load_latest().unwrap_or(None);
    let runtime_health = crate::runtime_health::inspect(&settings, latest.as_ref());
    (
        codex_plus_core::app_paths::resolve_codex_app_dir_with_saved(
            None,
            Some(settings.codex_app_path.as_str()),
        ),
        install::inspect_entrypoints(),
        latest,
        runtime_health,
    )
}

fn install_background_failure(action: &str, error: impl std::fmt::Display) -> InstallActionResult {
    let state = install::inspect_entrypoints();
    InstallActionResult {
        status: "failed".to_string(),
        message: format!("{action}后台任务失败：{error}"),
        silent_shortcut: state.silent_shortcut,
        management_shortcut: state.management_shortcut,
    }
}

fn watcher_payload() -> WatcherPayload {
    let flag = codex_plus_core::watcher::default_watcher_disabled_flag();
    WatcherPayload {
        enabled: codex_plus_core::watcher::watcher_is_installed() && !flag.exists(),
        disabled_flag: flag.to_string_lossy().to_string(),
        start_minimized: codex_plus_core::watcher::watcher_start_minimized(),
        start_codex: codex_plus_core::watcher::watcher_start_codex(),
        start_codex_on_open: codex_plus_core::watcher::watcher_start_codex_on_open(),
    }
}

const MAX_LOG_TAIL_READ_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone)]
struct TailRead {
    text: String,
    truncated: bool,
    file_size: u64,
}

fn read_tail(path: &Path, max_lines: usize) -> std::io::Result<TailRead> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TailRead {
                text: String::new(),
                truncated: false,
                file_size: 0,
            });
        }
        Err(error) => return Err(error),
    };
    let file_size = file.metadata()?.len();
    if max_lines == 0 || file_size == 0 {
        return Ok(TailRead {
            text: String::new(),
            truncated: false,
            file_size,
        });
    }

    let read_len = MAX_LOG_TAIL_READ_BYTES.min(file_size);
    let start = file_size - read_len;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity(read_len as usize);
    file.read_to_end(&mut bytes)?;
    let truncated = start > 0;
    if truncated {
        if let Some(pos) = bytes.iter().position(|byte| *byte == b'\n') {
            bytes.drain(..=pos);
        }
    }

    let contents = String::from_utf8_lossy(&bytes);
    let mut lines = contents.lines().rev().take(max_lines).collect::<Vec<_>>();
    lines.reverse();
    Ok(TailRead {
        text: lines.join("\n"),
        truncated,
        file_size,
    })
}

fn path_state(path: Option<PathBuf>) -> PathState {
    match path {
        Some(path) => PathState {
            status: "found".to_string(),
            path: Some(path.to_string_lossy().to_string()),
        },
        None => PathState {
            status: "missing".to_string(),
            path: None,
        },
    }
}

fn shortcut_state(shortcut: install::ShortcutState) -> PathState {
    PathState {
        status: if shortcut.installed {
            "installed".to_string()
        } else {
            "missing".to_string()
        },
        path: shortcut.path,
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestVlmRequest {
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub image_encoding: String,
    pub image_data_url: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestVlmResult {
    pub vlm_status: String,
    pub http_code: Option<u16>,
    pub duration_ms: u64,
    pub error: Option<String>,
    pub description: Option<String>,
    pub model: String,
    pub raw_request: Option<String>,
    pub raw_response: Option<String>,
}

/// 用表单当前 VLM 配置 + 用户上传图片（data URL 或 HTTP 图片 URL）测试 VLM 可用性。
/// 支持复用已配置供应商、指定 VLM 协议（Chat/Anthropic/Responses）与图片编码方式；
/// 失败也返回结构化 payload 供前端渲染精确诊断。
#[tauri::command]
pub async fn test_vlm(
    window: tauri::WebviewWindow,
    request: TestVlmRequest,
) -> CommandResult<TestVlmResult> {
    if window.label() != crate::MAIN_WINDOW_LABEL {
        return failed(
            "请从管理器主窗口操作。",
            TestVlmResult {
                vlm_status: "client_error".to_string(),
                http_code: None,
                duration_ms: 0,
                error: Some("请从管理器主窗口操作。".to_string()),
                description: None,
                model: request.model,
                raw_request: None,
                raw_response: None,
            },
        );
    }
    test_vlm_impl(request).await
}

async fn test_vlm_impl(request: TestVlmRequest) -> CommandResult<TestVlmResult> {
    // 所有编码都接受 HTTP(S) 输入。Data URL / Base64 由真实请求共用的准备步骤下载并转码。
    if let Err(reason) =
        codex_plus_core::vision::validate_vlm_test_image(&request.image_data_url, true)
    {
        return failed(
            "VLM 测试失败：invalid_image",
            TestVlmResult {
                vlm_status: "invalid_image".to_string(),
                http_code: None,
                duration_ms: 0,
                error: Some(reason),
                description: None,
                model: request.model,
                raw_request: None,
                raw_response: None,
            },
        );
    }
    let config = codex_plus_core::vision::resolve_vlm_config_from_input(
        codex_plus_core::vision::VlmConfigInput {
            provider_id: &request.provider_id,
            protocol: &request.protocol,
            image_encoding: &request.image_encoding,
            api_key: &request.api_key,
            model: &request.model,
            base_url: &request.base_url,
        },
    );
    let effective_model = config.model.clone();
    if !config.is_complete() {
        let reason = config
            .resolution_error
            .unwrap_or_else(|| "VLM 配置不完整：请补充模型、地址或复用已配置的供应商".to_string());
        return failed(
            "VLM 测试失败：client_error",
            TestVlmResult {
                vlm_status: "client_error".to_string(),
                http_code: None,
                duration_ms: 0,
                error: Some(reason),
                description: None,
                model: effective_model,
                raw_request: None,
                raw_response: None,
            },
        );
    }
    let user_agent = if config.protocol.effective()
        == codex_plus_core::vision::VlmProtocol::AnthropicMessages
        && config.anthropic_impersonate_claude_code
    {
        codex_plus_core::anthropic_bridge::CLAUDE_CODE_USER_AGENT
    } else {
        config.user_agent.as_str()
    };
    let client = match codex_plus_core::http_client::vlm_http_client_for(
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(30),
        user_agent,
        codex_plus_core::http_client::RelayProxy::Address {
            url: config.proxy.as_deref(),
            no_proxy: config.proxy_no_proxy.as_deref(),
        },
    ) {
        Ok(c) => c,
        Err(e) => {
            // 加固 spec §4.2：client_error 路径的顶层 message 和 error 字段均过脱敏，全仓库一条规则
            let redacted =
                codex_plus_core::vision::redact_secrets(&e.to_string(), &config.api_key);
            return failed(
                &format!("VLM HTTP 客户端构建失败：{redacted}"),
                TestVlmResult {
                    vlm_status: "client_error".to_string(),
                    http_code: None,
                    duration_ms: 0,
                    error: Some(redacted),
                    description: None,
                    model: effective_model,
                    raw_request: None,
                    raw_response: None,
                },
            );
        }
    };
    let outcome =
        codex_plus_core::vision::test_vlm_once(&config, &request.image_data_url, &client).await;
    let result = TestVlmResult {
        vlm_status: outcome.status.clone(),
        http_code: outcome.http_code,
        duration_ms: outcome.duration_ms,
        error: outcome.error,
        description: outcome.text,
        model: effective_model,
        raw_request: outcome.raw_request,
        raw_response: outcome.raw_response,
    };
    if outcome.status == "ok" {
        ok("VLM 测试成功。", result)
    } else {
        failed(&format!("VLM 测试失败：{}", outcome.status), result)
    }
}

pub(crate) fn ok<T: Serialize>(message: &str, payload: T) -> CommandResult<T> {
    CommandResult {
        status: "ok".to_string(),
        message: message.to_string(),
        payload,
    }
}

pub(crate) fn failed<T: Serialize>(message: &str, payload: T) -> CommandResult<T> {
    CommandResult {
        status: "failed".to_string(),
        message: message.to_string(),
        payload,
    }
}

/// 「功能降级但流程可继续」：与 `failed` 区分开，让调用方能继续走后面的步骤，
/// 同时仍然把原因提示给用户（issue #618 的回填跳过即属此列）。
fn degraded<T: Serialize>(message: &str, payload: T) -> CommandResult<T> {
    CommandResult {
        status: "degraded".to_string(),
        message: message.to_string(),
        payload,
    }
}

// Hold ownership across stop and config sync, then release before the successor starts.
fn ensure_provider_sync_is_idle_before_stop()
-> Result<codex_plus_data::ProviderSyncLifecycleGuard, String> {
    codex_plus_data::try_acquire_provider_sync_lifecycle_guard(None)
        .map_err(|error| format!("历史会话同步正在进行或锁不可用，未执行重启；请稍后重试：{error}"))
}

fn default_debug_port() -> u16 {
    9229
}

fn default_helper_port() -> u16 {
    57321
}

/// 查询主 Codex 窗口「锁定完全访问权限」（机器级 requirements.toml）状态（#3448）。
#[tauri::command]
pub fn get_full_access_lock_status() -> CommandResult<codex_plus_core::requirements_lock::RequirementsLockStatus> {
    let path = codex_plus_core::requirements_lock::default_requirements_path();
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    let status = codex_plus_core::requirements_lock::status_at(&path, &state_dir);
    CommandResult {
        status: "ok".to_string(),
        message: "已读取权限锁定状态".to_string(),
        payload: status,
    }
}

/// 开启或关闭主 Codex 窗口「锁定完全访问权限」（机器级 requirements.toml，#3448）。
#[tauri::command]
pub fn set_full_access_lock(
    window: tauri::WebviewWindow,
    enabled: bool,
) -> CommandResult<codex_plus_core::requirements_lock::RequirementsLockStatus> {
    let path = codex_plus_core::requirements_lock::default_requirements_path();
    let state_dir = codex_plus_core::paths::default_app_state_dir();
    if window.label() != crate::MAIN_WINDOW_LABEL {
        let status = codex_plus_core::requirements_lock::status_at(&path, &state_dir);
        return CommandResult {
            status: "failed".to_string(),
            message: "请从管理器主窗口操作。".to_string(),
            payload: status,
        };
    }
    let result = if enabled {
        codex_plus_core::requirements_lock::enable_at(&path, &state_dir)
    } else {
        codex_plus_core::requirements_lock::disable_at(&path, &state_dir)
    };
    match result {
        Ok(status) => CommandResult {
            status: "ok".to_string(),
            message: if enabled {
                "已写入机器级 requirements.toml 锁定完全访问权限，重启 Codex 后生效。"
            } else if status.locked {
                "当前机器级策略由用户设置，默认权限仍为完全访问。"
            } else {
                "已解除完全访问权限锁定并还原策略文件，重启 Codex 后生效。"
            }
            .to_string(),
            payload: status,
        },
        Err(error) => {
            let status = codex_plus_core::requirements_lock::status_at(&path, &state_dir);
            CommandResult {
                status: "failed".to_string(),
                message: error.to_string(),
                payload: status,
            }
        }
    }
}

fn default_log_lines() -> usize {
    200
}

#[cfg(test)]
mod tests {
    #[test]
    fn vlm_data_url_encoding_accepts_remote_image_input() {
        // 留空模型和地址，让 IPC 校验通过后停在配置检查，不访问网络。
        for (url, expected) in [
            ("https://example.test/image.png", "client_error"),
            ("ftp://example.test/image.png", "invalid_image"),
        ] {
            let request = serde_json::from_value(serde_json::json!({
                "imageEncoding": "dataUrl",
                "imageDataUrl": url,
            }))
            .unwrap();
            let result = tauri::async_runtime::block_on(super::test_vlm_impl(request));
            assert_eq!(result.payload.vlm_status, expected);
        }
    }

    #[test]
    fn weixin_import_directory_checks_local_path_and_outbound_policy() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_string_lossy().into_owned();
        let check = super::weixin_connect_check_import_directory;
        assert!(check(path.clone(), String::new(), false).is_ok());
        assert!(check(root.path().join("missing").to_string_lossy().into_owned(), String::new(), false)
            .unwrap_err().contains("不存在或无法访问"));
        assert!(check(path, "*".into(), true).unwrap_err().contains("允许的微信用户 ID"));
    }

    #[test]
    fn weixin_qr_persists_the_bound_user_separately_from_allowed_contacts() {
        let root = tempfile::tempdir().unwrap();
        let store = super::SettingsStore::new(root.path().join("settings.json"));
        let mut settings = store.load().unwrap();
        settings.weixin_connect_allow_from = "owner,guest".into();
        let session = super::WeixinQrSession {
            base_url: "https://example.invalid".into(),
            route_tag: String::new(),
            qr_code: "fixture".into(),
            qr_content: String::new(),
            qr_svg: String::new(),
        };
        let status = codex_plus_core::connect::weixin::WeixinQrStatus {
            bot_token: "fixture".into(),
            ilink_bot_id: "account".into(),
            ilink_user_id: "owner".into(),
            ..Default::default()
        };
        super::save_weixin_qr_settings(&store, &mut settings, &session, &status).unwrap();
        let saved = store.load().unwrap();
        assert_eq!(saved.weixin_connect_linked_user_id, "owner");
        assert_eq!(saved.weixin_connect_allow_from, "owner,guest");
        assert_eq!(saved.settings_revision, settings.settings_revision);
        store.update(serde_json::json!({"weixinConnectAllowFrom": "guest"})).unwrap();
        assert!(super::save_weixin_qr_settings(&store, &mut settings, &session, &status).is_err());
        assert_eq!(store.load().unwrap().weixin_connect_allow_from, "guest");
    }

    #[tokio::test]
    async fn weixin_qr_late_start_and_poll_cannot_replace_a_fresher_session() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};
        use tokio::time::{Duration, timeout};

        async fn accept(listener: &TcpListener) -> TcpStream {
            let (mut socket, _) = timeout(Duration::from_secs(5), listener.accept()).await.unwrap().unwrap();
            let mut input = [0; 1024];
            let size = socket.read(&mut input).await.unwrap();
            assert!(input[..size].starts_with(b"GET "));
            socket
        }

        async fn respond(mut socket: TcpStream, body: &str) {
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let start = || tokio::spawn(super::weixin_connect_qr_start(base.clone(), String::new()));
        let first = start();
        let slow = accept(&listener).await;
        let second = start();
        respond(accept(&listener).await, r#"{"qrcode":"two","qrcode_img_content":"second"}"#).await;
        let newer = second.await.unwrap();
        assert_eq!(newer.payload.qr_content, "second");
        respond(slow, r#"{"qrcode":"one","qrcode_img_content":"first"}"#).await;
        assert_eq!(first.await.unwrap().payload.qr_status, "missing");
        let poll = tokio::spawn(super::weixin_connect_qr_status(Some(newer.payload.qr_generation)));
        let delayed_status = accept(&listener).await;
        let third = start();
        respond(accept(&listener).await, r#"{"qrcode":"three","qrcode_img_content":"third"}"#).await;
        let newest = third.await.unwrap();
        respond(delayed_status, r#"{"status":"scaned"}"#).await;
        assert_eq!(poll.await.unwrap().payload.qr_status, "missing");
        let stale = super::weixin_connect_qr_status(Some(newer.payload.qr_generation)).await;
        assert_eq!(stale.payload.qr_status, "missing");
        let poll = tokio::spawn(super::weixin_connect_qr_status(Some(newest.payload.qr_generation)));
        respond(accept(&listener).await, "invalid JSON").await;
        let failed = poll.await.unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.payload.qr_status, "failed");
        assert_eq!(failed.payload.qr_content, "third");
        assert!(super::weixin_qr_state().session.is_none());
    }

    #[test]
    fn claude_sensevoice_entry_asks_before_replacing_a_remote_dictation_setup() {
        use codex_plus_core::settings::{DictationProvider, DictationSettings};
        // 默认（没开、没 Key）：没有可丢的配置，直接换。
        let mut dictation = DictationSettings::default();
        assert!(!super::dictation_has_remote_setup(&dictation));
        // 开着远程服务，或填过 Key / Key 环境变量：先问。
        dictation.enabled = true;
        assert!(super::dictation_has_remote_setup(&dictation));
        dictation.enabled = false;
        dictation.api_key = "sk-test".into();
        assert!(super::dictation_has_remote_setup(&dictation));
        dictation.api_key.clear();
        dictation.api_key_env = "GROQ_API_KEY".into();
        assert!(super::dictation_has_remote_setup(&dictation));
        // 已经是 SenseVoice：重新校验不用问。
        dictation.enabled = true;
        dictation.provider = DictationProvider::SenseVoice;
        assert!(!super::dictation_has_remote_setup(&dictation));
    }

    #[test]
    fn multi_instance_user_data_respects_explicit_electron_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("electron data");
        let state = temp.path().join("manager state");
        let first = multi_instance_user_data_dir_with_root(
            "instance-a",
            Some(root.clone()),
            Some(state.clone()),
        );
        let second = multi_instance_user_data_dir_with_root(
            "instance-b",
            Some(root.clone()),
            Some(state.clone()),
        );
        let multi_root = root.parent().unwrap().join("electron data-multi");
        assert_eq!(first, multi_root.join("instance-a"));
        assert_eq!(second, multi_root.join("instance-b"));
        assert_ne!(first, second);
        assert!(!first.exists());
        assert!(!state.exists());
    }

    #[test]
    fn multi_instance_user_data_uses_explicit_state_before_legacy_layout() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("manager state");
        let expected = state.join("codex-multi/instance-a/user-data");
        assert_eq!(
            multi_instance_user_data_dir_with_root("instance-a", None, Some(state.clone())),
            expected
        );
        assert!(!state.exists());
    }

    #[test]
    fn multi_instance_roots_cover_every_layout_and_never_the_main_user_data() {
        // #3160：停止主实例时按这些根跳过多开窗口；三种布局下每个实例目录都要落在某个根之下。
        let temp = tempfile::tempdir().unwrap();
        let electron = temp.path().join("Codex");
        let state = temp.path().join("state");
        for (electron_root, state_root) in [
            (Some(electron.clone()), None),
            (None, Some(state.clone())),
            (None, None),
        ] {
            let roots =
                multi_instance_user_data_roots_with(electron_root.clone(), state_root.clone());
            let dir = multi_instance_user_data_dir_with_root("relay-a", electron_root, state_root);
            assert!(
                roots.iter().any(|root| dir.starts_with(root) && dir != *root),
                "{dir:?} 不在 {roots:?} 之下"
            );
            // 主实例 userData 与多开根同级，不能被当成多开。
            assert!(roots.iter().all(|root| !electron.starts_with(root)), "{roots:?}");
        }
        assert!(
            multi_instance_user_data_roots_with(Some(electron.clone()), None)
                .contains(&temp.path().join("Codex-multi"))
        );
    }

    #[test]
    fn multi_instance_user_data_without_override_keeps_default_layout() {
        let expected = codex_plus_core::user_dirs::BaseDirs::new()
            .map(|dirs| {
                dirs.data_local_dir()
                    .join("CodexPlusPlus")
                    .join("multi")
                    .join("instance-a")
            })
            .unwrap_or_else(|| {
                codex_plus_core::paths::default_app_state_dir()
                    .join("user-data")
                    .join("instance-a")
            });
        assert_eq!(
            multi_instance_user_data_dir_with_root("instance-a", None, None),
            expected
        );
        assert_eq!(
            multi_instance_user_data_dir_with_root(
                "instance-a",
                Some(PathBuf::new()),
                Some(PathBuf::new())
            ),
            expected
        );
    }

    use super::*;

    fn reload_in_both_orders(
        results: impl Fn() -> Vec<(u16, anyhow::Result<Value>)>,
        check: impl Fn(CommandResult<Value>),
    ) {
        for reverse in [false, true] {
            let mut instances = results();
            if reverse {
                instances.reverse();
            }
            check(summarize_user_script_reload(instances, || {
                json!({"scripts": [{"key": "a", "status": "not_loaded"}]})
            }));
        }
    }

    #[test]
    fn user_script_reload_uses_latest_switches_and_reports_unreadable_inventory() {
        let early = json!({
            "enabled": true, "claude_enabled": false, "skip_next_start": false,
            "scripts": [{"key": "a", "status": "loaded"}]
        });
        let later = json!({"scripts": [{"key": "a", "status": "not_loaded"}]});
        let result = summarize_user_script_reload(vec![(9222, Ok(early.clone())), (9223, Ok(later))], || {
            json!({"enabled": true, "claude_enabled": true, "skip_next_start": true})
        });
        assert_eq!(result.payload["scripts"][0]["status"], "loaded");
        assert_eq!(result.payload["skip_next_start"], true);
        assert_eq!(result.payload["claude_enabled"], true);

        let unreadable = summarize_user_script_reload(vec![(9222, Ok(early))], || {
            inventory_read_error(anyhow::anyhow!("fixture unreadable"))
        });
        assert_eq!(unreadable.status, "failed");
        assert_eq!(unreadable.payload["error"], "fixture unreadable");
        assert!(unreadable.payload.get("enabled").is_none());
    }

    #[test]
    fn user_script_reload_keeps_failures_by_key_in_either_instance_order() {
        let loaded = json!({"reload_mode": "scripts", "scripts": [
            {"key": "a", "status": "loaded"}, {"key": "b", "status": "loaded"}
        ]});
        let failed = json!({"reload_mode": "scripts", "scripts": [
            {"key": "b", "status": "failed", "error": "boom"}, {"key": "a", "status": "loaded"}
        ]});
        reload_in_both_orders(
            || vec![(9222, Ok(loaded.clone())), (9223, Ok(failed.clone()))],
            |result| {
                assert_eq!(result.status, "failed");
                assert!(result.message.contains("部分脚本执行失败"));
                let rows = result.payload["scripts"].as_array().unwrap();
                assert_eq!(rows.len(), 2);
                assert!(rows.iter().any(|row| row["key"] == "a" && row["status"] == "loaded"));
                assert!(rows.iter().any(|row| row["key"] == "b" && row["status"] == "failed" && row["error"] == "boom"));
            },
        );
    }

    #[test]
    fn user_script_reload_reports_page_refresh_in_either_instance_order() {
        let loaded = json!({"reload_mode": "scripts", "scripts": [{"key": "a", "status": "loaded"}]});
        let page = json!({"reload_mode": "page", "scripts": [{"key": "a", "status": "not_loaded"}]});
        reload_in_both_orders(
            || vec![(9222, Ok(loaded.clone())), (9223, Ok(page.clone()))],
            |result| {
                assert_eq!(result.status, "ok");
                assert!(result.message.contains("已请求刷新"));
                assert_eq!(result.payload["reload_mode"], "page");
                assert_eq!(result.payload["scripts"][0]["status"], "loaded");
            },
        );
    }

    #[test]
    fn user_script_reload_preserves_errors_and_page_requests_despite_timeouts() {
        use codex_plus_core::user_scripts::ReloadOutcomeUnknown;
        let page = json!({"reload_mode": "page", "scripts": [{"key": "a", "status": "not_loaded"}]});
        reload_in_both_orders(
            || vec![(9222, Ok(page.clone())), (9223, Err(ReloadOutcomeUnknown.into()))],
            |result| {
                assert_eq!(result.status, "warning");
                assert!(result.message.contains("超时") && result.message.contains("已请求刷新"));
                assert_eq!(result.payload["scripts"][0]["status"], "unknown");
            },
        );
        reload_in_both_orders(
            || vec![
                (9222, Err(ReloadOutcomeUnknown.into())),
                (9223, Err(anyhow::anyhow!("offline"))),
                (9224, Ok(page.clone())),
                (9225, Ok(json!({"reload_mode": "scripts", "scripts": [
                    {"key": "a", "status": "failed", "error": "boom"}
                ]}))),
            ],
            |result| {
                assert_eq!(result.status, "failed");
                for detail in ["超时", "offline", "已请求刷新", "部分脚本执行失败"] {
                    assert!(result.message.contains(detail), "{}", result.message);
                }
                assert_eq!(result.payload["reload_mode"], "page");
                assert_eq!(result.payload["scripts"][0]["status"], "failed");
                assert_eq!(result.payload["scripts"][0]["error"], "boom");
            },
        );
    }

    #[test]
    fn user_script_reload_preserves_timeout_fallback_and_no_instance_failure() {
        let fallback = || json!({"scripts": [{"key": "a", "status": "not_loaded"}]});
        let timeout = codex_plus_core::user_scripts::ReloadOutcomeUnknown;
        let result = summarize_user_script_reload(vec![(9222, Err(timeout.into()))], fallback);
        assert_eq!(result.status, "warning");
        assert_eq!(result.payload["scripts"][0]["status"], "unknown");
        let result = summarize_user_script_reload(Vec::new(), fallback);
        assert_eq!(result.status, "failed");
        assert_eq!(result.payload, fallback());
    }

    #[test]
    fn multi_instance_commands_reject_main_with_the_real_controls() {
        let mut request = CodexMultiInstanceRequest {
            instance_id: " main ".into(),
            generation: 0,
            started_at_ms: 0,
            pid: None,
        };
        let stop = stop_codex_multi_instance_blocking(&request);
        assert_eq!(stop.status, "failed");
        assert_eq!(stop.message, "主 Codex 请使用侧栏的「停止 Codex」。");
        assert!(stop.payload.instances.is_empty());

        request.instance_id = "main".into();
        let restart = restart_codex_multi_instance_blocking(&request);
        assert_eq!(restart.status, "failed");
        assert_eq!(restart.message, "主 Codex 请使用顶部的「重启 Codex」。");
    }

    #[test]
    fn skill_update_rejects_changed_paths_and_rebinding_to_the_same_path() {
        let temp = tempfile::tempdir().unwrap();
        let base = codex_plus_core::skills::SkillsManager::new(
            temp.path().join("source"), temp.path().join("backups"),
            temp.path().join("state.json"), temp.path().join("home"),
        );
        let a = base.clone().with_agent_dirs(vec![("pencil".into(), temp.path().join("a/skills"))]);
        let b = base.clone().with_agent_dirs(vec![("pencil".into(), temp.path().join("b/skills"))]);
        assert!(check_skill_update_paths(&a, 3, &a, 3).is_ok());
        assert!(check_skill_update_paths(&a, 3, &a, 5).is_err());
        assert!(check_skill_update_paths(&a, 3, &b, 3).is_err());
        assert!(check_skill_update_paths(&a, 3, &base, 3).is_err());
    }

    #[test]
    fn skill_install_failure_message_preserves_the_error_chain() {
        let error = anyhow::anyhow!("root cause")
            .context("download context")
            .context("repository context");
        assert_eq!(
            skill_install_failure_message("update failed", &error),
            "update failed：repository context: download context: root cause"
        );
    }

    #[test]
    fn skill_repo_fallback_does_not_replace_an_existing_target() {
        let repo = codex_plus_core::skills::parse_repo_key("acme/kit@master").unwrap();
        let repos = [repo];
        assert!(skill_repo_target_conflicts(&repos, "acme/kit@master", None));
        assert!(skill_repo_target_conflicts(&repos, "acme/kit@master", Some("acme/kit@main")));
        assert!(!skill_repo_target_conflicts(&repos, "acme/kit@master", Some("acme/kit@master")));
        assert!(!skill_repo_target_conflicts(&repos, "acme/kit@main", None));
    }

    #[test]
    fn skill_catalog_downloads_do_not_replace_newer_or_invalidated_results() {
        let mut cache = RepoSkillCache::default();
        let repo_key = "acme/kit@main";
        let skill = |hash: &str| codex_plus_core::skills::RemoteSkill {
            id: "alpha".into(),
            name: "Alpha".into(),
            description: String::new(),
            repo_key: repo_key.into(),
            repo_path: "alpha".into(),
            content_hash: hash.into(),
        };

        let older = cache.snapshot(repo_key);
        let newer = cache.snapshot(repo_key);
        assert!(cache.publish_download(repo_key, &[skill("newer")], &newer));
        assert!(!cache.publish_download(repo_key, &[skill("older")], &older));
        assert_eq!(cache.entries[repo_key]["alpha"].content_hash, "newer");

        let stale = cache.snapshot(repo_key);
        cache.invalidate(repo_key);
        cache.entries.remove(repo_key);
        assert!(!cache.publish_download(repo_key, &[skill("deleted")], &stale));
        assert!(!cache.entries.contains_key(repo_key));
    }

    #[test]
    fn skill_catalog_partial_installs_preserve_other_paths_and_newer_results() {
        let mut cache = RepoSkillCache::default();
        let repo = "acme/kit@main";
        let skill = |id: &str, hash: &str| codex_plus_core::skills::RemoteSkill {
            id: id.into(), name: id.into(), description: String::new(),
            repo_key: repo.into(), repo_path: id.into(), content_hash: hash.into(),
        };
        let initial = cache.snapshot(repo);
        cache.publish_download(repo, &[skill("alpha", "old"), skill("beta", "old")], &initial);
        let refresh = cache.snapshot(repo);
        let alpha = cache.snapshot(repo);
        let beta = cache.snapshot(repo);
        assert!(cache.publish_installed_skill(&skill("beta", "new"), &beta));
        assert!(cache.publish_installed_skill(&skill("alpha", "new"), &alpha));
        assert_eq!(cache.entries[repo].len(), 2);
        assert!(cache.publish_download(repo, &[skill("alpha", "old"), skill("beta", "old")], &refresh));
        assert!(cache.entries[repo].values().all(|entry| entry.content_hash == "new"));
        assert!(!cache.publish_installed_skill(&skill("alpha", "stale"), &initial));
        cache.invalidate(repo);
        assert!(!cache.publish_installed_skill(&skill("alpha", "stale"), &alpha));
    }

    #[test]
    fn skill_catalog_older_success_is_kept_when_newer_request_fails() {
        let mut cache = RepoSkillCache::default();
        let repo_key = "acme/kit@main";
        let older = cache.snapshot(repo_key);
        let _failed = cache.snapshot(repo_key);
        let skill = codex_plus_core::skills::RemoteSkill {
            id: "alpha".into(),
            name: "Alpha".into(),
            description: String::new(),
            repo_key: repo_key.into(),
            repo_path: "alpha".into(),
            content_hash: "older".into(),
        };
        assert!(cache.publish_download(repo_key, &[skill], &older));
        assert_eq!(cache.entries[repo_key]["alpha"].content_hash, "older");
    }

    #[test]
    fn skills_payload_first_paint_only_lists_local_installations() {
        let temp = tempfile::tempdir().unwrap();
        let claude = temp.path().join("claude");
        let manager = codex_plus_core::skills::SkillsManager::new(
            temp.path().join("skills"),
            temp.path().join("backups"),
            temp.path().join("skills.json"),
            temp.path().join("home"),
        ).with_agent_dirs(vec![("claude".into(), claude.clone())]);
        let repo = codex_plus_core::skills::parse_repo_key("acme/kit@main").unwrap();
        manager.upsert_repo(repo.clone()).unwrap();
        let local = manager.linked_dir().join("local-only");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("SKILL.md"), "---\nname: local-only\n---\n").unwrap();
        let other = claude.join("local-only");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("SKILL.md"), "---\nname: local-only\n---\nedit").unwrap();
        let first = skills_payload(&manager, None, Vec::new());
        assert!(first.inventory_ok && first.overview_only && !first.backups_ok);
        assert!(first.backups.is_empty());
        assert!(first.skills[0].enabled);
        let verified = skills_payload(&manager, Some(&[]), Vec::new());
        assert!(!verified.overview_only && verified.backups_ok);
        assert_eq!(first.skills[0].agents, ["codex", "claude"]);
        assert!(first.skills[0].conflict_kind.is_none());
        assert_eq!(verified.skills.len(), 2);
        assert!(verified.skills.iter().all(|s| s.conflict_kind.as_deref() == Some("different-copies")));
        assert!(first.repo_counts.is_empty() && first.repository_skills.is_empty());
        assert!(first.repos.iter().any(|item| item.key() == repo.key()));
        assert_eq!(first.skills.len(), 1);
        assert!(first.skills[0].installed);
        assert_eq!(first.skills[0].id, "local-only");
    }

    #[test]
    fn scoped_skills_payload_matches_local_id_and_includes_only_requested_backups_after_writes() {
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let manager = codex_plus_core::skills::SkillsManager::new(
            root.join("skills"), root.join("backups"), root.join("skills.json"), root.join("home"),
        );
        let repo = codex_plus_core::skills::parse_repo_key("acme/kit@main").unwrap();
        let remote = vec![codex_plus_core::skills::RemoteSkill {
            id: "remote-id".into(), name: "alpha".into(), description: String::new(),
            repo_key: repo.key(), repo_path: "nested/alpha".into(), content_hash: "new".into(),
        }];
        let state = serde_json::json!({
            "repos": [repo],
            "installed": {"local-id": {"id":"local-id","repoKey":"acme/kit@main","repoPath":"nested/alpha","contentHash":"old"}}
        });
        fs::write(root.join("skills.json"), serde_json::to_vec(&state).unwrap()).unwrap();
        for dir in ["home/skills/other", "backups/local-id-123", "backups/other-124"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("SKILL.md"), "content").unwrap();
        }
        let read = collect_skills_payload(&manager, Some(&remote), Vec::new(), Some("local-id"), false);
        assert!(read.inventory_ok && !read.overview_only && !read.backups_ok);
        assert!(read.backups.is_empty() && read.repository_skills.is_empty() && read.repo_counts.is_empty());
        assert_eq!(read.skills.len(), 1);
        assert_eq!(read.skills[0].id, "local-id");
        assert!(read.skills[0].update_available);
        assert_eq!(serde_json::to_value(&read).unwrap()["scopedId"], "local-id");
        let write = collect_skills_payload(&manager, Some(&remote), Vec::new(), Some("local-id"), true);
        assert!(write.backups_ok);
        assert_eq!(write.backups.len(), 1);
        assert_eq!(write.backups[0].id, "local-id-123");
        assert_eq!(write.skills, read.skills);
        let full = skills_payload(&manager, Some(&remote), Vec::new());
        assert_eq!(full.backups.len(), 2);
        assert_eq!(full.repository_skills, read.skills);
        assert!(serde_json::to_value(&full).unwrap().get("scopedId").is_none());
    }

    #[test]
    fn cached_skill_catalog_preserves_a_location_binding_across_independent_installs() {
        use codex_plus_core::skills::{parse_repo_key, RemoteSkill, SkillsManager};
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let manager = SkillsManager::new(
            root.join("skills"), root.join("backups"), root.join("skills.json"), root.join("home"),
        ).with_agent_dirs(vec![("claude".into(), root.join("claude"))]);
        let repo = parse_repo_key("acme/kit@main").unwrap();
        let original = manager.linked_dir().join("alpha");
        for (dir, version) in [(&original, "2"), (&root.join("claude/alpha"), "1")] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("SKILL.md"), format!("---\nname: alpha\n---\n{version}")).unwrap();
        }
        let state = serde_json::json!({
            "repos": [repo],
            "installed": {"alpha": {"id":"alpha","repoKey":repo.key(),"repoPath":"nested/alpha",
                "originalDir": original, "installChannel":"local","updateOwner":"in_place","contentHash":"old"}}
        });
        fs::write(root.join("skills.json"), serde_json::to_vec(&state).unwrap()).unwrap();
        let remote = ["alpha", "other"].map(|id| RemoteSkill {
            id: id.into(), name: id.into(), description: "published".into(),
            repo_key: repo.key(), repo_path: format!("nested/{id}"), content_hash: "new".into(),
        });
        let full = skills_payload(&manager, Some(&remote), Vec::new());
        assert!(full.inventory_ok);
        assert_eq!(full.skills.iter().filter(|s| s.id == "alpha").count(), 2);
        assert_eq!(full.repository_skills.len(), 2);
        let first = &full.repository_skills[0];
        assert_eq!(first.repo_key, repo.key());
        assert_eq!(first.description, "published");
        assert!(first.installed && first.locations[0].update_available);
        assert_eq!(first.agents, ["codex"]);
        assert!(!full.repository_skills[1].installed);
    }

    #[test]
    fn skills_payload_hides_disabled_repository_catalog() {
        let temp = tempfile::tempdir().unwrap();
        let manager = codex_plus_core::skills::SkillsManager::new(
            temp.path().join("skills"),
            temp.path().join("backups"),
            temp.path().join("skills.json"),
            temp.path().join("home"),
        );
        let mut repo = codex_plus_core::skills::parse_repo_key("acme/kit@main").unwrap();
        let remote = vec![codex_plus_core::skills::RemoteSkill {
            id: "alpha".to_string(),
            name: "alpha".to_string(),
            description: String::new(),
            repo_key: repo.key(),
            repo_path: "alpha".to_string(),
            content_hash: "v1".to_string(),
        }];
        manager.upsert_repo(repo.clone()).unwrap();
        assert_eq!(
            skills_payload(&manager, Some(&remote), Vec::new()).skills.len(),
            1
        );
        repo.enabled = false;
        manager.upsert_repo(repo).unwrap();
        assert!(
            skills_payload(&manager, Some(&remote), Vec::new())
                .skills
                .is_empty()
        );
    }

    #[test]
    fn skills_payload_distinguishes_local_read_errors_from_repository_errors() {
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("skills.json");
        let manager = codex_plus_core::skills::SkillsManager::new(
            temp.path().join("skills"),
            temp.path().join("backups"),
            &state_path,
            temp.path().join("home"),
        );
        let partial = skills_payload(&manager, Some(&[]), vec!["仓库读取失败".into()]);
        assert!(partial.inventory_ok);
        assert!(partial.backups_ok);
        assert!(partial.skills.is_empty());

        std::fs::write(state_path, "{invalid").unwrap();
        let failed = skills_payload(&manager, None, Vec::new());
        assert!(!failed.inventory_ok);
        assert!(!failed.backups_ok);
        assert!(!failed.repo_errors.is_empty());
    }

    #[test]
    fn optional_skill_payload_keeps_the_existing_flattened_response() {
        let temp = tempfile::tempdir().unwrap();
        let manager = codex_plus_core::skills::SkillsManager::new(
            temp.path().join("skills"),
            temp.path().join("backups"),
            temp.path().join("skills.json"),
            temp.path().join("home"),
        );
        let full = serde_json::to_value(ok("done", Some(skills_payload(&manager, Some(&[]), Vec::new())))).unwrap();
        assert_eq!(full["status"], "ok");
        assert!(full["skills"].is_array());
        assert_eq!(full["inventoryOk"], true);
        assert!(full.get("payload").is_none());

        let light = serde_json::to_value(ok("done", None::<SkillsPayload>)).unwrap();
        assert_eq!(light, serde_json::json!({ "status": "ok", "message": "done" }));
    }

    /// 进程级全局状态的测试锁。
    ///
    /// 不止保护 `CODEX_HOME`：`paths::set_settings_path_for_tests`、
    /// `GROK_HOME` 同样是进程级的，两个测试并行跑就会互相把对方的值冲掉
    /// （表现为「单独跑过、全量跑挂」）。凡是动这几样的测试都必须先拿这把锁。
    static GLOBAL_STATE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_codex_home_for_test() -> std::sync::MutexGuard<'static, ()> {
        GLOBAL_STATE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn reset_settings_uses_the_existing_revision_and_preserves_unreadable_data() {
        let _guard = lock_codex_home_for_test();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings.json");
        struct Restore(Option<std::path::PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                codex_plus_core::paths::set_settings_path_for_tests(self.0.take());
            }
        }
        let _restore = Restore(codex_plus_core::paths::set_settings_path_for_tests(Some(
            path.clone(),
        )));
        let store = SettingsStore::default();
        let previous = store
            .save_versioned(&BackendSettings {
                enhancements_enabled: false,
                ..BackendSettings::default()
            })
            .unwrap();

        let result = super::reset_settings();
        assert_eq!(result.status, "ok", "{}", result.message);
        let saved = store.load().unwrap();
        assert!(saved.enhancements_enabled);
        assert_ne!(saved.settings_revision, previous);
        assert_eq!(result.payload.revision, saved.settings_revision);

        fs::write(&path, b"{").unwrap();
        assert_eq!(super::reset_settings().status, "failed");
        assert_eq!(fs::read(path).unwrap(), b"{");
    }

    #[test]
    fn native_browser_diagnostics_keeps_connection_independent_from_patch_status() {
        let result = NativeBrowserDiagnostics {
            compatibility: codex_plus_core::native_browser::BrowserStatus {
                state: "runtime_unverified".into(),
                detail: "Legacy runtime mismatch".into(),
            },
            connection: codex_plus_core::native_browser_connection::ConnectionStatus {
                state: "available".into(),
                failed_checks: 0,
                browsers: vec![
                    codex_plus_core::native_browser_connection::ConnectedBrowser {
                        family: "edge".into(),
                        header_enabled: Some(true),
                        recognized: true,
                    },
                ],
            },
        };
        let json = serde_json::to_value(result).unwrap();
        assert_eq!(json["compatibility"]["state"], "runtime_unverified");
        assert_eq!(json["connection"]["state"], "available");
        assert_eq!(json["connection"]["browsers"][0]["headerEnabled"], true);
        assert_eq!(json["connection"]["failedChecks"], 0);
    }

    #[test]
    fn requested_launch_status_identifies_the_current_request() {
        let request = LaunchRequest {
            app_path: "C:/Program Files/Codex".to_string(),
            debug_port: 9333,
            helper_port: 57322,
            sync_active_relay: false,
        };

        let status = requested_launch_status(&request, "starting", "starting", 12345);

        assert_eq!(status.status, "starting");
        assert_eq!(status.message, "starting");
        assert_eq!(status.started_at_ms, 12345);
        assert_eq!(status.debug_port, Some(9333));
        assert_eq!(status.helper_port, Some(57322));
        assert_eq!(status.codex_app.as_deref(), Some("C:/Program Files/Codex"));
    }

    #[test]
    fn repeated_activation_returns_the_current_session_identity_and_actual_ports() {
        let request = launch_request(false);
        let current = LaunchStatus {
            status: "running".into(),
            started_at_ms: 123,
            debug_port: Some(9333),
            helper_port: Some(57322),
            ..LaunchStatus::default()
        };
        assert_eq!(
            launch_identity_from_status(&request, 456, Some(&current)),
            (9333, 57322, 123)
        );
        let starting = LaunchStatus {
            status: "starting".into(),
            ..current
        };
        assert_eq!(
            launch_identity_from_status(&request, 456, Some(&starting)),
            (request.debug_port, request.helper_port, 456)
        );
    }

    #[test]
    fn requested_launch_status_omits_an_unresolved_app_path() {
        let request = LaunchRequest {
            app_path: "  ".to_string(),
            debug_port: 9229,
            helper_port: 57321,
            sync_active_relay: false,
        };

        let status = requested_launch_status(&request, "starting", "starting", 1);

        assert_eq!(status.codex_app, None);
    }

    /// issue #2403：停止阶段要给出可判断的中间态（phase + progress），
    /// 否则十几秒的阻塞等待在界面上和「卡死」无法区分。
    #[test]
    fn stopping_status_carries_phase_and_progress() {
        let request = launch_request(false);

        let status = requested_launch_status_with_phase(
            &request,
            "stopping",
            "正在停止旧实例",
            12345,
            "restart_stopping",
            10,
        );

        assert_eq!(status.status, "stopping");
        assert_eq!(status.phase.as_deref(), Some("restart_stopping"));
        assert_eq!(status.progress, Some(10));
        // 中间态仍要带上请求标识，供「最近启动」判断是否属于本次重启。
        assert_eq!(status.started_at_ms, 12345);
        assert_eq!(status.debug_port, Some(request.debug_port));
        assert_eq!(status.helper_port, Some(request.helper_port));
    }

    /// 进度百分比必须收敛到 0~100，越界值不能写进状态文件。
    #[test]
    fn stop_failure_restores_previous_status_or_clears_stopping_without_overwriting_newer_state() {
        let temp = tempfile::tempdir().unwrap();
        let store = StatusStore::new(temp.path().join("latest-status.json"));
        let request = launch_request(false);
        let running = requested_launch_status(&request, "running", "ready", 1);
        for phase in ["restart_stopping", "user_stopping"] {
            let stopping = requested_launch_status_with_phase(
                &request, "stopping", "stopping", 2, phase, 10,
            );
            store.save_latest(&stopping).unwrap();
            recover_stopping_status(&store, &stopping, Some(running.clone()), "stop failed");
            assert_eq!(store.load_latest().unwrap().unwrap(), running);
            for previous in [None, Some(stopping.clone())] {
                store.save_latest(&stopping).unwrap();
                recover_stopping_status(&store, &stopping, previous, "stop failed");
                let saved = store.load_latest().unwrap().unwrap();
                assert_eq!(saved.status, "failed");
                assert_eq!(saved.message, "stop failed");
                assert_eq!((saved.phase, saved.progress), (None, None));
            }
            let newer = LaunchStatus {
                started_at_ms: 3,
                ..stopping.clone()
            };
            store.save_latest(&newer).unwrap();
            recover_stopping_status(&store, &stopping, Some(running.clone()), "stop failed");
            assert_eq!(store.load_latest().unwrap().unwrap(), newer);
        }
    }

    #[test]
    fn stopping_status_clamps_progress() {
        let request = launch_request(false);

        let status =
            requested_launch_status_with_phase(&request, "stopping", "msg", 1, "phase", 250);

        assert_eq!(status.progress, Some(100));
    }

    /// 普通启动状态不带阶段信息，保持既有行为（进度字段为 None）。
    #[test]
    fn plain_launch_status_has_no_phase() {
        let status = requested_launch_status(&launch_request(false), "starting", "starting", 1);

        assert_eq!(status.phase, None);
        assert_eq!(status.progress, None);
    }

    /// issue #618：live config.toml 有语法错误时必须被判成「可降级」，而不是让
    /// 整条供应商切换流程失败。缺失文件等同于空文件，同样不阻断。
    #[test]
    fn live_config_backfill_blocking_error_only_flags_unparseable_toml() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();

        // 文件不存在（全新安装）→ 不阻断。
        assert_eq!(live_config_backfill_blocking_error(home), None);

        // 空文件 / 只有空白 → 不阻断。
        std::fs::write(home.join("config.toml"), "  \n").unwrap();
        assert_eq!(live_config_backfill_blocking_error(home), None);

        // 正常 TOML → 不阻断。
        std::fs::write(
            home.join("config.toml"),
            "model_provider = \"custom\"\n\n[model_providers.custom]\nbase_url = \"https://relay.example/v1\"\n",
        )
        .unwrap();
        assert_eq!(live_config_backfill_blocking_error(home), None);

        // 手写坏掉的 TOML（未闭合数组）→ 必须阻断并带上位置信息。
        std::fs::write(
            home.join("config.toml"),
            "model_provider = \"custom\"\nmodel_list = [\"a\", \n",
        )
        .unwrap();
        let error = live_config_backfill_blocking_error(home)
            .expect("unparseable live config must be reported as blocking");
        assert!(!error.is_empty(), "error detail must not be empty");
    }

    /// 重复表头/重复根键属于 core 归一层能修好的形态，预检不能误报成语法错误——
    /// 否则 #618 的降级路径会吃掉本来能成功的回填。
    #[test]
    fn live_config_backfill_blocking_error_tolerates_duplicate_tables_and_root_keys() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            "\
model = \"a\"
model = \"b\"

[mcp_servers.node_repl]
command = \"node\"

[mcp_servers.node_repl]
cwd = \"/tmp\"
",
        )
        .unwrap();

        assert_eq!(live_config_backfill_blocking_error(temp.path()), None);
    }

    /// 预检必须与 core 的读取路径同样剥掉 BOM，否则带 BOM 的正常文件会被误判。
    #[test]
    fn live_config_backfill_blocking_error_ignores_utf8_bom() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            "\u{feff}model_provider = \"openai\"\n",
        )
        .unwrap();

        assert_eq!(live_config_backfill_blocking_error(temp.path()), None);
    }

    #[test]
    fn provider_switch_state_helpers_restore_only_safe_state() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex-home");
        std::fs::create_dir(&home).unwrap();
        let state_path = home.join(".codex-global-state.json");
        std::fs::write(
            &state_path,
            json!({
                "electron-saved-workspace-roots": ["C:/work/app"],
                "thread-writable-roots": {"thread-1": ["C:/work/app"]},
                "electron-persisted-atom-state": {
                    "default-service-tier": "priority",
                    "electron:onboarding-workspace-autolaunch-applied": true,
                    "heartbeat-thread-permissions-by-id": {"thread-1": "do-not-copy"},
                    "prompt-history": ["do-not-copy"]
                },
                "provider-token-cache": "do-not-copy"
            })
            .to_string(),
        )
        .unwrap();

        prepare_codex_app_state_before_provider_switch(&home, "test.before");
        std::fs::write(
            &state_path,
            json!({"electron-saved-workspace-roots": ["D:/fresh/app"]}).to_string(),
        )
        .unwrap();
        finish_codex_app_state_after_provider_switch(&home, "test.after");

        let state: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(
            state["electron-saved-workspace-roots"],
            json!(["D:\\fresh\\app", "C:\\work\\app"])
        );
        assert_eq!(
            state["thread-writable-roots"]["thread-1"],
            json!(["C:/work/app"])
        );
        assert_eq!(
            state["electron-persisted-atom-state"]["default-service-tier"],
            "priority"
        );
        assert_eq!(
            state["electron-persisted-atom-state"]["electron:onboarding-workspace-autolaunch-applied"],
            true
        );
        assert!(state.get("provider-token-cache").is_none());
        assert!(
            state["electron-persisted-atom-state"]
                .get("heartbeat-thread-permissions-by-id")
                .is_none()
        );
        assert!(
            state["electron-persisted-atom-state"]
                .get("prompt-history")
                .is_none()
        );
    }

    #[test]
    fn backend_version_returns_structured_payload() {
        let result = backend_version();

        assert_eq!(result.status, "ok");
        assert!(!result.payload.version.is_empty());
    }

    fn provider_sync_result_for_test(
        status: codex_plus_data::ProviderSyncStatus,
        message: &str,
    ) -> codex_plus_data::ProviderSyncResult {
        codex_plus_data::ProviderSyncResult {
            status,
            message: message.to_string(),
            target_provider: "custom".to_string(),
            backup_dir: None,
            changed_session_files: 0,
            skipped_locked_rollout_files: Vec::new(),
            sqlite_rows_updated: 0,
            sqlite_provider_rows_updated: 0,
            sqlite_user_event_rows_updated: 0,
            sqlite_cwd_rows_updated: 0,
            sqlite_catalog_rows_inserted: 0,
            sqlite_catalog_rows_removed: 0,
            updated_workspace_roots: 0,
            encrypted_content_warning: None,
            repair_audit: codex_plus_data::ProviderSyncAudit::default(),
            recovery_journal_path: None,
            recovery_errors: Vec::new(),
            database_outcomes: Vec::new(),
        }
    }

    #[test]
    fn partial_provider_sync_exposes_residual_counts_and_recovery_path() {
        let mut sync = provider_sync_result_for_test(
            codex_plus_data::ProviderSyncStatus::PartialFailure,
            "concurrent update preserved",
        );
        sync.backup_dir = Some(PathBuf::from("/artificial/operation-1"));
        sync.recovery_journal_path = Some(PathBuf::from(
            "/artificial/operation-1/recovery-journal.json",
        ));
        sync.sqlite_rows_updated = 3;
        sync.recovery_errors = vec!["人工冲突".into()];
        let result = provider_sync_command_result(sync);
        assert_eq!(result.status, "failed");
        assert!(result.message.contains("部分失败"));
        assert_eq!(result.payload["sqliteRowsUpdated"], 3);
        assert_eq!(result.payload["operationId"], "operation-1");
        assert_eq!(
            result.payload["recoveryJournalPath"],
            "/artificial/operation-1/recovery-journal.json"
        );
    }

    #[test]
    fn settings_backup_rejects_unrelated_or_unsupported_json_and_accepts_legacy_shapes() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("backup.json");
        for document in [
            json!({}), json!({"mcpServers":{}}), json!({"settings":{"theme":"dark"}}),
            json!({"relayProfiles":[]}), json!({"relayProfiles":[{}]}),
            json!({"schema":2, "settings":BackendSettings::default()}),
            json!({"schema":"1", "settings":BackendSettings::default()}),
            json!({"schema":1,"settings":{"mcpServers":{}}}),
            json!({"schema":1, "relayBaseUrl":"", "relayApiKey":""}),
        ] {
            fs::write(&input, document.to_string()).unwrap();
            assert!(read_settings_backup(&input).is_err());
        }
        for document in [
            json!({"relayBaseUrl":"https://example.invalid", "relayApiKey":""}),
            json!({"relayProfiles":[{"id":"demo","name":"Demo"}]}),
            json!({"settings":{"enhancementsEnabled":false,"codexAppAutoTakeover":false}}),
        ] {
            fs::write(&input, document.to_string()).unwrap();
            read_settings_backup(&input).unwrap();
        }
    }

    #[test]
    fn settings_backup_round_trips_above_eight_mib_and_checks_both_size_limits() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("backup.json");
        let mut settings = BackendSettings::default();
        settings.relay_common_config_contents = format!("# {}\n", "x".repeat(4 * 1024 * 1024));
        let backup = encode_settings_backup(settings.clone()).unwrap();
        assert!(backup.len() > 8 * 1024 * 1024);
        fs::write(&input, backup).unwrap();
        let (loaded, _) = read_settings_backup(&input).unwrap();
        let store = SettingsStore::new(temp.path().join("local.json"));
        store.save(&loaded).unwrap();
        assert_eq!(store.load().unwrap().relay_common_config_contents.len(), settings.relay_common_config_contents.len());

        let boundary_path = temp.path().join("boundary.json");
        let boundary_store = SettingsStore::new(boundary_path.clone());
        boundary_store.save(&BackendSettings::default()).unwrap();
        let mut boundary = boundary_store.load().unwrap();
        let base = fs::metadata(&boundary_path).unwrap().len() as usize;
        boundary.ccs_db_path = "a".repeat(codex_plus_core::settings::MAX_SETTINGS_FILE_BYTES - base);
        let bytes = encode_settings_backup(boundary.clone()).unwrap();
        fs::write(&input, bytes).unwrap();
        let (mut loaded, _) = read_settings_backup(&input).unwrap();
        assert!(loaded.settings_revision.is_empty());
        loaded.settings_revision = boundary_store.revision().unwrap();
        boundary_store.validate_save(&loaded).unwrap();
        boundary_store.save(&loaded).unwrap();
        assert_eq!(fs::metadata(&boundary_path).unwrap().len() as usize, codex_plus_core::settings::MAX_SETTINGS_FILE_BYTES);
        encode_settings_backup(boundary_store.load().unwrap()).unwrap();
        boundary.ccs_db_path.push('b');
        assert!(encode_settings_backup(boundary).is_err());
        fs::File::create(&input).unwrap().set_len(MAX_SETTINGS_BACKUP_BYTES as u64 + 1).unwrap();
        assert!(read_settings_backup(&input).unwrap_err().to_string().contains("上限"));
    }

    #[test]
    fn manager_manual_app_path_rejects_invalid_input_without_clearing_previous_path() {
        let _guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let previous = codex_plus_core::paths::set_settings_path_for_tests(Some(path.clone()));
        let store = SettingsStore::default();
        let app = temp.path().join("Codex.app");
        fs::create_dir(&app).unwrap();
        let initial = BackendSettings { codex_app_path: app.to_string_lossy().into_owned(), ..BackendSettings::default() };
        store.save(&initial).unwrap();
        let before = fs::read(&path).unwrap();
        let mut request = store.load().unwrap();
        request.codex_app_path = temp.path().join("missing.app").to_string_lossy().into_owned();
        let failed = save_settings_impl(request, None, Some(true));
        let after = fs::read(&path).unwrap();
        let mut clear = store.load().unwrap();
        clear.codex_app_path.clear();
        let cleared = save_settings_impl(clear, None, Some(true));
        let saved = store.load().unwrap();
        codex_plus_core::paths::set_settings_path_for_tests(previous);
        assert_eq!(failed.status, "failed");
        assert_eq!(before, after);
        assert_eq!(cleared.status, "ok", "{}", cleared.message);
        assert!(saved.codex_app_path.is_empty());
    }

    #[test]
    fn manager_imports_session_source_rules_only_at_preview_revision() {
        let _guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let previous = codex_plus_core::paths::set_settings_path_for_tests(
            Some(temp.path().join("settings.json")),
        );
        let store = SettingsStore::default();
        let input = temp.path().join("import.json");
        let rules = vec![session_source_test_rule()];
        let mut foreign = session_retention_test_policy();
        foreign.enabled = false;
        fs::write(&input, json!({"settings": {"sessionSourceRules": rules,
            "sessionRetentionPolicies": [foreign],
            "enhancementsEnabled": false, "codexAppAutoTakeover": false}}).to_string()).unwrap();
        let preview = || preview_import_settings_inner(input.to_string_lossy().into_owned()).payload;
        let initial = preview();
        let saved = save_imported_settings_impl(initial.settings, initial.revision);
        let loaded = store.load().unwrap();
        let stale = preview();
        store.update(json!({"sessionSourceRules": []})).unwrap();
        let conflict = save_imported_settings_impl(stale.settings, stale.revision);
        let latest = store.load().unwrap();
        codex_plus_core::paths::set_settings_path_for_tests(previous);
        assert_eq!(saved.status, "ok", "{}", saved.message);
        assert_eq!(loaded.session_source_rules, rules);
        assert!(loaded.session_retention_policies.is_empty());
        assert!(conflict.message.contains("revision_conflict"));
        assert!(latest.session_source_rules.is_empty());
    }

    #[test]
    fn manager_stale_save_returns_latest_snapshot_without_overwriting_patch() {
        let _guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let previous = codex_plus_core::paths::set_settings_path_for_tests(Some(path));
        let store = SettingsStore::default();
        store
            .save(&BackendSettings {
                enhancements_enabled: false,
                ..BackendSettings::default()
            })
            .unwrap();
        let stale = store.load().unwrap();
        let revision = stale.settings_revision.clone();
        store.update(json!({"providerSyncEnabled":true})).unwrap();
        let current_revision = store.revision().unwrap();
        let result = save_settings_impl(stale, Some(revision), None);
        codex_plus_core::paths::set_settings_path_for_tests(previous);
        assert_eq!(result.status, "failed");
        assert!(result.message.contains("revision_conflict"));
        assert!(result.payload.settings.provider_sync_enabled);
        assert_eq!(result.payload.revision, current_revision);
    }

    #[test]
    fn mcp_json_import_keeps_failed_batches_out_of_the_candidate_settings() {
        let original = "[mcp_servers.kept]\ncommand = 'existing'\n";
        let import = |json: &str| {
            import_mcp_servers_json(McpImportRequest {
                settings: BackendSettings {
                    relay_context_config_contents: original.into(),
                    ..BackendSettings::default()
                },
                json: json.into(),
            })
        };
        for invalid in [
            "{",
            r#"{"bad":{"command":"invalid","disabled":"yes"}}"#,
            r#"{"mcpServers":{"one":{"command":"valid"}," ":{"command":"invalid"}}}"#,
            r#"{"mcpServers":{" one ":{"command":"first"},"one":{"command":"second"}}}"#,
            r#"{"events":{"type":"sse","url":"https://example.invalid/events"}}"#,
        ] {
            assert_eq!(preview_mcp_servers_json(invalid.into()).status, "failed");
            let result = import(invalid);
            assert_eq!(result.status, "failed");
            assert!(!result.message.contains("已导入"));
            assert_eq!(
                result.payload.settings.relay_context_config_contents,
                original
            );
        }
        let mixed = r#"{"mcpServers":{
            "one":{"command":"valid","disabled_tools":["write"]},
            "events":{"type":"sse","url":"https://example.invalid/events"}
        }}"#;
        let preview = preview_mcp_servers_json(mixed.into());
        assert_eq!(preview.status, "ok");
        assert_eq!(preview.payload.entries.len(), 1);
        assert_eq!(preview.payload.entries[0].id, "one");
        assert!(preview.payload.warnings.iter().any(|text| text.contains("SSE")));
        let staged = import(mixed);
        assert_eq!(staged.status, "ok");
        let contents = staged.payload.settings.relay_context_config_contents;
        let doc = contents.parse::<toml_edit::DocumentMut>().unwrap();
        assert!(doc["mcp_servers"].get("events").is_none());
        assert_eq!(
            doc["mcp_servers"]["kept"]["command"].as_str(),
            Some("existing")
        );
        assert_eq!(
            doc["mcp_servers"]["one"]["disabled_tools"][0].as_str(),
            Some("write")
        );
    }

    #[test]
    fn toggling_a_plugin_edits_only_the_root_switch_in_each_config() {
        let _guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex-home");
        fs::create_dir(&home).unwrap();
        struct Restore(Option<std::ffi::OsString>, Option<std::path::PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                codex_plus_core::paths::set_settings_path_for_tests(self.1.take());
                restore_codex_home(self.0.take());
            }
        }
        let _restore = Restore(
            std::env::var_os("CODEX_HOME"),
            codex_plus_core::paths::set_settings_path_for_tests(Some(
                temp.path().join("settings.json"),
            )),
        );
        unsafe { std::env::set_var("CODEX_HOME", &home) };
        let live = home.join("config.toml");
        let common = r#"[plugins."notes@demo"]
enabled = true # switch
description = """
enabled = false
"""
[plugins."notes@demo".tools.search]
enabled = false # keep
"#;
        fs::write(
            &live,
            common
                .replace("true # switch", "false # live")
                .replace("# keep", "# live only"),
        )
        .unwrap();
        let store = SettingsStore::default();
        store
            .save(&BackendSettings {
                enhancements_enabled: false,
                codex_app_auto_takeover: false,
                relay_context_config_contents: common.into(),
                ..BackendSettings::default()
            })
            .unwrap();

        for enabled in [true, false] {
            let request = serde_json::from_value(json!({
                "settings": store.load().unwrap(), "kind": "plugin", "id": "notes@demo",
                "tomlBody": "enabled = false", "toggleOnly": true, "enabled": enabled, "createOnly": false,
            })).unwrap();
            let result = apply_context_entry_blocking(request);
            assert_eq!(result.status, "ok", "{}", result.message);
            assert_eq!(
                result.payload.live_entries.unwrap().plugins[0].enabled,
                enabled
            );
            for (text, comment) in [
                (
                    store.load().unwrap().relay_context_config_contents,
                    "# keep",
                ),
                (fs::read_to_string(&live).unwrap(), "# live only"),
            ] {
                let doc = text.parse::<toml_edit::DocumentMut>().unwrap();
                let plugin = &doc["plugins"]["notes@demo"];
                assert_eq!(plugin["enabled"].as_bool(), Some(enabled));
                assert_eq!(plugin["tools"]["search"]["enabled"].as_bool(), Some(false));
                assert_eq!(plugin["description"].as_str(), Some("enabled = false\n"));
                assert!(text.contains(comment));
            }
        }
    }

    #[test]
    fn toggling_an_mcp_server_preserves_tools_and_never_syncs_a_rejected_save() {
        let _guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let codex_home = temp.path().join("codex-home");
        fs::create_dir_all(&codex_home).unwrap();
        let live = codex_home.join("config.toml");
        let common = "[mcp_servers.one]\ncommand = 'kept'\n[mcp_servers.one.tools.search]\nenabled = false # keep\ndisabled = true\n";
        fs::write(&live, common).unwrap();
        struct RestorePaths(Option<std::ffi::OsString>, Option<std::path::PathBuf>);
        impl Drop for RestorePaths {
            fn drop(&mut self) {
                codex_plus_core::paths::set_settings_path_for_tests(self.1.take());
                match self.0.take() {
                    Some(value) => unsafe { std::env::set_var("CODEX_HOME", value) },
                    None => unsafe { std::env::remove_var("CODEX_HOME") },
                }
            }
        }
        let _restore = RestorePaths(
            std::env::var_os("CODEX_HOME"),
            codex_plus_core::paths::set_settings_path_for_tests(Some(
                temp.path().join("settings.json"),
            )),
        );
        unsafe { std::env::set_var("CODEX_HOME", &codex_home) };
        let store = SettingsStore::default();
        store
            .save(&BackendSettings {
                enhancements_enabled: false,
                codex_app_auto_takeover: false,
                relay_context_config_contents: common.into(),
                ..BackendSettings::default()
            })
            .unwrap();
        let toggle = |settings, enabled| {
            apply_context_entry_blocking(ApplyContextEntryRequest {
                settings,
                kind: "mcp".into(),
                id: "one".into(),
                toml_body: Some("command = 'stale'".into()),
                enabled: Some(enabled),
                toggle_only: true,
                create_only: false,
            })
        };
        let initial = store.load().unwrap();
        assert_eq!(toggle(initial.clone(), false).status, "ok");
        let off = fs::read_to_string(&live).unwrap();
        assert!(!off.contains("command ="));
        let late = sync_live_context_entries_blocking(
            ContextSettingsRequest { settings: initial.clone() }, None,
        );
        assert_eq!(late.status, "failed");
        assert_eq!(fs::read_to_string(&live).unwrap(), off);
        let conflict = toggle(initial, true);
        assert_eq!(conflict.status, "failed");
        assert!(conflict.payload.saved.is_none());
        assert_eq!(fs::read_to_string(&live).unwrap(), off);
        assert_eq!(toggle(store.load().unwrap(), true).status, "ok");
        for text in [
            store.load().unwrap().relay_context_config_contents,
            fs::read_to_string(&live).unwrap(),
        ] {
            let doc = text.parse::<toml_edit::DocumentMut>().unwrap();
            let server = &doc["mcp_servers"]["one"];
            assert_eq!(server["command"].as_str(), Some("kept"));
            assert_eq!(server["enabled"].as_bool(), Some(true));
            assert_eq!(server["tools"]["search"]["enabled"].as_bool(), Some(false));
            assert_eq!(server["tools"]["search"]["disabled"].as_bool(), Some(true));
            assert!(text.contains("# keep"));
        }
    }

    #[test]
    fn mcp_new_entries_require_absence_in_both_files_and_live_read_errors_are_visible() {
        let _guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex-home");
        fs::create_dir_all(&home).unwrap();
        let live = home.join("config.toml");
        struct Restore(Option<std::ffi::OsString>, Option<std::path::PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                codex_plus_core::paths::set_settings_path_for_tests(self.1.take());
                restore_codex_home(self.0.take());
            }
        }
        let _restore = Restore(
            std::env::var_os("CODEX_HOME"),
            codex_plus_core::paths::set_settings_path_for_tests(Some(
                temp.path().join("settings.json"),
            )),
        );
        unsafe { std::env::set_var("CODEX_HOME", &home) };
        let store = SettingsStore::default();
        assert_eq!(read_live_context_entries().status, "ok");
        fs::write(&live, [0xff]).unwrap();
        let read = read_live_context_entries();
        assert_eq!(read.status, "failed");
        assert!(read.message.contains("config.toml"));
        let create = |id: &str| {
            apply_context_entry_blocking(ApplyContextEntryRequest {
                settings: store.load().unwrap(),
                kind: "mcp".into(),
                id: id.into(),
                toml_body: Some("command = 'new'".into()),
                enabled: Some(true),
                toggle_only: false,
                create_only: true,
            })
        };
        assert_eq!(create("one").status, "failed");
        assert_eq!(fs::read(&live).unwrap(), [0xff]);
        let original = "mcp_servers = { one = { command = 'local' } }\n";
        fs::write(&live, original).unwrap();
        let common = list_context_entries(
            serde_json::from_value(json!({
                "settings": { "relayContextConfigContents": original }
            }))
            .unwrap(),
        );
        assert_eq!(common.status, "ok");
        assert_eq!(common.payload.entries.mcp_servers[0].id, "one");
        assert_eq!(
            read_live_context_entries().payload.entries.mcp_servers[0].id,
            "one"
        );
        assert_eq!(create("one").status, "failed");
        assert_eq!(fs::read_to_string(&live).unwrap(), original);
        assert!(!temp.path().join("settings.json").exists());
        let mut settings = store.load().unwrap();
        let stale = settings.clone();
        settings.relay_context_config_contents =
            "[mcp_servers]\ntwo = { command = 'common', enabled = false }\n".into();
        store.save(&settings).unwrap();
        assert!(create_context_entry(&stale, "mcp", "three", "command='new'").is_err());
        assert_eq!(create("two").status, "failed");
        assert_eq!(fs::read_to_string(&live).unwrap(), original);
        let added = create("three");
        assert_eq!(added.status, "ok", "{}", added.message);
        let saved = store
            .load()
            .unwrap()
            .relay_context_config_contents
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        let current = fs::read_to_string(&live)
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        assert_eq!(
            saved["mcp_servers"]["two"]["command"].as_str(),
            Some("common")
        );
        assert_eq!(
            current["mcp_servers"]["one"]["command"].as_str(),
            Some("local")
        );
        for doc in [saved, current] {
            assert_eq!(doc["mcp_servers"]["three"]["command"].as_str(), Some("new"));
        }
    }

    /// #3923：删掉的 MCP 要从 live config.toml 和各供应商配置里一起消失，用户自己写的其它条目不动。
    #[test]
    fn deleting_an_mcp_server_removes_it_from_the_live_codex_config() {
        let _guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let codex_home = temp.path().join("codex-home");
        fs::create_dir_all(&codex_home).unwrap();
        let live = codex_home.join("config.toml");
        fs::write(
            &live,
            "model = \"gpt-5\"\n\n[mcp_servers.gone]\ncommand = \"npx\"\n\n[mcp_servers.gone.env]\nA = \"1\"\n\n[mcp_servers.mine]\ncommand = \"uvx\"\n",
        )
        .unwrap();
        let previous_home = std::env::var_os("CODEX_HOME");
        unsafe { std::env::set_var("CODEX_HOME", &codex_home) };
        let previous = codex_plus_core::paths::set_settings_path_for_tests(Some(
            temp.path().join("settings.json"),
        ));
        let store = SettingsStore::default();
        store
            .save(&BackendSettings {
                enhancements_enabled: false,
                codex_app_auto_takeover: false,
                relay_context_config_contents: "[mcp_servers.gone]\ncommand = \"npx\"\n".into(),
                ..BackendSettings::default()
            })
            .unwrap();
        let result = apply_context_entry_blocking(ApplyContextEntryRequest {
            settings: store.load().unwrap(),
            kind: "mcp".into(),
            id: "gone".into(),
            toml_body: None,
            enabled: None,
            toggle_only: false,
            create_only: false,
        });
        let stored = store.load().unwrap();
        let config = fs::read_to_string(&live).unwrap();
        codex_plus_core::paths::set_settings_path_for_tests(previous);
        match previous_home {
            Some(value) => unsafe { std::env::set_var("CODEX_HOME", value) },
            None => unsafe { std::env::remove_var("CODEX_HOME") },
        }
        assert_eq!(result.status, "ok", "{}", result.message);
        assert!(!stored.relay_context_config_contents.contains("gone"));
        assert!(!config.contains("gone"), "{config}");
        assert!(config.contains("[mcp_servers.mine]"), "{config}");
        assert!(config.contains("model = \"gpt-5\""), "{config}");
    }

    #[test]
    fn deleting_an_mcp_server_without_codex_installed_does_not_create_its_config() {
        let _guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let codex_home = temp.path().join("missing-codex-home");
        let previous_home = std::env::var_os("CODEX_HOME");
        unsafe { std::env::set_var("CODEX_HOME", &codex_home) };
        let previous = codex_plus_core::paths::set_settings_path_for_tests(Some(
            temp.path().join("settings.json"),
        ));
        let result = apply_context_entry_blocking(ApplyContextEntryRequest {
            settings: BackendSettings {
                enhancements_enabled: false,
                codex_app_auto_takeover: false,
                relay_context_config_contents: "[mcp_servers.gone]\ncommand = \"npx\"\n".into(),
                ..BackendSettings::default()
            },
            kind: "mcp".into(),
            id: "gone".into(),
            toml_body: None,
            enabled: None,
            toggle_only: false,
            create_only: false,
        });
        let stored = SettingsStore::default().load().unwrap();
        codex_plus_core::paths::set_settings_path_for_tests(previous);
        match previous_home {
            Some(value) => unsafe { std::env::set_var("CODEX_HOME", value) },
            None => unsafe { std::env::remove_var("CODEX_HOME") },
        }
        assert_eq!(result.status, "ok", "{}", result.message);
        assert!(!stored.relay_context_config_contents.contains("gone"));
        assert!(!codex_home.join("config.toml").exists());
    }

    #[test]
    fn manager_preferences_save_preserves_the_latest_explicit_native_login() {
        let _guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let previous = codex_plus_core::paths::set_settings_path_for_tests(
            Some(temp.path().join("settings.json")),
        );
        let store = SettingsStore::default();
        store.save(&BackendSettings {
            enhancements_enabled: false,
            codex_app_auto_takeover: false,
            ..BackendSettings::default()
        }).unwrap();
        let stale = store.load().unwrap();
        let mut outcomes = Vec::new();
        for selection in [
            Some(codex_plus_core::settings::NativeAuthSelection::Account { account_ref: "fixture-a".into() }),
            Some(codex_plus_core::settings::NativeAuthSelection::None),
        ] {
            let mut current = store.load().unwrap();
            current.native_auth_selection = selection.clone();
            store.save(&current).unwrap();
            let revision = store.revision().unwrap();
            let result = save_settings_impl(stale.clone(), Some(revision), None);
            outcomes.push((result.status, store.load().unwrap().native_auth_selection, selection));
        }
        codex_plus_core::paths::set_settings_path_for_tests(previous);
        for (status, actual, expected) in outcomes {
            assert_eq!(status, "ok");
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn provider_sync_success_reports_backup_directory_when_something_changed() {
        let mut sync = provider_sync_result_for_test(
            codex_plus_data::ProviderSyncStatus::Synced,
            "Provider sync complete",
        );
        sync.changed_session_files = 3;
        sync.backup_dir = Some(std::path::PathBuf::from("/tmp/backups/provider-sync/run-1"));

        let result = provider_sync_command_result(sync);

        assert_eq!(result.status, "ok");
        assert!(
            result.message.contains("/tmp/backups/provider-sync/run-1"),
            "有改动时应告知备份目录：{}",
            result.message
        );
    }

    /// 什么都没改的时候不该多出一行备份目录，避免噪音。
    #[test]
    fn provider_sync_success_omits_backup_hint_without_changes() {
        let sync = provider_sync_result_for_test(
            codex_plus_data::ProviderSyncStatus::Synced,
            "Provider sync already up to date",
        );

        let result = provider_sync_command_result(sync);

        assert_eq!(result.status, "ok");
        assert!(
            !result.message.contains("备份目录："),
            "无改动时不该提示备份目录：{}",
            result.message
        );
    }

    #[test]
    fn provider_sync_skipped_is_reported_as_command_failure() {
        let result = provider_sync_command_result(provider_sync_result_for_test(
            codex_plus_data::ProviderSyncStatus::Skipped,
            "Provider sync lock exists",
        ));

        assert_eq!(result.status, "failed");
        assert!(result.message.contains("Provider sync lock exists"));
        assert_eq!(result.payload["syncStatus"], "skipped");
    }

    #[test]
    fn provider_sync_preflight_failure_is_structured_as_skipped() {
        let result = provider_sync_preflight_failure("target is not resolvable");

        assert_eq!(result.status, "failed");
        assert_eq!(result.payload["syncStatus"], "skipped");
        assert_eq!(result.payload["targetProvider"], "");
        assert_eq!(result.payload["syncMessage"], "target is not resolvable");
    }

    #[test]
    fn manual_provider_sync_targets_keep_unresolvable_history_visible() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            r#"model_provider = "relay-live"

[model_providers.relay-live]
base_url = "https://example.invalid/v1"
"#,
        )
        .unwrap();
        let mut settings = BackendSettings::default();
        settings.provider_sync_manual_providers =
            vec!["relay-live".to_string(), "relay-history".to_string()];
        let manual = settings.provider_sync_manual_providers.clone();
        let mut targets = codex_plus_data::ProviderSyncTargetList {
            current_provider: "relay-live".to_string(),
            targets: Vec::new(),
        };

        merge_manual_provider_sync_targets(&mut targets, &manual, &settings, Some(temp.path()));

        let live = targets
            .targets
            .iter()
            .find(|target| target.id == "relay-live")
            .unwrap();
        assert!(live.is_resolvable);
        assert!(live.unavailable_reason.is_none());
        let history = targets
            .targets
            .iter()
            .find(|target| target.id == "relay-history")
            .unwrap();
        assert!(!history.is_resolvable);
        assert!(history.unavailable_reason.is_some());
    }

    #[test]
    fn saved_internal_session_alias_is_not_merged_back_into_sync_targets() {
        // #2791：旧版本存下的内部别名不能再以「选不了」的选项挂回同步目标。
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"custom\"\n\n[model_providers.custom]\nname = \"custom\"\n",
        )
        .unwrap();
        let mut settings = BackendSettings::default();
        settings.provider_sync_saved_providers =
            vec!["custom".to_string(), "codex_plus_managed".to_string()];
        let manual = settings.provider_sync_saved_providers.clone();
        let mut targets = codex_plus_data::ProviderSyncTargetList {
            current_provider: "custom".to_string(),
            targets: Vec::new(),
        };

        merge_manual_provider_sync_targets(&mut targets, &manual, &settings, Some(temp.path()));

        assert_eq!(
            targets
                .targets
                .iter()
                .map(|target| target.id.as_str())
                .collect::<Vec<_>>(),
            vec!["custom"]
        );
    }

    #[test]
    fn provider_sync_synced_is_reported_as_command_success() {
        let result = provider_sync_command_result(provider_sync_result_for_test(
            codex_plus_data::ProviderSyncStatus::Synced,
            "Provider sync complete",
        ));

        assert_eq!(result.status, "ok");
        assert_eq!(result.payload["syncStatus"], "synced");
    }

    #[test]
    fn restart_absent_app_uses_launch_but_explicit_sync_still_restarts() {
        assert_eq!(
            restart_disposition(false, false, false),
            RestartDisposition::LaunchOnly
        );
        for (sync, running) in [(true, false), (false, true), (true, true)] {
            assert_eq!(
                restart_disposition(sync, running, false),
                RestartDisposition::StopAndRestart
            );
        }
        for (sync, running) in [(false, false), (true, false), (false, true), (true, true)] {
            assert_eq!(
                restart_disposition(sync, running, true),
                RestartDisposition::StopAndRestart
            );
        }
    }

    /// 首选端口和托管端口可以不同，主页面暂时不可见时也不能走直接启动。
    #[test]
    fn running_port_follows_the_owned_session_when_it_moved_off_the_requested_port() {
        let running = main_codex_needs_process_check(true, 9229, |_| false);
        assert!(running);
        assert_eq!(
            restart_disposition(false, running, false),
            RestartDisposition::StopAndRestart
        );
        assert!(!main_codex_needs_process_check(false, 9229, |_| false));
        assert!(main_codex_needs_process_check(false, 9229, |port| port == 9229));
    }

    #[test]
    fn restart_and_launch_share_a_single_flight_guard() {
        let first = try_acquire_launch_guard().unwrap();
        assert!(try_acquire_launch_guard().is_err());
        drop(first);
        assert!(try_acquire_launch_guard().is_ok());
    }

    #[test]
    fn restart_provider_guard_is_held_until_spawn_and_released_first() {
        let temp = tempfile::tempdir().unwrap();
        let guard =
            codex_plus_data::try_acquire_provider_sync_lifecycle_guard(Some(temp.path())).unwrap();
        assert!(
            codex_plus_data::try_acquire_provider_sync_lifecycle_guard(Some(temp.path())).is_err()
        );
        let spawned = std::cell::Cell::new(false);
        spawn_after_provider_guard_release(guard, &launch_request(false), |_| {
            let next =
                codex_plus_data::try_acquire_provider_sync_lifecycle_guard(Some(temp.path()))?;
            next.release()?;
            spawned.set(true);
            Ok(())
        })
        .unwrap();
        assert!(spawned.get());
    }

    #[test]
    fn restart_provider_guard_release_failure_blocks_spawn() {
        let temp = tempfile::tempdir().unwrap();
        let guard =
            codex_plus_data::try_acquire_provider_sync_lifecycle_guard(Some(temp.path())).unwrap();
        fs::write(
            temp.path().join("tmp/provider-sync.lock/owner.json"),
            json!({"pid": std::process::id(), "startedAt":1, "lockId":"replacement"}).to_string(),
        )
        .unwrap();
        let spawned = std::cell::Cell::new(false);
        assert!(
            spawn_after_provider_guard_release(guard, &launch_request(false), |_| {
                spawned.set(true);
                Ok(())
            })
            .is_err()
        );
        assert!(!spawned.get());
    }

    #[test]
    fn startup_options_returns_structured_payload() {
        let result = startup_options();

        assert_eq!(result.status, "ok");
    }

    #[test]
    fn startup_options_honors_show_update_environment() {
        unsafe {
            std::env::set_var("CODEX_PLUS_SHOW_UPDATE", "1");
        }

        let result = startup_options();

        unsafe {
            std::env::remove_var("CODEX_PLUS_SHOW_UPDATE");
        }

        assert_eq!(result.status, "ok");
        assert!(result.payload.show_update);
    }

    #[test]
    fn startup_options_honors_show_update_argument() {
        assert!(should_show_update(
            ["codex-plus-plus-manager.exe", "--show-update"],
            None
        ));
    }

    #[test]
    fn overview_contains_expected_operational_fields() {
        let result = tauri::async_runtime::block_on(load_overview());

        assert_eq!(result.status, "ok");
        assert!(!result.payload.current_version.is_empty());
        assert!(
            result.payload.codex_version.is_none()
                || result
                    .payload
                    .codex_version
                    .as_deref()
                    .is_some_and(|version| !version.is_empty())
        );
        assert!(matches!(
            result.payload.codex_app.status.as_str(),
            "found" | "missing"
        ));
        assert!(matches!(
            result.payload.silent_shortcut.status.as_str(),
            "installed" | "missing"
        ));
    }

    #[test]
    fn update_install_requires_release_payload() {
        let result = tauri::async_runtime::block_on(perform_update_inner(None, |_| {}));

        assert_eq!(result.status, "failed");
        assert!(result.message.contains("请先检查更新"));
    }

    #[test]
    fn update_download_events_identify_the_release_and_keep_progress_fields() {
        use codex_plus_core::update::{UpdateProgress, UpdateStage};

        let payload = serde_json::to_value(BackgroundUpdateProgress {
            version: "v3.0.0-beta.1",
            asset_name: Some("fixture.dmg"),
            asset_sha256: Some("fixture-digest"),
            progress: UpdateProgress {
                stage: UpdateStage::Downloading,
                downloaded_bytes: 12,
                total_bytes: Some(48),
                percent: Some(25.0),
                elapsed_ms: 3,
            },
        })
        .unwrap();
        assert_eq!(payload["version"], "v3.0.0-beta.1");
        assert_eq!(payload["assetName"], "fixture.dmg");
        assert_eq!(payload["assetSha256"], "fixture-digest");
        assert_eq!(payload["stage"], "downloading");
        assert_eq!(payload["downloadedBytes"], 12);
        assert_eq!(payload["percent"], 25.0);
    }

    #[test]
    fn watcher_state_returns_disabled_flag_path() {
        let result = load_watcher_state();

        assert_eq!(result.status, "ok");
        assert!(result.payload.disabled_flag.contains("watcher.disabled"));
    }

    #[test]
    fn read_latest_logs_after_clear_returns_empty_success() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("codex-plus.log");
        std::fs::write(&path, "old log\n").unwrap();
        std::fs::remove_file(&path).unwrap();

        let result = read_latest_logs_at(&path, LogRequest { lines: 25 });

        assert_eq!(result.status, "ok");
        assert_eq!(result.message, "日志已读取。");
        assert_eq!(result.payload.path, path.to_string_lossy());
        assert!(result.payload.text.is_empty());
        assert_eq!(result.payload.file_size, 0);
    }

    #[test]
    fn dream_skin_theme_library_payload_does_not_expose_image_bytes() {
        let settings = BackendSettings::default();
        let library = empty_dream_skin_library(&settings);

        let encoded = serde_json::to_string(&library).unwrap();

        assert!(!encoded.contains("\"bytes\""));
        assert!(!encoded.contains("data:image"));
        assert!(!encoded.contains("apiKey"));
    }

    #[test]
    fn manager_registers_only_the_dream_skin_commands_it_still_calls() {
        let source =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs")).unwrap();

        for command in [
            "commands::restore_dream_skin,",
            "commands::load_pending_dream_skin_community,",
            "commands::confirm_pending_dream_skin_community,",
            "commands::dismiss_pending_dream_skin_community,",
            "dream_skin_bridge::activate_installed_dream_skin_theme,",
        ] {
            assert!(source.contains(command), "missing Tauri command {command}");
        }
        // 皮肤的编辑、市场与社区都搬进了 Codex 设置页，经 /dream-skin 桥走，不再给管理器前端开口子。
        for command in [
            "commands::dream_skin_status,",
            "commands::activate_dream_skin_theme,",
            "commands::save_dream_skin_theme,",
            "commands::install_dream_skin_market_theme,",
            "commands::import_dream_skin_theme_package,",
        ] {
            assert!(!source.contains(command), "stale Tauri command {command}");
        }
    }

    #[test]
    fn tray_menu_adds_window_list_only_on_windows_in_all_languages() {
        let source =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/lib.rs")).unwrap();

        let menu = source.split_once("fn tray_menu_items").unwrap().1
            .split_once("fn show_codex_windows").unwrap().0;
        assert!(menu.contains("if cfg!(windows)"));
        assert!(menu.contains("Menu::with_items(app, &[&show, &windows, &quit])"));
        assert!(menu.contains("Menu::with_items(app, &[&show, &quit])"));
        assert_eq!(source.matches("tray_menu_items(").count(), 2);
        assert!(source.contains("TRAY_MENU_WINDOWS => show_codex_windows(app)"));
        assert!(source.contains("commands::restore_codex_multi_instance,"));
        assert!(!source.contains("tray_apply_dream_skin"));
        assert!(!source.contains("apply_dream_skin_from_tray"));
    }

    #[test]
    fn dream_skin_theme_activation_rolls_back_image_and_settings_on_save_failure() {
        let source =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/commands.rs"))
                .unwrap();
        let start = source
            .find("pub async fn activate_dream_skin_theme")
            .unwrap();
        let end = source[start..]
            .find("pub async fn dream_skin_status")
            .map(|offset| start + offset)
            .unwrap();
        let activation = &source[start..end];

        assert!(activation.contains("activate_dream_skin_theme_with_settings"));
        assert!(!activation.contains("store.save(&previous)"));
        assert!(activation.contains("previous_runtime_signature"));
        assert!(activation.contains("theme_changed"));
        assert!(activation.contains("pending_restart"));
    }

    #[test]
    fn restore_dream_skin_skips_restart_prompt_when_live_cleaned_and_base_theme_unchanged() {
        let (status, message) = restore_dream_skin_outcome(false, true, Ok(()));
        assert!(!status.restart_required, "实时清理成功且未改基础主题时不应要求重启");
        assert_eq!(status.state, codex_plus_core::dream_skin_runtime::DreamSkinState::Pass);
        assert!(!message.contains("重启"), "提示文案不应提示重启：{message}");

        // 基础主题文件被改动（例如 Windows config.toml 被还原）时，仍应提示重启。
        let (status, message) = restore_dream_skin_outcome(true, true, Ok(()));
        assert!(status.restart_required);
        assert!(message.contains("重启 Codex"));

        // Codex 没在运行时，不应提示重启，给出下次启动生效提示。
        let (status, message) = restore_dream_skin_outcome(false, false, Err("connection refused".into()));
        assert!(!status.restart_required);
        assert_eq!(status.state, codex_plus_core::dream_skin_runtime::DreamSkinState::NotRunning);
        assert!(message.contains("下次启动"));

        // Codex 在运行但实时清理失败时，应提示重启并附带失败原因。
        let (status, message) = restore_dream_skin_outcome(false, true, Err("cdp timeout".into()));
        assert!(status.restart_required);
        assert!(message.contains("重启 Codex") && message.contains("cdp timeout"));
    }

    #[test]
    fn activate_dream_skin_prompts_restart_when_base_theme_changed_without_theme_switch() {
        let live_ok = Ok(codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus::restored());
        let fallback = codex_plus_core::dream_skin_runtime::DreamSkinRuntimeStatus::not_running(true, false);

        let (status, saved_for_next_launch, message) =
            activate_dream_skin_same_theme_outcome(true, live_ok.clone(), fallback.clone());
        assert!(saved_for_next_launch, "基础主题文件改动时应标记需重启生效");
        assert!(status.restart_required);
        assert!(message.contains("重启 Codex"));

        let (status, saved_for_next_launch, message) =
            activate_dream_skin_same_theme_outcome(false, live_ok, fallback);
        assert!(!saved_for_next_launch, "基础主题未改动且实时应用成功时不应要求重启");
        assert!(!status.restart_required);
        assert!(!message.contains("重启"));
    }

    #[test]
    fn read_tail_returns_requested_lines_from_file_end() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("codex-plus.log");
        std::fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();

        let result = read_tail(&path, 2).unwrap();

        assert_eq!(result.text, "three\nfour");
        assert_eq!(result.file_size, 19);
        assert!(!result.truncated);
    }

    #[test]
    fn read_tail_does_not_load_prefix_when_log_is_large() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("codex-plus.log");
        let mut contents = String::from("prefix-should-not-appear\n");
        contents.push_str(&"x".repeat((MAX_LOG_TAIL_READ_BYTES as usize) + 128));
        contents.push_str("\nlast-1\nlast-2\n");
        std::fs::write(&path, contents).unwrap();

        let result = read_tail(&path, 2).unwrap();

        assert_eq!(result.text, "last-1\nlast-2");
        assert!(result.truncated);
        assert!(!result.text.contains("prefix-should-not-appear"));
    }

    #[test]
    fn relay_payload_does_not_expose_token_text() {
        let payload = relay_payload(
            codex_plus_core::relay_config::RelayStatus {
                authenticated: true,
                auth_source: "registry.json".to_string(),
                account_label: Some("user@example.test".to_string()),
                config_path: "config.toml".to_string(),
                configured: true,
                requires_openai_auth: true,
                has_bearer_token: true,
            },
            None,
        );
        let text = serde_json::to_string(&payload).unwrap();

        assert!(!text.contains("sk-"));
        assert!(text.contains("hasBearerToken"));
    }

    #[test]
    fn provider_doctor_recommendation_prioritizes_actionable_failures() {
        let recommendation = provider_doctor_recommendation(&[
            ProviderDoctorCheck {
                id: "models".to_string(),
                title: "模型列表".to_string(),
                status: "failed".to_string(),
                detail: "上游不支持 /v1/models".to_string(),
            },
            ProviderDoctorCheck {
                id: "request".to_string(),
                title: "真实请求".to_string(),
                status: "failed".to_string(),
                detail: "HTTP 404".to_string(),
            },
        ]);

        assert!(recommendation.contains("/v1/models"));
    }

    #[test]
    fn provider_doctor_recommendation_does_not_blame_model_list_for_request_warning() {
        let recommendation = provider_doctor_recommendation(&[
            ProviderDoctorCheck {
                id: "models".to_string(),
                title: "模型列表".to_string(),
                status: "ok".to_string(),
                detail: "已看到测试模型".to_string(),
            },
            ProviderDoctorCheck {
                id: "request".to_string(),
                title: "真实请求".to_string(),
                status: "warning".to_string(),
                detail: "incomplete".to_string(),
            },
        ]);

        assert!(!recommendation.contains("模型列表"));
        assert!(recommendation.contains("未完成"));
    }

    #[test]
    fn provider_doctor_recommendation_reports_model_warning() {
        let recommendation = provider_doctor_recommendation(&[
            ProviderDoctorCheck {
                id: "config".to_string(),
                title: "配置完整性".to_string(),
                status: "ok".to_string(),
                detail: "https://example.test/v1 / Responses API".to_string(),
            },
            ProviderDoctorCheck {
                id: "models".to_string(),
                title: "模型列表".to_string(),
                status: "warning".to_string(),
                detail: "未看到测试模型".to_string(),
            },
            ProviderDoctorCheck {
                id: "request".to_string(),
                title: "真实请求".to_string(),
                status: "ok".to_string(),
                detail: "HTTP 200".to_string(),
            },
        ]);

        assert!(recommendation.contains("测试模型"));
    }

    #[test]
    fn aggregate_relay_injection_writes_local_proxy_without_chatgpt_auth() {
        let _guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        // 只验证旧聚合链路，不读取运行中管理器的真实聚合设置和登录快照。
        // 本地主线的同名单测（e0cb49cd）与远端（eb241dbf）做的是同一件事，
        // 这里采用远端版本：额外写入一份默认 settings.json，隔离更彻底。
        let settings_path = temp.path().join("settings.json");
        std::fs::write(
            &settings_path,
            serde_json::to_vec(&BackendSettings::default()).unwrap(),
        )
        .unwrap();
        let previous = codex_plus_core::paths::set_settings_path_for_tests(Some(settings_path));

        let result = apply_aggregate_relay_injection_to_home(
            temp.path(),
            codex_plus_core::settings::RelaySessionProvider::Custom,
        );
        codex_plus_core::paths::set_settings_path_for_tests(previous);
        let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();

        assert_eq!(result.status, "ok");
        assert!(result.payload.configured);
        assert!(!result.payload.authenticated);
        assert!(config.contains(r#"base_url = "http://127.0.0.1:57321/v1""#));
        assert!(config.contains(r#"experimental_bearer_token = "codex-plus-aggregate""#));
    }

    fn launch_request(sync_active_relay: bool) -> LaunchRequest {
        LaunchRequest {
            app_path: String::new(),
            debug_port: 9229,
            helper_port: 57321,
            sync_active_relay,
        }
    }

    fn routed_pure_api_settings() -> BackendSettings {
        BackendSettings {
            active_relay_id: "source".to_string(),
            relay_profiles: vec![RelayProfile {
                id: "source".to_string(),
                name: "Source".to_string(),
                base_url: "https://source.example/v1".to_string(),
                upstream_base_url: "https://source.example/v1".to_string(),
                api_key: "sk-source".to_string(),
                protocol: codex_plus_core::settings::RelayProtocol::Responses,
                relay_mode: codex_plus_core::settings::RelayMode::PureApi,
                config_contents: "model_provider = \"custom\"\n\n[model_providers.custom]\nname = \"custom\"\nwire_api = \"responses\"\nbase_url = \"https://source.example/v1\"\n"
                    .to_string(),
                auth_contents: "{\"OPENAI_API_KEY\":\"sk-source\"}\n".to_string(),
                model_routes: vec![codex_plus_core::settings::RelayModelRoute {
                    model: "gpt-5.6-luna".to_string(),
                    target_relay_id: "target".to_string(),
                    target_model: String::new(),
                }],
                ..RelayProfile::default()
            }],
            ..BackendSettings::default()
        }
    }

    #[test]
    fn launch_request_defaults_active_relay_sync_to_false() {
        let request: LaunchRequest = serde_json::from_value(json!({})).unwrap();
        let requested: LaunchRequest =
            serde_json::from_value(json!({ "syncActiveRelay": true })).unwrap();

        assert!(!request.sync_active_relay);
        assert!(requested.sync_active_relay);
    }

    #[test]
    fn active_routed_pure_api_sync_writes_local_proxy() {
        let temp = tempfile::tempdir().unwrap();

        sync_active_relay_to_home(&routed_pure_api_settings(), temp.path()).unwrap();

        let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
        assert!(config.contains(r#"base_url = "http://127.0.0.1:57321/v1""#));
        assert!(!config.contains(r#"base_url = "https://source.example/v1""#));
    }

    /// #3115：重启时的同步也要遵守「切换时保留」——live 里改过的 MCP 条目（路径、超时、env）
    /// 不被供应商快照里的旧条目顶掉；不开时仍按快照写，默认行为不变。
    #[test]
    fn active_relay_sync_honors_preserve_nonprovider_setting() {
        for preserve in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            std::fs::write(
                temp.path().join("config.toml"),
                "model = \"gpt-5\"\n\n[mcp_servers.my_tool]\ncommand = \"/new/my-tool\"\ntool_timeout_sec = 120\n\n[mcp_servers.my_tool.env]\nMY_TOKEN = \"live-token\"\n",
            )
            .unwrap();
            let settings = BackendSettings {
                active_relay_id: "relay".to_string(),
                relay_preserve_nonprovider_settings: preserve,
                relay_profiles: vec![RelayProfile {
                    id: "relay".to_string(),
                    relay_mode: RelayMode::PureApi,
                    base_url: "https://relay.example/v1".to_string(),
                    api_key: "sk-relay".to_string(),
                    config_contents: "model = \"qwen3-coder\"\nmodel_provider = \"custom\"\n\n[model_providers.custom]\nname = \"custom\"\nbase_url = \"https://relay.example/v1\"\nwire_api = \"responses\"\nexperimental_bearer_token = \"sk-relay\"\n\n[mcp_servers.my_tool]\ncommand = \"/old/my-tool\"\n".to_string(),
                    auth_contents: "{\"OPENAI_API_KEY\":\"sk-relay\"}\n".to_string(),
                    ..RelayProfile::default()
                }],
                ..BackendSettings::default()
            };

            sync_active_relay_to_home(&settings, temp.path()).unwrap();

            let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
            assert!(config.contains("https://relay.example/v1"), "{config}");
            // 开：live 的新路径、超时、env 胜出；关：快照里的旧条目胜出（与切换路径一致）。
            assert_eq!(config.contains("/new/my-tool"), preserve, "preserve={preserve}：{config}");
            assert_eq!(config.contains("/old/my-tool"), !preserve, "preserve={preserve}：{config}");
            if preserve {
                assert!(config.contains("tool_timeout_sec = 120") && config.contains("live-token"), "{config}");
            }
        }
    }

    #[test]
    fn active_official_sync_preserves_newer_desktop_login() {
        use base64::Engine;

        let dir = tempfile::tempdir().unwrap();
        let auth = dir.path().join("auth.json");
        let subject = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"sub":"fixture"}"#);
        let login = |stamp: &str, generation: &str| {
            json!({
                "auth_mode": "chatgpt",
                "last_refresh": stamp,
                "tokens": {
                    "account_id": "workspace",
                    "id_token": format!("e30.{subject}."),
                    "access_token": format!("access-{generation}"),
                    "refresh_token": format!("refresh-{generation}"),
                }
            })
        };
        let saved = login("2026-10-01T00:00:00Z", "old");
        let current = login("2026-10-02T00:00:00Z", "new");
        std::fs::write(&auth, current.to_string()).unwrap();
        let settings = BackendSettings {
            active_relay_id: "official".into(),
            native_auth_selection: None,
            relay_profiles: vec![RelayProfile {
                id: "official".into(),
                relay_mode: RelayMode::Official,
                official_mix_api_key: false,
                auth_contents: saved.to_string(),
                ..RelayProfile::default()
            }],
            ..BackendSettings::default()
        };
        sync_active_relay_to_home(&settings, dir.path()).unwrap();
        let restored: Value = serde_json::from_slice(&std::fs::read(auth).unwrap()).unwrap();
        assert_eq!(restored, current);
    }

    #[test]
    fn active_official_sync_applies_edited_catalog_and_window_before_restart() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let mut settings = BackendSettings {
            active_relay_id: "official".into(),
            relay_profiles: vec![RelayProfile {
                id: "official".into(),
                relay_mode: RelayMode::Official,
                official_mix_api_key: false,
                config_contents: "model = 'custom-one'\n".into(),
                model_list: "custom-one\ncustom-two".into(),
                context_window: "200000".into(),
                auto_compact_limit: "150000".into(),
                ..RelayProfile::default()
            }],
            ..BackendSettings::default()
        };
        sync_active_relay_to_home(&settings, home).unwrap();
        settings.relay_profiles[0].context_window = "300000".into();
        settings.relay_profiles[0].auto_compact_limit = "210000".into();
        settings.relay_profiles[0].model_list = "custom-one\ncustom-three".into();
        restart_codex_plus_after_stop(&launch_request(true), home, Some(&settings), |_| {
            let config = std::fs::read_to_string(home.join("config.toml"))?
                .parse::<toml_edit::DocumentMut>()?;
            assert_eq!(config["model_context_window"].as_integer(), Some(300000));
            assert_eq!(config["model_auto_compact_token_limit"].as_integer(), Some(210000));
            let catalog = std::fs::read_to_string(config["model_catalog_json"].as_str().unwrap())?;
            assert!(catalog.contains("custom-three"));
            assert!(!catalog.contains("custom-two"));
            Ok(())
        }).unwrap();
    }

    #[test]
    fn restart_rejects_incomplete_api_credentials_before_spawn_and_restores_live_files() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let config = "model = 'previous'\n";
        let auth = r#"{"OPENAI_API_KEY":"previous-provider","custom":{"keep":true}}"#;
        std::fs::write(home.join("config.toml"), config).unwrap();
        std::fs::write(home.join("auth.json"), auth).unwrap();
        for contents in ["{}", "", "   "] {
            let mut settings = routed_pure_api_settings();
            let target = &mut settings.relay_profiles[0];
            target.api_key.clear();
            target.model_routes.clear();
            target.auth_contents = contents.into();
            target.model_list = "new-one\nnew-two".into();
            let error = restart_codex_plus_after_stop(
                &launch_request(true), home, Some(&settings),
                |_| panic!("缺少 Key 时不能启动 Codex"),
            ).unwrap_err();
            assert!(error.to_string().contains("纯 API 配置写入后未检测到完整"));
            assert_eq!(std::fs::read_to_string(home.join("config.toml")).unwrap(), config);
            assert_eq!(std::fs::read_to_string(home.join("auth.json")).unwrap(), auth);
            assert!(!home.join("model-catalogs/source.json").exists());
        }
    }

    #[test]
    fn active_official_sync_clears_custom_provider_selection() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"custom\"\n\n[model_providers.custom]\nbase_url = \"https://old.example/v1\"\n",
        )
        .unwrap();
        std::fs::write(
            temp.path().join("auth.json"),
            "{\"OPENAI_API_KEY\":\"sk-old\",\"auth_mode\":\"chatgpt\"}\n",
        )
        .unwrap();
        let settings = BackendSettings {
            active_relay_id: "official".to_string(),
            relay_profiles: vec![RelayProfile {
                id: "official".to_string(),
                relay_mode: codex_plus_core::settings::RelayMode::Official,
                official_mix_api_key: false,
                ..RelayProfile::default()
            }],
            ..BackendSettings::default()
        };

        sync_active_relay_to_home(&settings, temp.path()).unwrap();

        let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
        let parsed = config.parse::<toml_edit::DocumentMut>().unwrap();
        let auth = std::fs::read_to_string(temp.path().join("auth.json")).unwrap();
        assert!(parsed.get("model_provider").is_none());
        // 切回官方后残留的 base_url 会让请求继续发往中转站（issue #2216），
        // 所以整段中转站 provider 都要清掉，而不是只清掉「选择」。
        assert!(
            parsed
                .get("model_providers")
                .and_then(|providers| providers.get("custom"))
                .is_none(),
            "leftover relay provider must be removed: {config}"
        );
        assert!(!config.contains("old.example/v1"));
        assert!(!auth.contains("OPENAI_API_KEY"));
        assert!(auth.contains("auth_mode"));
    }

    #[test]
    fn active_aggregate_sync_writes_local_proxy() {
        let temp = tempfile::tempdir().unwrap();
        let settings = BackendSettings {
            active_relay_id: "aggregate".to_string(),
            active_aggregate_relay_id: "aggregate".to_string(),
            relay_profiles: vec![RelayProfile {
                id: "aggregate".to_string(),
                relay_mode: codex_plus_core::settings::RelayMode::Aggregate,
                ..RelayProfile::default()
            }],
            aggregate_relay_profiles: vec![codex_plus_core::settings::AggregateRelayProfile {
                id: "aggregate".to_string(),
                name: "Aggregate".to_string(),
                session_provider: codex_plus_core::settings::RelaySessionProvider::Custom,
                model_aggregation_enabled: false,
                strategy: codex_plus_core::settings::AggregateRelayStrategy::Failover,
                members: Vec::new(),
                routes: Vec::new(),
                default_relay_id: String::new(),
                sync_default_member_login: false,
                auto_review_relay_id: String::new(),
                memory_relay_id: String::new(),
                memory_extract_model: String::new(),
                memory_consolidation_model: String::new(),
                title_relay_id: String::new(),
                title_model: String::new(),
            }],
            ..BackendSettings::default()
        };

        sync_active_relay_to_home(&settings, temp.path()).unwrap();

        let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
        assert!(config.contains(r#"base_url = "http://127.0.0.1:57321/v1""#));
        assert!(config.contains(r#"experimental_bearer_token = "codex-plus-aggregate""#));
    }

    #[test]
    /// 回归（issue #1604）：用户点「重启 Codex」走的就是这条同步路径。
    /// 现场遗留的 0 字节 auth.json 必须被修复成合法 JSON，否则仍然停在登录页。
    fn active_aggregate_sync_repairs_empty_auth_json() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("auth.json"), "").unwrap();
        let settings = BackendSettings {
            active_relay_id: "aggregate".to_string(),
            active_aggregate_relay_id: "aggregate".to_string(),
            relay_profiles: vec![RelayProfile {
                id: "aggregate".to_string(),
                relay_mode: codex_plus_core::settings::RelayMode::Aggregate,
                ..RelayProfile::default()
            }],
            aggregate_relay_profiles: vec![codex_plus_core::settings::AggregateRelayProfile {
                id: "aggregate".to_string(),
                name: "Aggregate".to_string(),
                session_provider: codex_plus_core::settings::RelaySessionProvider::Custom,
                model_aggregation_enabled: false,
                strategy: codex_plus_core::settings::AggregateRelayStrategy::Failover,
                members: Vec::new(),
                routes: Vec::new(),
                default_relay_id: String::new(),
                sync_default_member_login: false,
                auto_review_relay_id: String::new(),
                memory_relay_id: String::new(),
                memory_extract_model: String::new(),
                memory_consolidation_model: String::new(),
                title_relay_id: String::new(),
                title_model: String::new(),
            }],
            ..BackendSettings::default()
        };

        sync_active_relay_to_home(&settings, temp.path()).unwrap();

        let raw = std::fs::read_to_string(temp.path().join("auth.json")).unwrap();
        let auth: serde_json::Value =
            serde_json::from_str(&raw).expect("重启同步后 auth.json 必须是合法 JSON");
        assert_eq!(
            auth.get("OPENAI_API_KEY").and_then(|item| item.as_str()),
            Some("codex-plus-aggregate")
        );
    }

    /// 模型聚合 + `[features] multi_agent_v2` 时，重启同步要带回冲突提示，
    /// 否则跨供应商子代理会在加密任务上静默失败（issue：feature flag 优先于目录）。
    #[test]
    fn model_aggregation_restart_reports_multi_agent_v2_conflict() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            "model = \"old\"\n[features]\nmulti_agent_v2 = true\n",
        )
        .unwrap();
        let settings = BackendSettings {
            active_relay_id: "aggregate".to_string(),
            active_aggregate_relay_id: "aggregate".to_string(),
            relay_profiles: vec![
                RelayProfile {
                    id: "deepseek".to_string(),
                    name: "DeepSeek".to_string(),
                    model: "deepseek-chat".to_string(),
                    base_url: "https://deepseek.example/v1".to_string(),
                    api_key: "sk-test-redacted".to_string(),
                    relay_mode: codex_plus_core::settings::RelayMode::PureApi,
                    ..RelayProfile::default()
                },
                RelayProfile {
                    id: "aggregate".to_string(),
                    relay_mode: codex_plus_core::settings::RelayMode::Aggregate,
                    ..RelayProfile::default()
                },
            ],
            aggregate_relay_profiles: vec![codex_plus_core::settings::AggregateRelayProfile {
                id: "aggregate".to_string(),
                name: "Aggregate".to_string(),
                session_provider: codex_plus_core::settings::RelaySessionProvider::Custom,
                model_aggregation_enabled: true,
                strategy: codex_plus_core::settings::AggregateRelayStrategy::Failover,
                members: vec![codex_plus_core::settings::AggregateRelayMember {
                    relay_id: "deepseek".to_string(),
                    weight: 1,
                }],
                routes: Vec::new(),
                default_relay_id: String::new(),
                sync_default_member_login: false,
                auto_review_relay_id: String::new(),
                memory_relay_id: String::new(),
                memory_extract_model: String::new(),
                memory_consolidation_model: String::new(),
                title_relay_id: String::new(),
                title_model: String::new(),
            }],
            ..BackendSettings::default()
        };

        let warnings = restart_codex_plus_after_stop(
            &launch_request(true),
            temp.path(),
            Some(&settings),
            |_| Ok(()),
        )
        .unwrap();

        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("multi_agent_v2"), "{warnings:?}");
    }

    #[test]
    fn failed_active_relay_sync_does_not_spawn_or_change_live_files() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("config.toml"), "model = \"old\"\n").unwrap();
        std::fs::write(temp.path().join("auth.json"), "{\"old\":true}\n").unwrap();
        let settings = BackendSettings {
            active_relay_id: "broken".to_string(),
            relay_profiles: vec![RelayProfile {
                id: "broken".to_string(),
                base_url: String::new(),
                api_key: String::new(),
                relay_mode: codex_plus_core::settings::RelayMode::PureApi,
                ..RelayProfile::default()
            }],
            ..BackendSettings::default()
        };
        let spawned = std::cell::Cell::new(false);

        let result = restart_codex_plus_after_stop(
            &launch_request(true),
            temp.path(),
            Some(&settings),
            |_| {
                spawned.set(true);
                Ok(())
            },
        );

        assert!(result.is_err());
        assert!(!spawned.get());
        assert_eq!(
            std::fs::read_to_string(temp.path().join("config.toml")).unwrap(),
            "model = \"old\"\n"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("auth.json")).unwrap(),
            "{\"old\":true}\n"
        );
    }

    #[test]
    fn restart_stops_codex_then_runtime_before_checking_native_cleanup() {
        let events = std::cell::RefCell::new(Vec::new());
        stop_codex_plus_for_restart(
            || {
                events.borrow_mut().push("codex");
                Ok(())
            },
            || {
                events.borrow_mut().push("runtime");
                Ok(())
            },
            || {
                events.borrow_mut().push("cleanup");
                Ok(codex_plus_core::native_browser::NativeBrowserShutdown::Ready)
            },
        )
        .unwrap();
        assert_eq!(*events.borrow(), ["codex", "runtime", "cleanup"]);
    }

    #[test]
    fn restore_failure_is_reported_after_runtime_has_stopped() {
        let stopped = std::cell::Cell::new(false);
        let shutdown = stop_codex_plus_for_restart(
            || Ok(()),
            || {
                stopped.set(true);
                Ok(())
            },
            || Ok(codex_plus_core::native_browser::NativeBrowserShutdown::RestoreFailed),
        )
        .unwrap();
        assert!(stopped.get());
        assert_eq!(
            shutdown,
            codex_plus_core::native_browser::NativeBrowserShutdown::RestoreFailed
        );
    }

    #[test]
    fn restart_stop_errors_name_the_step_that_failed() {
        let browser = restart_stop_failure_message(&RestartStopError::NativeBrowser(
            anyhow::Error::new(codex_plus_core::native_browser::NativeBrowserCleanupStillRunning),
        ));
        let runtime = restart_stop_failure_message(&RestartStopError::Runtime(anyhow::anyhow!(
            "runtime still exiting"
        )));
        assert!(browser.contains("原生浏览器文件仍在恢复"));
        assert!(runtime.contains("后台服务尚未清理完成"));
        assert!(!runtime.contains("原生浏览器文件仍在恢复"));
        let codex = restart_stop_failure_message(&RestartStopError::Codex(anyhow::anyhow!(
            "app remains running"
        )));
        assert!(codex.contains("Codex 进程尚未确认退出"));
        let failed = restart_stop_failure_message(&RestartStopError::NativeBrowser(
            anyhow::anyhow!("Invalid native cleanup receipt"),
        ));
        assert!(failed.contains("原生浏览器文件恢复失败"));
    }

    #[test]
    fn stop_errors_name_the_step_without_mentioning_a_new_instance() {
        // 侧栏「停止 Codex」不会启动新实例，提示里不能出现「未启动新实例」这类重启用语。
        let codex = stop_failure_message(&RestartStopError::Codex(anyhow::anyhow!(
            "app remains running"
        )));
        let runtime = stop_failure_message(&RestartStopError::Runtime(anyhow::anyhow!(
            "runtime still exiting"
        )));
        let browser =
            stop_failure_message(&RestartStopError::NativeBrowser(anyhow::anyhow!("receipt")));
        assert!(codex.contains("Codex 进程尚未确认退出"));
        assert!(runtime.contains("后台服务尚未清理完成"));
        assert!(browser.contains("原生浏览器文件尚未恢复"));
        for message in [codex, runtime, browser] {
            assert!(!message.contains("新实例"), "{message}");
        }
    }

    #[test]
    fn restart_does_not_continue_when_runtime_cleanup_fails() {
        let result = stop_codex_plus_for_restart(
            || Ok(()),
            || anyhow::bail!("runtime still running"),
            || panic!("must not continue before runtime cleanup"),
        );
        assert!(matches!(result, Err(RestartStopError::Runtime(_))));
    }

    #[test]
    fn restart_does_not_cleanup_if_app_stop_fails() {
        let result = stop_codex_plus_for_restart(
            || anyhow::bail!("app remains running"),
            || panic!("must not stop runtime"),
            || panic!("must not wait on cleanup"),
        );
        assert!(matches!(result, Err(RestartStopError::Codex(_))));
    }

    #[test]
    fn failed_spawn_rolls_back_synced_live_files_for_retry() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("config.toml"), "model = \"old\"\n").unwrap();
        std::fs::write(temp.path().join("auth.json"), "{\"old\":true}\n").unwrap();

        let result = restart_codex_plus_after_stop(
            &launch_request(true),
            temp.path(),
            Some(&routed_pure_api_settings()),
            |_| anyhow::bail!("synthetic spawn failure"),
        );

        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(temp.path().join("config.toml")).unwrap(),
            "model = \"old\"\n"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("auth.json")).unwrap(),
            "{\"old\":true}\n"
        );
    }

    #[test]
    fn failed_spawn_rolls_back_only_unchanged_writes_and_restores_prior_migration() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let config = home.join("config.toml");
        let auth = home.join("auth.json");
        let edited = r#"{"external":true}"#;
        std::fs::write(&config, "model = 'old'\n").unwrap();
        codex_plus_core::codex_sqlite::record_pending_thread_model_migration(home, "prior", "old").unwrap();
        let mut settings = routed_pure_api_settings();
        settings.relay_profiles[0]
            .config_contents
            .insert_str(0, "model = 'new'\n");
        let error = restart_codex_plus_after_stop(&launch_request(true), home, Some(&settings), |_| {
            assert_eq!(
                codex_plus_core::codex_sqlite::peek_pending_thread_model_migration_to(home).as_deref(),
                Some("new")
            );
            std::fs::write(&auth, edited)?;
            anyhow::bail!("synthetic spawn failure")
        })
        .unwrap_err();
        assert!(error.to_string().contains("已被其他程序修改"));
        assert_eq!(std::fs::read_to_string(config).unwrap(), "model = 'old'\n");
        assert_eq!(std::fs::read_to_string(auth).unwrap(), edited);
        assert_eq!(
            codex_plus_core::codex_sqlite::peek_pending_thread_model_migration_to(home).as_deref(),
            Some("old")
        );
    }

    #[test]
    fn failed_spawn_restores_only_the_rows_migrated_in_this_launch_and_the_prior_record() {
        use codex_plus_core::codex_sqlite::{
            ThreadModelMigrationGuard, apply_pending_thread_model_migration,
            peek_pending_thread_model_migration_to, record_pending_thread_model_migration,
        };
        for (enabled, prior, success) in [
            (true, true, false),
            (true, false, false),
            (false, true, false),
            (true, true, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path();
            let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
            db.execute_batch(
                "CREATE TABLE threads(id INTEGER PRIMARY KEY, model TEXT);
                 INSERT INTO threads(model) VALUES('prior'),('old'),('custom'),('new'),('old');",
            ).unwrap();
            std::fs::write(home.join("config.toml"), "model = 'old'\n").unwrap();
            if prior {
                record_pending_thread_model_migration(home, "prior", "old").unwrap();
            }
            let mut settings = routed_pure_api_settings();
            settings.thread_model_follow_switch_enabled = enabled;
            settings.relay_profiles[0].config_contents.insert_str(0, "model = 'new'\n");
            let result = restart_codex_plus_after_stop(&launch_request(true), home, Some(&settings), |_| {
                // 内嵌 launcher 在独立线程完成迁移，管理器收到就绪回执后才提交。
                std::thread::scope(|scope| scope.spawn(|| -> anyhow::Result<()> {
                    let guard = ThreadModelMigrationGuard::begin(home)?;
                    let updated = apply_pending_thread_model_migration(home, enabled)?;
                    assert_eq!(updated, if enabled { 2 + usize::from(prior) } else { 0 });
                    guard.commit()
                }).join().unwrap())?;
                assert_eq!(peek_pending_thread_model_migration_to(home).as_deref(), Some("new"));
                db.execute("UPDATE threads SET model='edited' WHERE id=5", [])?;
                anyhow::ensure!(success, "synthetic helper failure");
                Ok(())
            });
            if success {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().to_string(), "synthetic helper failure");
                assert_eq!(std::fs::read_to_string(home.join("config.toml")).unwrap(), "model = 'old'\n");
            }
            assert_eq!(
                peek_pending_thread_model_migration_to(home).as_deref(),
                (prior && !success).then_some("old")
            );
            let rows = db.prepare("SELECT model FROM threads ORDER BY id").unwrap()
                .query_map([], |row| row.get::<_, String>(0)).unwrap()
                .collect::<rusqlite::Result<Vec<_>>>().unwrap();
            if success {
                assert_eq!(rows, ["new", "new", "custom", "new", "edited"]);
            } else {
                assert_eq!(rows, ["prior", "old", "custom", "new", "edited"]);
            }
        }
    }

    #[test]
    fn ordinary_restart_does_not_read_or_change_live_relay_files() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("config.toml"), "model = \"old\"\n").unwrap();
        std::fs::write(temp.path().join("auth.json"), "{\"old\":true}\n").unwrap();
        let spawned = std::cell::Cell::new(false);

        restart_codex_plus_after_stop(&launch_request(false), temp.path(), None, |_| {
            spawned.set(true);
            Ok(())
        })
        .unwrap();

        assert!(spawned.get());
        assert_eq!(
            std::fs::read_to_string(temp.path().join("config.toml")).unwrap(),
            "model = \"old\"\n"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("auth.json")).unwrap(),
            "{\"old\":true}\n"
        );
    }

    #[test]
    fn relay_files_payload_reads_config_and_auth_contents() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            "model_provider = \"custom\"\n",
        )
        .unwrap();
        std::fs::write(
            temp.path().join("auth.json"),
            "{\"OPENAI_API_KEY\":\"sk-test\"}\n",
        )
        .unwrap();

        let payload = relay_files_payload_from_home(temp.path()).unwrap();

        assert!(payload.config_path.ends_with("config.toml"));
        assert!(payload.auth_path.ends_with("auth.json"));
        assert_eq!(payload.config_contents, "model_provider = \"custom\"\n");
        assert_eq!(payload.auth_contents, "{\"OPENAI_API_KEY\":\"sk-test\"}\n");
    }

    #[test]
    fn env_conflict_commands_ignore_codex_home_and_remove_openai_vars() {
        let _codex_home_guard = lock_codex_home_for_test();
        let test_openai_name = "OPENAI_CODEX_PLUS_ENV_CONFLICT_TEST";
        let previous_openai = std::env::var_os(test_openai_name);
        let previous_codex_home = std::env::var_os("CODEX_HOME");
        let temp = tempfile::tempdir().unwrap();
        unsafe {
            std::env::set_var(test_openai_name, "sk-test");
            std::env::set_var("CODEX_HOME", temp.path());
        }

        let check = check_env_conflicts();
        assert_eq!(check.status, "ok");
        assert!(
            check
                .payload
                .conflicts
                .iter()
                .any(|item| item.name == test_openai_name)
        );
        assert!(
            !check
                .payload
                .conflicts
                .iter()
                .any(|item| item.name == "CODEX_HOME")
        );

        codex_plus_core::env_conflicts::remove_process_env_conflicts_for_tests(
            &[test_openai_name.to_string(), "CODEX_HOME".to_string()],
            codex_plus_core::paths::default_app_state_dir().join("test-backups"),
        )
        .unwrap();
        let after = check_env_conflicts();
        assert_eq!(after.status, "ok");
        assert!(
            !after
                .payload
                .conflicts
                .iter()
                .any(|item| item.name == test_openai_name)
        );
        assert_eq!(
            std::env::var_os("CODEX_HOME"),
            Some(temp.path().as_os_str().to_os_string())
        );

        unsafe {
            match previous_openai {
                Some(value) => std::env::set_var(test_openai_name, value),
                None => std::env::remove_var(test_openai_name),
            }
            match previous_codex_home {
                Some(value) => std::env::set_var("CODEX_HOME", value),
                None => std::env::remove_var("CODEX_HOME"),
            }
        }
    }

    #[test]
    fn delete_local_session_falls_back_when_requested_db_no_longer_contains_thread() {
        let _codex_home_guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let previous_codex_home = std::env::var_os("CODEX_HOME");
        let codex_home = temp.path().join("codex-home");
        let sqlite_dir = codex_home.join("sqlite");
        std::fs::create_dir_all(&sqlite_dir).unwrap();
        let stale_db = sqlite_dir.join("codex-dev.db");
        let active_db = sqlite_dir.join("state_5.sqlite");
        let rollout_path = temp.path().join("rollout.jsonl");
        std::fs::write(&rollout_path, "{\"type\":\"message\"}\n").unwrap();
        let stale = rusqlite::Connection::open(&stale_db).unwrap();
        stale
            .execute(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT)",
                [],
            )
            .unwrap();
        drop(stale);
        let active = rusqlite::Connection::open(&active_db).unwrap();
        active
            .execute(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT)",
                [],
            )
            .unwrap();
        active
            .execute(
                "INSERT INTO threads VALUES ('t1', ?1, 'Active Thread')",
                [rollout_path.to_string_lossy().to_string()],
            )
            .unwrap();
        drop(active);

        unsafe {
            std::env::set_var("CODEX_HOME", &codex_home);
        }
        let result = delete_local_session_blocking(DeleteLocalSessionRequest {
            session_id: "t1".to_string(),
            title: "Active Thread".to_string(),
            db_path: Some(stale_db.to_string_lossy().to_string()),
        });
        unsafe {
            if let Some(value) = previous_codex_home {
                std::env::set_var("CODEX_HOME", value);
            } else {
                std::env::remove_var("CODEX_HOME");
            }
        }

        assert_eq!(result.status, "ok");
        assert_eq!(
            result.payload.status,
            codex_plus_core::models::DeleteStatus::LocalDeleted
        );
        let active = rusqlite::Connection::open(&active_db).unwrap();
        assert_eq!(
            active
                .query_row("SELECT COUNT(*) FROM threads WHERE id = 't1'", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap(),
            0
        );
    }

    #[test]
    fn list_project_sessions_keeps_case_distinct_projects_separate() {
        let _codex_home_guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let previous_codex_home = std::env::var_os("CODEX_HOME");
        let home = temp.path().join("codex-home");
        let sqlite = home.join("sqlite");
        std::fs::create_dir_all(&sqlite).unwrap();
        let db = rusqlite::Connection::open(sqlite.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT, cwd TEXT, updated_at_ms INTEGER);\
             INSERT INTO threads VALUES ('upper', '', 'Upper', '/Projects/Foo', 30);\
             INSERT INTO threads VALUES ('upper-slash', '', 'Upper slash', '/Projects/Foo/', 20);\
             INSERT INTO threads VALUES ('lower', '', 'Lower', '/Projects/foo', 10);",
        ).unwrap();
        drop(db);
        unsafe {
            std::env::set_var("CODEX_HOME", &home);
        }
        let upper = list_project_sessions_blocking("/Projects/Foo/".into());
        let lower = list_project_sessions_blocking("/Projects/foo".into());
        restore_codex_home(previous_codex_home);

        assert_eq!(upper.status, "ok");
        assert_eq!(upper.payload.total_count, 2);
        assert_eq!(
            upper
                .payload
                .sessions
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            vec!["upper", "upper-slash"]
        );
        assert_eq!(lower.status, "ok");
        assert_eq!(lower.payload.total_count, 1);
        assert_eq!(lower.payload.sessions[0].id, "lower");
    }

    #[test]
    fn list_local_sessions_legacy_request_and_source_protocol() {
        use codex_plus_core::session_sources::{SessionSourceRuleField, rule_group_key};

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex-home");
        create_session_source_db(&home, 1);
        let store = SettingsStore::new(temp.path().join("settings.json"));
        let rules = vec![session_source_test_rule()];
        store.update(json!({"sessionSourceRules": rules})).unwrap();
        let revision = session_source_rules_revision(&rules);
        let key = rule_group_key(SessionSourceRuleField::Originator, "integration");

        let legacy = serde_json::from_value::<ListLocalSessionsRequest>(json!({})).unwrap();
        assert!(legacy.source_group_key.is_none());
        assert_eq!(legacy.limit, DEFAULT_LOCAL_SESSIONS_PAGE_SIZE);
        let unfiltered = list_local_sessions_with_store_and_home(Some(legacy), &store, &home);
        assert_eq!(unfiltered.status, "ok");
        assert_eq!(unfiltered.payload.total_count, 5);
        assert!(unfiltered.payload.source_group_key.is_none());

        let request = serde_json::from_value(json!({"sourceGroupKey": key, "limit": 1})).unwrap();
        let result = list_local_sessions_with_store_and_home(Some(request), &store, &home);
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(result.status, "ok");
        assert_eq!(value["sourceGroupKey"], key);
        assert_eq!(value["sourceRulesRevision"], revision);
        assert_eq!(value["totalCount"], 4);
        assert_eq!(value["sourceGroups"][0]["key"], key);
        assert_eq!(value["sourceGroups"][0]["label"], "Integration");
        assert_eq!(value["sourceGroups"][0]["count"], 4);
        assert_eq!(value["sourceGroups"][1]["count"], 1);
        assert_eq!(value["sessions"][0]["source"], "cli");
        assert_eq!(value["sessions"][0]["originator"], "integration");
        assert_eq!(value["sessions"][0]["sourceGroupKey"], key);

        let project = list_project_sessions_with_store_and_home("/work/a".into(), &store, &home);
        assert_eq!(project.status, "ok");
        assert_eq!(project.payload.source_rules_revision, revision);
        assert_eq!(project.payload.source_groups[0].key, key);
        assert_eq!(project.payload.sessions[0].source_group_key.as_deref(), Some(key.as_str()));

        for blank in ["", " \t"] {
            let request = serde_json::from_value(json!({"sourceGroupKey": blank})).unwrap();
            let result = list_local_sessions_with_store_and_home(Some(request), &store, &home);
            assert_eq!(result.status, "ok");
            assert_eq!(result.payload.total_count, unfiltered.payload.total_count);
            assert!(result.payload.source_group_key.is_none());
        }
    }

    #[test]
    fn list_local_sessions_rejects_invalid_key_and_unreadable_or_invalid_rules() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex-home");
        create_session_source_db(&home, 1);
        let path = temp.path().join("settings.json");
        let store = SettingsStore::new(path.clone());
        let request = serde_json::from_value(json!({"sourceGroupKey": "bad-key"})).unwrap();
        let result = list_local_sessions_with_store_and_home(Some(request), &store, &home);
        assert_eq!(result.status, "failed");
        assert!(result.payload.sessions.is_empty());

        for contents in ["{", r#"{"sessionSourceRules":[{"field":"source","value":" "}]}"#] {
            fs::write(&path, contents).unwrap();
            let result = list_local_sessions_with_store_and_home(None, &store, &home);
            assert_eq!(result.status, "failed");
            assert!(result.message.contains("读取会话来源规则失败"));
            assert!(result.payload.sessions.is_empty());
            let request = serde_json::from_value(json!({
                "sourceGroupKey": codex_plus_core::session_sources::unknown_group_key(),
            })).unwrap();
            let group = list_source_group_sessions_with_store_and_home(request, &store, &home);
            assert_eq!(group.status, "failed");
            assert!(group.message.contains("读取会话来源规则失败"));
            assert!(group.payload.sessions.is_empty());
        }
    }

    #[test]
    fn list_source_group_sessions_returns_entire_filtered_group() {
        use codex_plus_core::session_sources::{SessionSourceRuleField, rule_group_key};

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex-home");
        create_session_source_db(&home, 137);
        let store = SettingsStore::new(temp.path().join("settings.json"));
        let rules = vec![session_source_test_rule()];
        store.update(json!({"sessionSourceRules": rules})).unwrap();
        let key = rule_group_key(SessionSourceRuleField::Originator, "integration");
        let revision = session_source_rules_revision(&rules);
        let request = serde_json::from_value(json!({
            "sourceGroupKey": key,
            "query": "  needle match  ",
            "cwd": "/work/a",
            "archived": true,
            "expectedSourceRulesRevision": revision,
        })).unwrap();
        let result = list_source_group_sessions_with_store_and_home(request, &store, &home);
        assert_eq!(result.status, "ok");
        let payload = result.payload;
        assert_eq!(payload.source_group_key.as_deref(), Some(key.as_str()));
        assert_eq!(payload.source_rules_revision, revision);
        assert_eq!(payload.query, "needle match");
        assert_eq!(payload.archived, Some(true));
        assert_eq!(payload.sessions.len(), 137);
        assert_eq!(payload.total_count, 137);
        assert_eq!(payload.limit, 137);
        assert_eq!(payload.offset, 0);
        assert!(!payload.has_more);
        assert_eq!(payload.projects.len(), 1);
        assert_eq!(payload.projects[0].count, 137);
        assert_eq!(payload.source_groups.iter().map(|group| group.count).sum::<usize>(), 138);
        assert!(payload.sessions.iter().all(|session| session.id.starts_with("match-")));
    }

    #[test]
    fn list_source_group_sessions_rejects_invalid_keys_and_changed_rules() {
        use codex_plus_core::session_sources::{SessionSourceRuleField, rule_group_key};

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex-home");
        create_session_source_db(&home, 1);
        let store = SettingsStore::new(temp.path().join("settings.json"));
        for key in ["", " \t", "bad-key"] {
            let request = serde_json::from_value(json!({"sourceGroupKey": key})).unwrap();
            let result = list_source_group_sessions_with_store_and_home(request, &store, &home);
            assert_eq!(result.status, "failed");
            assert!(result.payload.sessions.is_empty());
        }
        let mut rule = session_source_test_rule();
        let previous = session_source_rules_revision(std::slice::from_ref(&rule));
        rule.label = "Renamed".into();
        store.update(json!({"sessionSourceRules": [rule]})).unwrap();
        let current = session_source_rules_revision(&[rule]);
        let request = serde_json::from_value(json!({
            "sourceGroupKey": rule_group_key(SessionSourceRuleField::Originator, "integration"),
            "expectedSourceRulesRevision": previous,
        })).unwrap();
        let result = list_source_group_sessions_with_store_and_home(request, &store, &home);
        assert_eq!(result.status, "failed");
        assert!(result.message.starts_with("source_rules_revision_conflict"));
        assert_eq!(result.payload.source_rules_revision, current);
        assert!(result.payload.sessions.is_empty());
    }

    #[test]
    fn list_source_group_sessions_distinguishes_partial_failure_from_empty_group() {
        use codex_plus_core::session_sources::{auto_group_key, unknown_group_key};

        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("codex-home");
        create_session_source_db(&home, 1);
        let store = SettingsStore::new(temp.path().join("settings.json"));
        let request = serde_json::from_value(json!({"sourceGroupKey": unknown_group_key()})).unwrap();
        let empty = list_source_group_sessions_with_store_and_home(request, &store, &home);
        assert_eq!(empty.status, "ok");
        assert!(empty.payload.sessions.is_empty());
        assert_eq!(empty.payload.total_count, 0);
        assert_eq!(empty.payload.limit, 1);

        fs::write(home.join("state_5.sqlite"), b"not a database").unwrap();
        let request = serde_json::from_value(json!({
            "sourceGroupKey": auto_group_key(Some("cli"), Some("integration")),
        })).unwrap();
        let partial = list_source_group_sessions_with_store_and_home(request, &store, &home);
        assert_eq!(partial.status, "failed");
        assert!(partial.message.contains("部分错误"));
        assert_eq!(partial.payload.sessions.len(), 4);

        fs::write(home.join("sqlite/broken.db"), b"not a database").unwrap();
        let request = serde_json::from_value(json!({
            "sourceGroupKey": auto_group_key(Some("cli"), Some("integration")),
        })).unwrap();
        let failed = list_source_group_sessions_with_store_and_home(request, &store, &home);
        assert_eq!(failed.status, "failed");
        assert!(failed.message.contains("broken.db"));
        assert!(failed.payload.sessions.is_empty());
    }

    #[test]
    fn save_session_source_rules_only_changes_rules_and_returns_committed_revisions() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let store = SettingsStore::new(path.clone());
        store.update(json!({"enhancementsEnabled": false})).unwrap();
        let mut before: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        before["futureField"] = json!({"nested": [1, 2]});
        fs::write(&path, serde_json::to_vec(&before).unwrap()).unwrap();
        let unrelated_paths = ["config.toml", "model-catalog.json", "launch-status.json"];
        for name in unrelated_paths {
            fs::write(temp.path().join(name), name).unwrap();
        }
        let previous = store.revision().unwrap();
        let rules = vec![session_source_test_rule()];
        let request = serde_json::from_value(json!({"rules": rules, "expectedRevision": previous})).unwrap();
        let result = save_session_source_rules_with_store(request, &store);
        assert_eq!(result.status, "ok", "{}", result.message);
        let value = serde_json::to_value(&result).unwrap();
        let mut after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let saved_rule_value = after.as_object_mut().unwrap().remove("sessionSourceRules").unwrap();
        assert_eq!(saved_rule_value, json!(rules));
        before.as_object_mut().unwrap().remove("sessionSourceRules");
        assert_eq!(before, after);
        assert_eq!(value["rules"], saved_rule_value);
        assert_eq!(value["sourceRulesRevision"], session_source_rules_revision(&rules));
        assert_eq!(value["settingsRevision"], store.revision().unwrap());
        assert_ne!(value["settingsRevision"], previous);
        assert_eq!(normalize_settings_before_save(store.load().unwrap()).session_source_rules, rules);
        for name in unrelated_paths {
            assert_eq!(fs::read_to_string(temp.path().join(name)).unwrap(), name);
        }
    }

    #[test]
    fn save_session_source_rules_rejects_blank_duplicate_and_stale_updates_without_writing() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let store = SettingsStore::new(path.clone());
        let rule = session_source_test_rule();
        store.update(json!({"sessionSourceRules": [rule]})).unwrap();
        let committed = fs::read(&path).unwrap();
        let mut blank = rule.clone();
        blank.value = " \t".into();
        for (rules, expected_revision, message) in [
            (vec![blank], None, "must not be blank"),
            (vec![rule.clone(), rule], None, "duplicate"),
            (Vec::new(), Some("missing".into()), "settings_revision_conflict"),
        ] {
            let request = SaveSessionSourceRulesRequest { rules, expected_revision };
            let result = save_session_source_rules_with_store(request, &store);
            assert_eq!(result.status, "failed");
            assert!(result.message.contains(message), "{}", result.message);
            assert_eq!(fs::read(&path).unwrap(), committed);
        }
    }

    #[test]
    fn save_session_source_rules_accepts_missing_or_omitted_revision_but_not_empty_revision() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let store = SettingsStore::new(path.clone());
        let rule = session_source_test_rule();
        let request = serde_json::from_value(json!({"rules": [rule], "expectedRevision": ""})).unwrap();
        let result = save_session_source_rules_with_store(request, &store);
        assert_eq!(result.status, "failed");
        assert!(result.message.contains("settings_revision_conflict"));
        assert!(!path.exists());

        let request = serde_json::from_value(json!({"rules": [rule], "expectedRevision": "missing"})).unwrap();
        let result = save_session_source_rules_with_store(request, &store);
        assert_eq!(result.status, "ok");
        let request = serde_json::from_value(json!({"rules": []})).unwrap();
        let result = save_session_source_rules_with_store(request, &store);
        assert_eq!(result.status, "ok");
        assert!(store.load().unwrap().session_source_rules.is_empty());
        assert_eq!(result.payload.source_rules_revision, session_source_rules_revision(&[]));
    }

    #[test]
    fn save_session_source_rules_reports_disabled_policies_only_for_match_changes() {
        let temp = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(temp.path().join("settings.json"));
        let mut rule = session_source_test_rule();
        let save = |rule: SessionSourceRule| {
            save_session_source_rules_with_store(
                SaveSessionSourceRulesRequest {
                    rules: vec![rule],
                    expected_revision: Some(store.revision().unwrap()),
                },
                &store,
            )
        };
        assert_eq!(save(rule.clone()).status, "ok");
        let policy = session_retention_test_policy();
        store.save_session_retention_policy(policy.clone(), Some(&store.revision().unwrap())).unwrap();
        rule.label = "Renamed label".into();
        let saved = save(rule.clone());
        assert_eq!(saved.status, "ok", "{}", saved.message);
        assert_eq!(serde_json::to_value(saved).unwrap()["disabledPolicyGroupKeys"], json!([]));
        assert!(store.load().unwrap().session_retention_policies[0].enabled);

        rule.value = "new-condition".into();
        let saved = save(rule);
        assert_eq!(saved.status, "ok", "{}", saved.message);
        assert_eq!(serde_json::to_value(saved).unwrap()["disabledPolicyGroupKeys"], json!([policy.group_key]));
        assert!(!store.load().unwrap().session_retention_policies[0].enabled);
    }

    fn session_retention_test_policy() -> SessionRetentionPolicy {
        SessionRetentionPolicy {
            group_key: codex_plus_core::session_sources::auto_group_key(Some("cli"), None),
            enabled: true,
            older_than_days: Some(7),
            keep_latest_count: None,
            include_archived: false,
            approved_rules_digest: None,
        }
    }

    #[test]
    fn save_session_retention_policy_is_revisioned_and_only_updates_retention_fields() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let store = SettingsStore::new(path.clone());
        let initial = json!({
            "enhancementsEnabled": true,
            "codexAppDreamSkinEnabled": true,
            "futureField": {"preserve": [1,2]}
        });
        fs::write(&path, initial.to_string()).unwrap();
        let unrelated = ["config.toml", "model-catalog.json", "launch-status.json", "dream-skin.json"];
        for name in unrelated {
            fs::write(temp.path().join(name), name).unwrap();
        }
        let initial_revision = store.revision().unwrap();
        let mut policy = session_retention_test_policy();
        let missing = serde_json::from_value(json!({"policy": policy})).unwrap();
        let rejected = save_session_retention_policy_with_store(missing, &store);
        assert!(rejected.message.contains("settings_revision_conflict"));
        assert_eq!(store.revision().unwrap(), initial_revision);
        let request = serde_json::from_value(json!({
            "policy": policy,
            "expectedRevision": initial_revision,
        })).unwrap();
        let saved = save_session_retention_policy_with_store(request, &store);
        assert_eq!(saved.status, "ok", "{}", saved.message);
        assert!(saved.payload.policies[0].enabled);
        assert!(saved.payload.policies[0].approved_rules_digest.is_some());
        assert_eq!(serde_json::to_value(&saved).unwrap()["settingsRevision"], store.revision().unwrap());
        let committed = fs::read(&path).unwrap();
        let mut invalid = policy.clone();
        invalid.older_than_days = Some(0);
        for (policy, revision, reason) in [
            (policy.clone(), initial_revision, "settings_revision_conflict"),
            (invalid, saved.payload.settings_revision.clone(), "olderThanDays is out of range"),
        ] {
            let rejected = save_session_retention_policy_with_store(
                SaveSessionRetentionPolicyRequest { policy, expected_revision: Some(revision) },
                &store,
            );
            assert_eq!(rejected.status, "failed");
            assert!(rejected.message.contains(reason), "{}", rejected.message);
            assert_eq!(fs::read(&path).unwrap(), committed);
        }
        policy.enabled = false;
        let disabled = save_session_retention_policy_with_store(
            SaveSessionRetentionPolicyRequest {
                policy,
                expected_revision: Some(saved.payload.settings_revision),
            },
            &store,
        );
        assert_eq!(disabled.status, "ok", "{}", disabled.message);
        assert!(!disabled.payload.policies[0].enabled);
        assert_eq!(store.load().unwrap().session_retention_policies, disabled.payload.policies);
        let mut after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        after.as_object_mut().unwrap().remove("sessionRetentionPolicies");
        after.as_object_mut().unwrap().remove("_sessionRetentionApproval");
        assert_eq!(after, initial);
        for name in unrelated {
            assert_eq!(fs::read_to_string(temp.path().join(name)).unwrap(), name);
        }
    }

    fn session_source_test_rule() -> SessionSourceRule {
        SessionSourceRule {
            field: codex_plus_core::session_sources::SessionSourceRuleField::Originator,
            value: "integration".into(),
            label: "Integration".into(),
        }
    }

    fn create_session_source_db(home: &Path, matching: usize) {
        let sqlite = home.join("sqlite");
        fs::create_dir_all(&sqlite).unwrap();
        let mut db = rusqlite::Connection::open(sqlite.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT, cwd TEXT, archived INTEGER, updated_at_ms INTEGER, source TEXT, originator TEXT);
             INSERT INTO threads VALUES ('other-source', '', 'Needle match', '/work/a', 1, -4, 'exec', 'different');
             INSERT INTO threads VALUES ('other-cwd', '', 'Needle match', '/work/b', 1, -3, 'cli', 'integration');
             INSERT INTO threads VALUES ('other-archived', '', 'Needle match', '/work/a', 0, -2, 'cli', 'integration');
             INSERT INTO threads VALUES ('other-query', '', 'Needle only', '/work/a', 1, -1, 'cli', 'integration');",
        ).unwrap();
        let transaction = db.transaction().unwrap();
        for index in 0..matching as i64 {
            transaction.execute(
                "INSERT INTO threads VALUES (?1, '', 'Needle match', '/work/a', 1, ?2, 'cli', 'integration')",
                rusqlite::params![format!("match-{index}"), index],
            ).unwrap();
        }
        transaction.commit().unwrap();
    }

    #[test]
    fn list_local_sessions_deduplicates_threads_across_current_and_legacy_dbs() {
        let _codex_home_guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let previous_codex_home = std::env::var_os("CODEX_HOME");
        let codex_home = temp.path().join("codex-home");
        let sqlite_dir = codex_home.join("sqlite");
        std::fs::create_dir_all(&sqlite_dir).unwrap();
        let current_db = sqlite_dir.join("state_5.sqlite");
        let legacy_db = codex_home.join("state_5.sqlite");
        create_minimal_thread_db(&current_db, "t1", "Current Copy", 100);
        create_minimal_thread_db(&legacy_db, "t1", "Legacy Copy", 200);

        unsafe {
            std::env::set_var("CODEX_HOME", &codex_home);
        }
        let result = tauri::async_runtime::block_on(list_local_sessions(None));

        assert_eq!(result.status, "ok");
        assert_eq!(result.payload.sessions.len(), 1);
        assert_eq!(result.payload.total_count, 1);
        assert_eq!(result.payload.sessions[0].id, "t1");
        assert_eq!(result.payload.sessions[0].title, "Legacy Copy");
        assert_eq!(
            result.payload.sessions[0].db_path,
            legacy_db.to_string_lossy()
        );

        rusqlite::Connection::open(&current_db)
            .unwrap()
            .execute("INSERT INTO threads VALUES ('t2', '', 'Newest', 300)", [])
            .unwrap();
        rusqlite::Connection::open(&legacy_db)
            .unwrap()
            .execute("INSERT INTO threads VALUES ('t3', '', 'Oldest', 50)", [])
            .unwrap();

        let first_page = list_local_sessions_blocking(Some(ListLocalSessionsRequest {
            offset: 0,
            limit: 2,
            query: String::new(),
            cwd: None,
            archived: None,
            source_group_key: None,
        }));
        assert_eq!(first_page.payload.sessions.len(), 2);
        assert_eq!(first_page.payload.sessions[0].id, "t2");
        assert_eq!(first_page.payload.sessions[1].id, "t1");
        assert!(first_page.payload.has_more);
        assert_eq!(first_page.payload.total_count, 3);

        let second_page = list_local_sessions_blocking(Some(ListLocalSessionsRequest {
            offset: 2,
            limit: 2,
            query: String::new(),
            cwd: None,
            archived: None,
            source_group_key: None,
        }));
        restore_codex_home(previous_codex_home);

        assert_eq!(second_page.payload.sessions.len(), 1);
        assert_eq!(second_page.payload.sessions[0].id, "t3");
        assert!(!second_page.payload.has_more);
        assert_eq!(second_page.payload.total_count, 3);
    }

    #[test]
    fn list_local_sessions_returns_partial_payload_and_clamps_extreme_pages() {
        let _codex_home_guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let previous_codex_home = std::env::var_os("CODEX_HOME");
        let home = temp.path().join("codex-home");
        let sqlite = home.join("sqlite");
        std::fs::create_dir_all(&sqlite).unwrap();
        create_minimal_thread_db(&sqlite.join("state_5.sqlite"), "valid", "Valid", 10);
        std::fs::write(home.join("state_5.sqlite"), b"not a database").unwrap();
        unsafe {
            std::env::set_var("CODEX_HOME", &home);
        }
        let first =
            tauri::async_runtime::block_on(list_local_sessions(Some(ListLocalSessionsRequest {
                offset: 0,
                limit: 0,
                query: String::new(),
                cwd: None,
                archived: None,
                source_group_key: None,
            })));
        let beyond = list_local_sessions_blocking(Some(ListLocalSessionsRequest {
            offset: usize::MAX,
            limit: usize::MAX,
            query: String::new(),
            cwd: None,
            archived: None,
            source_group_key: None,
        }));
        restore_codex_home(previous_codex_home);
        assert_eq!(first.status, "failed");
        assert_eq!(first.payload.limit, 1);
        assert_eq!(first.payload.total_count, 1);
        assert_eq!(first.payload.sessions[0].id, "valid");
        assert_eq!(beyond.status, "failed");
        assert_eq!(beyond.payload.limit, MAX_LOCAL_SESSIONS_PAGE_SIZE);
        assert_eq!(beyond.payload.total_count, 1);
        assert!(beyond.payload.sessions.is_empty());
        assert!(!beyond.payload.has_more);
    }

    #[test]
    fn list_local_sessions_ignores_relation_only_thread_reference_dbs() {
        let _codex_home_guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let previous_codex_home = std::env::var_os("CODEX_HOME");
        let codex_home = temp.path().join("codex-home");
        let sqlite_dir = codex_home.join("sqlite");
        std::fs::create_dir_all(&sqlite_dir).unwrap();
        let session_db = sqlite_dir.join("state_5.sqlite");
        let relation_db = sqlite_dir.join("codex-related.db");
        create_minimal_thread_db(&session_db, "t1", "Current Thread", 100);
        let relation = rusqlite::Connection::open(&relation_db).unwrap();
        relation
            .execute(
                "CREATE TABLE local_thread_catalog (thread_id TEXT PRIMARY KEY)",
                [],
            )
            .unwrap();
        relation
            .execute("INSERT INTO local_thread_catalog VALUES ('t1')", [])
            .unwrap();
        drop(relation);

        unsafe {
            std::env::set_var("CODEX_HOME", &codex_home);
        }
        let result = list_local_sessions_blocking(None);
        restore_codex_home(previous_codex_home);

        assert_eq!(result.status, "ok");
        assert_eq!(result.payload.sessions.len(), 1);
        assert_eq!(result.payload.sessions[0].id, "t1");
        assert_eq!(result.payload.sessions[0].title, "Current Thread");
    }

    #[test]
    fn list_local_sessions_prefers_codex_sidebar_thread_names() {
        let _codex_home_guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let previous_codex_home = std::env::var_os("CODEX_HOME");
        let codex_home = temp.path().join("codex-home");
        let sqlite_dir = codex_home.join("sqlite");
        std::fs::create_dir_all(&sqlite_dir).unwrap();
        create_minimal_thread_db(&sqlite_dir.join("state_5.sqlite"), "t1", "你好", 100);
        // Codex 重命名追加写到 CODEX_HOME/session_index.jsonl，侧栏显示最后一条（#1976）。
        std::fs::write(
            codex_home.join("session_index.jsonl"),
            concat!(
                r#"{"id":"t1","thread_name":"旧名","updated_at":"2026-01-01T00:00:00Z"}"#,
                "\n",
                r#"{"id":"t1","thread_name":"新名","updated_at":"2026-01-02T00:00:00Z"}"#,
                "\n",
            ),
        )
        .unwrap();

        unsafe {
            std::env::set_var("CODEX_HOME", &codex_home);
        }
        let result = list_local_sessions_blocking(None);
        // 夹具没有 cwd 列，所有会话都归到空路径项目下。
        let project = list_project_sessions_blocking(String::new());
        restore_codex_home(previous_codex_home);

        assert_eq!(result.status, "ok");
        assert_eq!(result.payload.sessions[0].id, "t1");
        assert_eq!(result.payload.sessions[0].title, "新名");
        assert_eq!(project.payload.sessions.len(), 1);
        assert_eq!(project.payload.sessions[0].title, "新名");
    }

    #[test]
    fn delete_local_session_removes_duplicate_threads_from_all_candidate_dbs() {
        let _codex_home_guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let previous_codex_home = std::env::var_os("CODEX_HOME");
        let codex_home = temp.path().join("codex-home");
        let sqlite_dir = codex_home.join("sqlite");
        std::fs::create_dir_all(&sqlite_dir).unwrap();
        let current_db = sqlite_dir.join("state_5.sqlite");
        let legacy_db = codex_home.join("state_5.sqlite");
        create_minimal_thread_db(&current_db, "t1", "Current Copy", 100);
        create_minimal_thread_db(&legacy_db, "t1", "Legacy Copy", 200);
        let independent = sqlite_dir.join("independent-backup.sqlite");
        create_minimal_thread_db(&independent, "t1", "Independent", 300);
        let standalone = codex_home.join("copy.jsonl");
        std::fs::write(&standalone, "{}\n").unwrap();
        rusqlite::Connection::open(&independent).unwrap()
            .execute("UPDATE threads SET rollout_path = ?1", [standalone.to_str().unwrap()]).unwrap();

        unsafe {
            std::env::set_var("CODEX_HOME", &codex_home);
        }
        let listed = list_local_sessions_blocking(None);
        let refused = [None, Some(independent.to_string_lossy().into_owned())].map(|db_path| {
            delete_local_session_blocking(DeleteLocalSessionRequest {
                session_id: "t1".into(),
                title: "Independent".into(),
                db_path,
            })
        });
        let before_explicit = (thread_count(&current_db, "t1"), thread_count(&legacy_db, "t1"));
        let result = delete_local_session_blocking(DeleteLocalSessionRequest {
            session_id: "t1".to_string(),
            title: "Legacy Copy".to_string(),
            db_path: Some(legacy_db.to_string_lossy().to_string()),
        });
        restore_codex_home(previous_codex_home);

        assert_eq!(listed.payload.sessions.len(), 1);
        let selected = &listed.payload.sessions[0];
        assert_eq!(selected.db_path, independent.to_string_lossy());
        assert!(selected.read_only);
        assert_eq!(serde_json::to_value(selected).unwrap()["readOnly"], true);
        for rejected in refused {
            assert_eq!(rejected.status, "failed");
            assert!(rejected.payload.undo_token.is_none());
        }
        assert_eq!(before_explicit, (1, 1));
        assert_eq!(result.status, "ok");
        assert_eq!(thread_count(&current_db, "t1"), 0);
        assert_eq!(thread_count(&legacy_db, "t1"), 0);
        assert_eq!(thread_count(&independent, "t1"), 1);
        assert!(standalone.is_file());
    }

    #[test]
    fn delete_local_session_partial_keeps_the_same_undo_token_after_a_busy_retry() {
        let _codex_home_guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        std::fs::create_dir(home.join("sqlite")).unwrap();
        let first = home.join("state_5.sqlite");
        let second = home.join("sqlite/state_5.sqlite");
        create_minimal_thread_db(&first, "t1", "First", 100);
        create_minimal_thread_db(&second, "t1", "Second", 200);
        rusqlite::Connection::open(&second)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER busy BEFORE DELETE ON threads BEGIN SELECT RAISE(IGNORE); END;",
            )
            .unwrap();
        let locks = home.join("thread-writer-locks");
        std::fs::create_dir(&locks).unwrap();
        std::fs::File::create(locks.join(".coordination.lock")).unwrap();
        let writer = std::fs::File::create(locks.join("t1.lock")).unwrap();

        let previous_codex_home = std::env::var_os("CODEX_HOME");
        unsafe { std::env::set_var("CODEX_HOME", home) };
        let deleted = delete_local_session_blocking(DeleteLocalSessionRequest {
            session_id: "t1".into(),
            title: "First".into(),
            db_path: Some(first.to_string_lossy().into_owned()),
        });
        let rows = || (thread_count(&first, "t1"), thread_count(&second, "t1"));
        let after_delete = rows();
        let token = deleted.payload.undo_token.as_deref().unwrap_or_default();
        writer.try_lock().unwrap();
        let busy = undo_delete_local_sessions_blocking(token);
        let after_busy = rows();
        writer.unlock().unwrap();
        let restored = undo_delete_local_sessions_blocking(token);
        restore_codex_home(previous_codex_home);

        let response = serde_json::to_value(&deleted).unwrap();
        assert_eq!(response["status"], "partial", "{}", deleted.message);
        assert!(!token.is_empty());
        assert_eq!(response["undo_token"], token);
        assert_eq!(after_delete, (0, 1));
        assert_eq!(busy.status, "failed");
        assert_eq!(busy.payload.undo_token.as_deref(), Some(token));
        assert_eq!(after_busy, (0, 1));
        assert_eq!(restored.status, "ok", "{}", restored.message);
        assert_eq!(rows(), (1, 1));
    }

    #[test]
    fn session_retention_batch_delete_reports_each_session_and_one_token_undoes_them_all() {
        let _codex_home_guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let previous_codex_home = std::env::var_os("CODEX_HOME");
        let codex_home = temp.path().join("codex-home");
        let sqlite_dir = codex_home.join("sqlite");
        std::fs::create_dir_all(&sqlite_dir).unwrap();
        let db = sqlite_dir.join("state_5.sqlite");
        create_minimal_thread_db(&db, "keep", "Keep", 300);
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute_batch(
                "INSERT INTO threads VALUES ('b1', '', 'Batch one', 200);\
                 INSERT INTO threads VALUES ('b2', '', 'Batch two', 100);",
            )
            .unwrap();
        drop(connection);

        unsafe {
            std::env::set_var("CODEX_HOME", &codex_home);
        }
        let request = |id: &str| DeleteLocalSessionRequest {
            session_id: id.to_string(),
            title: String::new(),
            db_path: Some(db.to_string_lossy().to_string()),
        };
        let deleted = delete_local_sessions_blocking(DeleteLocalSessionsRequest {
            sessions: vec![request("b1"), request("b2"), request("b1"), request("missing")],
        });
        let after_delete = (thread_count(&db, "b1"), thread_count(&db, "b2"));
        let undone = deleted
            .payload
            .undo_token
            .as_deref()
            .map(undo_delete_local_sessions_blocking);
        restore_codex_home(previous_codex_home);

        // 重复的 ID 只删一次；删不到的单独记失败，不影响其它会话。
        assert_eq!(deleted.status, "ok");
        assert_eq!(deleted.payload.results.len(), 3);
        assert_eq!(deleted.payload.succeeded, 2);
        assert_eq!(deleted.payload.failed, 1);
        assert!(!deleted.payload.results[2].deleted);
        assert_eq!(after_delete, (0, 0));
        assert_eq!(thread_count(&db, "keep"), 1);
        let undone = undone.expect("批量删除应返回撤销 token");
        assert_eq!(undone.status, "ok", "{}", undone.message);
        assert_eq!(thread_count(&db, "b1"), 1);
        assert_eq!(thread_count(&db, "b2"), 1);
    }

    #[test]
    fn list_local_sessions_filters_archived_and_searches_beyond_the_first_page() {
        let _codex_home_guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let previous_codex_home = std::env::var_os("CODEX_HOME");
        let home = temp.path().join("codex-home");
        let sqlite = home.join("sqlite");
        std::fs::create_dir_all(&sqlite).unwrap();
        let db = rusqlite::Connection::open(sqlite.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT, cwd TEXT, archived INTEGER, updated_at_ms INTEGER);\
             INSERT INTO threads VALUES ('new', '', 'Newest', '/work/a', 0, 30);\
             INSERT INTO threads VALUES ('old', '', 'Archived', '/work/a', 1, 20);\
             INSERT INTO threads VALUES ('far', '', 'Needle', '/work/b', 0, 10);",
        )
        .unwrap();
        drop(db);
        unsafe {
            std::env::set_var("CODEX_HOME", &home);
        }
        let request = |query: &str, archived: Option<bool>| ListLocalSessionsRequest {
            offset: 0,
            limit: 1,
            query: query.to_string(),
            cwd: None,
            archived,
            source_group_key: None,
        };
        let active = list_local_sessions_blocking(Some(request("", Some(false))));
        let archived = list_local_sessions_blocking(Some(request("", Some(true))));
        let search = list_local_sessions_blocking(Some(request("  needle ", None)));
        restore_codex_home(previous_codex_home);

        assert_eq!(active.payload.total_count, 2);
        assert!(active.payload.has_more);
        assert_eq!(active.payload.archived, Some(false));
        assert_eq!(active.payload.projects.len(), 2);
        assert_eq!(archived.payload.total_count, 1);
        assert_eq!(archived.payload.sessions[0].id, "old");
        assert_eq!(search.payload.total_count, 1);
        assert_eq!(search.payload.sessions[0].id, "far");
        assert_eq!(search.payload.query, "needle");
    }

    fn create_minimal_thread_db(path: &Path, id: &str, title: &str, updated_at_ms: i64) {
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, title TEXT, updated_at_ms INTEGER)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, '', ?2, ?3)",
            (id, title, updated_at_ms),
        )
        .unwrap();
    }

    fn thread_count(path: &Path, id: &str) -> i64 {
        let db = rusqlite::Connection::open(path).unwrap();
        db.query_row("SELECT COUNT(*) FROM threads WHERE id = ?1", [id], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    }

    fn restore_codex_home(previous: Option<std::ffi::OsString>) {
        unsafe {
            if let Some(value) = previous {
                std::env::set_var("CODEX_HOME", value);
            } else {
                std::env::remove_var("CODEX_HOME");
            }
        }
    }

    #[test]
    fn apply_relay_profile_to_home_with_switch_rules_preserves_custom_provider_id() {
        let temp = tempfile::tempdir().unwrap();
        let profile = RelayProfile {
            relay_mode: codex_plus_core::settings::RelayMode::PureApi,
            protocol: codex_plus_core::settings::RelayProtocol::Responses,
            config_contents: "model_provider = \"ai\"\nmodel = \"gpt-image-2\"\n\n[model_providers.ai]\nname = \"ai\"\nwire_api = \"responses\"\nrequires_openai_auth = true\nbase_url = \"https://ahg.codes\"\n"
                .to_string(),
            auth_contents: "{}\n".to_string(),
            ..RelayProfile::default()
        };

        codex_plus_core::relay_config::apply_relay_profile_to_home_with_switch_rules(
            temp.path(),
            &profile,
            "",
        )
        .unwrap();

        let applied = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
        assert!(applied.contains("model_provider = \"ai\""));
        assert!(applied.contains("[model_providers.ai]"));
        assert!(!applied.contains("[model_providers.custom]"));
    }

    #[test]
    fn archiving_updates_all_managed_copies_and_rolls_back_on_ignored_update() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        std::fs::create_dir(home.join("sqlite")).unwrap();
        let active = home.join("state_5.sqlite");
        let other = home.join("sqlite/state_5.sqlite");
        let independent = home.join("sqlite/independent-backup.sqlite");
        for path in [&active, &other, &independent] {
            rusqlite::Connection::open(path).unwrap().execute_batch(
                "CREATE TABLE threads(id TEXT PRIMARY KEY, archived INTEGER, archived_at INTEGER);
                 INSERT INTO threads VALUES('t1',1,123);"
            ).unwrap();
        }
        let paths = managed_archive_paths(home).unwrap();
        let state = |path: &Path| rusqlite::Connection::open(path).unwrap().query_row(
            "SELECT archived FROM threads WHERE id = 't1'", [], |row| row.get::<_, i64>(0)
        ).unwrap();
        let db = rusqlite::Connection::open(&active).unwrap();
        db.execute_batch("CREATE TRIGGER block BEFORE UPDATE ON threads BEGIN SELECT RAISE(IGNORE); END;").unwrap();
        assert!(archive_one_local_session(&paths, "t1", false).is_err());
        assert_eq!((state(&active), state(&other)), (1, 1));
        db.execute_batch("DROP TRIGGER block").unwrap();
        db.execute_batch(
            "CREATE TRIGGER reset_time AFTER UPDATE OF archived ON threads
             BEGIN UPDATE threads SET archived_at = 123 WHERE id = NEW.id; END;"
        ).unwrap();
        assert!(archive_one_local_session(&paths, "t1", false).is_err());
        assert_eq!((state(&active), state(&other)), (1, 1));
        db.execute_batch("DROP TRIGGER reset_time").unwrap();
        archive_one_local_session(&paths, "t1", false).unwrap();
        assert_eq!((state(&active), state(&other), state(&independent)), (0, 0, 1));
        std::fs::write(home.join("sqlite/codex-dev.db"), "unreadable database").unwrap();
        let paths = managed_archive_paths(home).unwrap();
        assert!(archive_one_local_session(&paths, "t1", true).is_err());
        assert_eq!((state(&active), state(&other), state(&independent)), (0, 0, 1));
    }

    #[test]
    fn archiving_keeps_both_copies_on_a_reader_blocking_the_second_database() {
        let temp = tempfile::tempdir().unwrap();
        let paths = [temp.path().join("state_5.sqlite"), temp.path().join("codex-dev.db")];
        for path in &paths {
            rusqlite::Connection::open(path).unwrap().execute_batch(
                "PRAGMA journal_mode = DELETE;
                 CREATE TABLE threads(id TEXT PRIMARY KEY, archived INTEGER);
                 INSERT INTO threads VALUES ('t1', 0);"
            ).unwrap();
        }
        let reader = rusqlite::Connection::open(&paths[1]).unwrap();
        reader.execute_batch("BEGIN; SELECT * FROM threads;").unwrap();
        let state = || paths.each_ref().map(|path| {
            rusqlite::Connection::open(path).unwrap()
                .query_row("SELECT archived FROM threads WHERE id = 't1'", [], |row| row.get::<_, i64>(0))
                .unwrap()
        });
        assert!(archive_one_local_session(&paths, "t1", true).is_err());
        assert_eq!(state(), [0, 0]);
        reader.execute_batch("ROLLBACK").unwrap();
        archive_one_local_session(&paths, "t1", true).unwrap();
        assert_eq!(state(), [1, 1]);
    }

    #[test]
    fn archiving_writes_archived_at_in_seconds_like_codex() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("state_5.sqlite");
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, archived INTEGER NOT NULL DEFAULT 0, archived_at INTEGER); INSERT INTO threads(id) VALUES('t1');")
            .unwrap();
        drop(connection);
        archive_one_local_session(std::slice::from_ref(&db), "t1", true).unwrap();
        let connection = rusqlite::Connection::open(&db).unwrap();
        let (archived, archived_at): (i64, i64) = connection
            .query_row(
                "SELECT archived, archived_at FROM threads WHERE id='t1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert_eq!(archived, 1);
        assert!(
            (archived_at - now).abs() < 60,
            "archived_at 必须是秒：{archived_at}"
        );
        drop(connection);
        archive_one_local_session(std::slice::from_ref(&db), "t1", false).unwrap();
    }

    #[test]
    fn save_relay_file_in_home_only_allows_known_files() {
        let temp = tempfile::tempdir().unwrap();

        save_relay_file_in_home(temp.path(), "config", "model = \"gpt-5\"\n").unwrap();
        save_relay_file_in_home(temp.path(), "auth", "{}\n").unwrap();

        assert_eq!(
            std::fs::read_to_string(temp.path().join("config.toml")).unwrap(),
            "model = \"gpt-5\"\n"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("auth.json")).unwrap(),
            "{}\n"
        );
        assert!(save_relay_file_in_home(temp.path(), "../bad", "").is_err());
    }

    #[test]
    fn config_save_applies_official_deepseek_responses_compatibility() {
        let profile = RelayProfile {
            id: "custom-deepseek".to_string(),
            base_url: "https://api.deepseek.com/".to_string(),
            upstream_base_url: "https://api.deepseek.com/".to_string(),
            protocol: codex_plus_core::settings::RelayProtocol::Responses,
            ..RelayProfile::default()
        };
        let config = r#"[features]
unified_exec = true
code_mode_only = true

[features.code_mode]
enabled = true
"#;

        let prepared = prepare_relay_file_contents("config", config, &profile).unwrap();

        assert!(prepared.contains("unified_exec = true"));
        assert!(prepared.contains("code_mode_only = false"));
        assert!(prepared.contains("enabled = false"));
    }

    #[test]
    fn config_save_preserves_third_party_responses_and_deepseek_chat_completions() {
        let config = r#"[features]
code_mode_only = true

[features.code_mode]
enabled = true
"#;
        let third_party = RelayProfile {
            base_url: "https://relay.example/v1".to_string(),
            upstream_base_url: "https://relay.example/v1".to_string(),
            protocol: codex_plus_core::settings::RelayProtocol::Responses,
            ..RelayProfile::default()
        };
        let chat_completions = RelayProfile {
            base_url: "https://api.deepseek.com/".to_string(),
            upstream_base_url: "https://api.deepseek.com/".to_string(),
            protocol: codex_plus_core::settings::RelayProtocol::ChatCompletions,
            ..RelayProfile::default()
        };

        assert_eq!(
            prepare_relay_file_contents("config", config, &third_party).unwrap(),
            config
        );
        assert_eq!(
            prepare_relay_file_contents("config", config, &chat_completions).unwrap(),
            config
        );
    }

    #[test]
    /// #1972：用户误把 Codex++ 自己的 exe 选成了「Codex 应用路径」——文件选择器
    /// 只按 exe 扩展名过滤，拦不住。以前无效路径会原样存进 settings.json，而
    /// launcher 拿到显式无效 --app-path 又不回退自动探测，于是启动永久失败，
    /// 只能手改配置文件才能恢复。
    fn normalize_settings_before_save_drops_an_invalid_codex_app_path() {
        let codex_plus_own_exe = if cfg!(windows) {
            r"D:\Codex++\codex-plus-plus.exe"
        } else {
            "/Applications/Codex++/codex-plus-plus"
        };
        let settings = BackendSettings {
            codex_app_path: codex_plus_own_exe.to_string(),
            ..BackendSettings::default()
        };

        let normalized = normalize_settings_before_save(settings);

        // 清空而不是留着：留着就会被当成显式 --app-path 传下去，永久失败
        assert!(
            normalized.codex_app_path.is_empty(),
            "指向 Codex++ 自身的路径不该落库，实际是 {}",
            normalized.codex_app_path
        );
    }

    #[test]
    fn normalize_settings_before_save_clamps_helper_body_limit() {
        let settings = BackendSettings {
            helper_max_request_body_mib: 9999,
            ..BackendSettings::default()
        };
        assert_eq!(
            normalize_settings_before_save(settings).helper_max_request_body_mib,
            512
        );

        let settings = BackendSettings {
            helper_max_request_body_mib: 1,
            ..BackendSettings::default()
        };
        assert_eq!(
            normalize_settings_before_save(settings).helper_max_request_body_mib,
            32
        );
    }

    #[test]
    fn normalize_settings_before_save_keeps_an_empty_codex_app_path_empty() {
        let settings = BackendSettings {
            codex_app_path: "   ".to_string(),
            ..BackendSettings::default()
        };

        assert!(
            normalize_settings_before_save(settings)
                .codex_app_path
                .is_empty()
        );
    }

    #[test]
    fn backfill_request_preserves_identity_unless_explicitly_adopted() {
        let settings = serde_json::to_value(BackendSettings::default()).unwrap();
        let request: BackfillRelayProfileRequest = serde_json::from_value(json!({
            "settings": settings, "profileId": "profile-a"
        }))
        .unwrap();
        assert!(!request.adopt_provider_identity);
        let request: BackfillRelayProfileRequest = serde_json::from_value(json!({
            "settings": settings, "profileId": "profile-a", "adoptProviderIdentity": true
        }))
        .unwrap();
        assert!(request.adopt_provider_identity);
    }

    #[test]
    fn normalize_settings_before_save_preserves_profile_context_until_manual_extract() {
        let settings = BackendSettings {
            relay_common_config_contents: "[mcp_servers.context7]\ncommand = \"npx\"\n".to_string(),
            relay_profiles: vec![RelayProfile {
                use_common_config: false,
                config_contents: "model = \"gpt-5\"\n\n[mcp_servers.context7]\ncommand = \"npx\"\n"
                    .to_string(),
                ..RelayProfile::default()
            }],
            ..BackendSettings::default()
        };

        let normalized = normalize_settings_before_save(settings);

        assert!(
            normalized.relay_profiles[0]
                .config_contents
                .contains("model = \"gpt-5\"")
        );
        assert!(
            normalized.relay_profiles[0]
                .config_contents
                .contains("[mcp_servers.context7]")
        );
        assert!(
            normalized
                .relay_context_config_contents
                .contains("[mcp_servers.context7]")
        );
        assert!(
            !normalized
                .relay_common_config_contents
                .contains("[mcp_servers")
        );
    }

    #[test]
    fn normalize_settings_before_save_ignores_legacy_launch_mode_and_preserves_provider_mode() {
        let settings: BackendSettings = serde_json::from_value(json!({
            "activeRelayId": "api", "launchMode": "relay",
            "relayProfiles": [{ "id": "api", "name": "API", "relayMode": "pureApi" }],
        }))
        .unwrap();
        let normalized = normalize_settings_before_save(settings);
        assert_eq!(
            normalized.relay_profiles[0].relay_mode,
            codex_plus_core::settings::RelayMode::PureApi
        );
        assert!(
            serde_json::to_value(&normalized)
                .unwrap()
                .get("launchMode")
                .is_none()
        );
    }

    #[test]
    fn list_tools_reports_each_tool_with_its_own_provider_state() {
        let _guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let settings_path = temp.path().join("settings.json");
        let previous = codex_plus_core::paths::set_settings_path_for_tests(Some(settings_path));

        let settings = BackendSettings {
            active_relay_id: "supplier-a".to_string(),
            relay_profiles: vec![RelayProfile {
                id: "supplier-a".to_string(),
                name: "供应商 A".to_string(),
                relay_mode: codex_plus_core::settings::RelayMode::PureApi,
                ..RelayProfile::default()
            }],
            active_tool: codex_plus_core::tools::ToolId::Grok,
            tools: [(
                codex_plus_core::tools::ToolId::Grok,
                codex_plus_core::tools::ToolConfig {
                    relay_profiles: vec![RelayProfile {
                        id: "grok-a".to_string(),
                        name: "Grok 供应商".to_string(),
                        ..RelayProfile::default()
                    }],
                    active_relay_id: "grok-a".to_string(),
                    ..codex_plus_core::tools::ToolConfig::default()
                },
            )]
            .into_iter()
            .collect(),
            ..BackendSettings::default()
        };
        SettingsStore::default().save(&settings).unwrap();

        let result = list_tools();
        codex_plus_core::paths::set_settings_path_for_tests(previous);

        assert_eq!(result.status, "ok");
        assert_eq!(result.payload.active_tool, "grok");

        let codex = result
            .payload
            .tools
            .iter()
            .find(|tool| tool.id == "codex")
            .expect("codex 必须在工具列表里");
        assert!(codex.switchable);
        assert!(!codex.active);
        assert_eq!(codex.active_relay_name.as_deref(), Some("供应商 A"));
        assert_eq!(codex.relay_count, 1);

        // 两个工具各读各的分片，互不串 —— 这是分区的核心契约。
        let grok = result
            .payload
            .tools
            .iter()
            .find(|tool| tool.id == "grok")
            .expect("grok 必须在工具列表里");
        assert!(grok.switchable);
        assert!(grok.active);
        assert_eq!(grok.active_relay_name.as_deref(), Some("Grok 供应商"));
        assert_eq!(grok.relay_count, 1);
        assert!(grok.home_dir.ends_with(".grok"));

        // Claude Code 已注册展示，可进入本地化管理页。
        let claude = result
            .payload
            .tools
            .iter()
            .find(|tool| tool.id == "claude")
            .expect("claude 必须在工具列表里");
        assert!(claude.switchable);
        assert!(!claude.active);
        assert!(claude.home_dir.ends_with(".claude"));
    }

    #[test]
    fn normalize_settings_before_save_preserves_official_profile_auth() {
        let settings = BackendSettings {
            relay_profiles: vec![RelayProfile {
                relay_mode: codex_plus_core::settings::RelayMode::Official,
                official_mix_api_key: false,
                auth_contents: r#"{"auth_mode":"chatgpt","tokens":{"access_token":"edited"}}"#
                    .to_string(),
                config_contents: "model_provider = \"custom\"\n".to_string(),
                ..RelayProfile::default()
            }],
            ..BackendSettings::default()
        };

        let normalized = normalize_settings_before_save(settings);

        let auth_json: serde_json::Value =
            serde_json::from_str(&normalized.relay_profiles[0].auth_contents).unwrap();
        assert_eq!(
            auth_json,
            serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": "edited"
                }
            })
        );
        assert!(normalized.relay_profiles[0].config_contents.is_empty());
    }

    #[test]
    fn normalizing_common_config_keeps_literal_examples_in_both_documents() {
        let common = r#"developer_instructions = """
[mcp_servers.sample]
command = "demo"
"""
[mcp_servers.sample]
command = "real"
[features]
goals = true
"#;
        let profile_config = r#"model = "example"
instructions = '''
[features]
goals = false
[mcp_servers.sample]
command = "keep"
'''
[features]
custom = true
"#;
        let normalized = normalize_settings_before_save(BackendSettings {
            relay_common_config_contents: common.into(),
            relay_profiles: vec![RelayProfile {
                use_common_config: true,
                config_contents: profile_config.into(),
                ..RelayProfile::default()
            }],
            ..BackendSettings::default()
        });
        let joined = relay_combined_common_config(&normalized).parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(joined["features"]["goals"].as_bool(), Some(true));
        assert_eq!(joined["mcp_servers"]["sample"]["command"].as_str(), Some("real"));
        assert!(joined["developer_instructions"].as_str().unwrap().contains("demo"));
        let profile = normalized.relay_profiles[0].config_contents.parse::<toml_edit::DocumentMut>().unwrap();
        assert!(profile["instructions"].as_str().unwrap().contains("keep"));
        assert_eq!(profile["features"]["custom"].as_bool(), Some(true));
    }

    #[test]
    fn normalize_settings_before_save_strips_common_from_enabled_profile() {
        let settings = BackendSettings {
            relay_common_config_contents: r#"model_reasoning_effort = "high"

[features]
goals = true

[plugins."superpowers@openai-curated"]
enabled = true
"#
            .to_string(),
            relay_profiles: vec![RelayProfile {
                use_common_config: true,
                config_contents: r#"model = "gpt-5"
model_reasoning_effort = "high"

[features]
goals = true
model_reasoning_effort = "high"

[plugins."superpowers@openai-curated"]
enabled = true
"#
                .to_string(),
                ..RelayProfile::default()
            }],
            ..BackendSettings::default()
        };

        let normalized = normalize_settings_before_save(settings);
        let config = &normalized.relay_profiles[0].config_contents;

        assert!(config.contains("model = \"gpt-5\""));
        assert!(!config.contains("model_reasoning_effort"));
        // `goals` is an explicit per-profile override and must survive
        // normalization even when it matches the common configuration.
        assert!(config.contains("[features]"));
        assert!(config.contains("goals = true"));
        assert!(!config.contains("[plugins.\"superpowers@openai-curated\"]"));
    }

    #[test]
    fn normalize_settings_before_save_preserves_explicit_false_goals_override() {
        let settings = BackendSettings {
            relay_common_config_contents: "[features]\ngoals = true\nfast_mode = true\n"
                .to_string(),
            relay_profiles: vec![RelayProfile {
                use_common_config: true,
                config_contents: "model = \"gpt-5\"\n[features]\ngoals = false\n".to_string(),
                ..RelayProfile::default()
            }],
            ..BackendSettings::default()
        };

        let normalized = normalize_settings_before_save(settings);
        let config = &normalized.relay_profiles[0].config_contents;
        assert!(config.contains("goals = false"));
        assert!(!config.contains("fast_mode = true"));
    }

    #[test]
    fn normalize_settings_before_save_repairs_invalid_profile_common_duplication() {
        let settings = BackendSettings {
            relay_common_config_contents: r#"model_reasoning_effort = "high"

[marketplaces.openai-bundled]
last_updated = "2026-05-25T11:52:46Z"
"#
            .to_string(),
            relay_profiles: vec![RelayProfile {
                use_common_config: true,
                config_contents: r#"model = "gpt-5"
model_reasoning_effort = "high"

[marketplaces.openai-bundled]
last_updated = "2026-05-25T11:52:46Z"

[marketplaces.openai-bundled]
last_updated = "2026-05-25T11:52:46Z"
"#
                .to_string(),
                ..RelayProfile::default()
            }],
            ..BackendSettings::default()
        };

        let normalized = normalize_settings_before_save(settings);
        let config = &normalized.relay_profiles[0].config_contents;

        assert!(config.contains("model = \"gpt-5\""));
        assert!(!config.contains("model_reasoning_effort"));
        assert!(!config.contains("[marketplaces.openai-bundled]"));
    }

    #[test]
    fn normalize_settings_before_save_removes_model_catalog_from_common_config() {
        let settings = BackendSettings {
            relay_common_config_contents: r#"model_catalog_json = "C:\\Users\\Administrator\\.codex\\model-catalogs\\relay-a.json"
model_catalog_json = 'C:\Users\Administrator\.codex\model-catalogs\relay-b.json'
model_reasoning_effort = "high"
"#
            .to_string(),
            ..BackendSettings::default()
        };

        let normalized = normalize_settings_before_save(settings);

        assert!(
            !normalized
                .relay_common_config_contents
                .contains("model_catalog_json")
        );
        assert!(
            normalized
                .relay_common_config_contents
                .contains("model_reasoning_effort = \"high\"")
        );
    }

    #[test]
    fn context_entry_commands_update_settings_payload() {
        let settings = BackendSettings::default();
        let upsert = upsert_context_entry_blocking(ContextEntryRequest {
            settings: settings.clone(),
            kind: "mcp".to_string(),
            id: "context7".to_string(),
            toml_body: "command = \"npx\"\n".to_string(),
        });

        assert_eq!(upsert.status, "ok");
        assert!(
            upsert
                .payload
                .settings
                .relay_context_config_contents
                .contains("[mcp_servers.context7]")
        );

        let listed = list_context_entries(ContextSettingsRequest {
            settings: upsert.payload.settings.clone(),
        });
        assert_eq!(listed.payload.entries.mcp_servers[0].id, "context7");

        let deleted = delete_context_entry(ContextDeleteRequest {
            settings: upsert.payload.settings,
            kind: "mcp".to_string(),
            id: "context7".to_string(),
        });
        assert_eq!(deleted.status, "ok");
        assert!(
            !deleted
                .payload
                .settings
                .relay_context_config_contents
                .contains("[mcp_servers.context7]")
        );
    }

    #[test]
    fn ads_payload_keeps_version_and_ad_items() {
        let payload = ads_payload(json!({
            "version": 1,
            "ads": [{"id": "ad-1", "type": "normal", "title": "Ad"}],
            "topAd": {"id": "banner-1", "type": "sponsor", "title": "Banner 1"},
            "topAds": [
                {"id": "banner-1", "type": "sponsor", "title": "Banner 1"},
                {"id": "banner-2", "type": "sponsor", "title": "Banner 2"}
            ]
        }));

        assert_eq!(payload.version, 1);
        assert_eq!(payload.ads.len(), 1);
        assert_eq!(payload.ads[0]["id"], json!("ad-1"));
        assert_eq!(payload.top_ad.as_ref().unwrap()["id"], json!("banner-1"));
        assert_eq!(payload.top_ads.len(), 2);
        assert_eq!(payload.top_ads[1]["id"], json!("banner-2"));
    }

    #[test]
    fn open_external_url_rejects_non_http_urls() {
        let result = open_external_url("file:///C:/Windows/win.ini".to_string());

        assert_eq!(result.status, "failed");
        assert!(result.message.contains("只允许打开 http 或 https 链接"));
    }

    #[test]
    fn multi_instance_restart_preflight_needs_a_present_supported_profile() {
        use codex_plus_core::settings::{RelayModelRoute, RelayProtocol};
        let profile = RelayProfile {
            id: "demo".into(),
            relay_mode: RelayMode::PureApi,
            protocol: RelayProtocol::Responses,
            api_key: "fixture".into(),
            ..RelayProfile::default()
        };
        let saved = BackendSettings {
            relay_profiles: vec![profile],
            ..Default::default()
        };
        let mut edited = saved.clone();
        edited.relay_profiles[0].api_key.clear();
        for protocol in [RelayProtocol::Responses, RelayProtocol::ChatCompletions] {
            edited.relay_profiles[0].protocol = protocol;
            let ready = multi_instance_launch_profile(&edited, &saved, "demo").unwrap();
            assert_eq!(ready.api_key, "fixture");
        }
        for protocol in [RelayProtocol::Gemini, RelayProtocol::AnthropicMessages] {
            edited.relay_profiles[0].protocol = protocol;
            assert!(multi_instance_launch_profile(&edited, &saved, "demo").is_err());
        }
        edited.relay_profiles[0].protocol = RelayProtocol::Responses;
        edited.relay_profiles[0].relay_mode = RelayMode::Aggregate;
        assert!(multi_instance_launch_profile(&edited, &saved, "demo").is_err());
        edited.relay_profiles[0].relay_mode = RelayMode::PureApi;
        for (model, target) in [("model", "other"), ("model", ""), ("", "other"), (" ", " ")] {
            edited.relay_profiles[0].model_routes = vec![RelayModelRoute {
                model: model.into(),
                target_relay_id: target.into(),
                target_model: String::new(),
            }];
            assert_eq!(
                multi_instance_launch_profile(&edited, &saved, "demo").is_ok(),
                model.trim().is_empty() && target.trim().is_empty(),
            );
        }
        edited.relay_profiles.clear();
        assert!(multi_instance_launch_profile(&edited, &saved, "demo").is_err());
    }

    #[test]
    fn multi_instance_slug_is_safe_and_bounded() {
        assert_eq!(multi_instance_slug("official"), "official");
        assert!(multi_instance_slug("Deep/Seek .. profile").starts_with("Deep-Seek-profile-"));
        assert!(multi_instance_slug("///").starts_with("instance-"));
        assert!(multi_instance_slug(&"x".repeat(200)).len() <= 64);
        assert_ne!(multi_instance_slug("x-y"), multi_instance_slug("x/y"));
        assert_ne!(multi_instance_slug("ABC"), multi_instance_slug("abc"));
    }

    #[test]
    fn multi_instance_port_selection_finds_distinct_loopback_ports() {
        let first = select_multi_instance_port(0, "official");
        let second = select_multi_instance_port(first.saturating_add(1), "deepseek");
        assert!(first > 0);
        assert!(second > 0);
        assert_ne!(first, second);
    }

    const MAIN_CHATGPT_AUTH: &str = "{\n  \"auth_mode\": \"chatgpt\",\n  \"tokens\": {\n    \"id_token\": \"main-id\",\n    \"access_token\": \"main-access\",\n    \"refresh_token\": \"main-refresh\",\n    \"account_id\": \"acct-main\"\n  },\n  \"last_refresh\": \"2026-10-01T00:00:00Z\"\n}\n";

    #[test]
    fn multi_instance_pure_api_does_not_inherit_main_chatgpt_login() {
        // issue #2794：主实例官方登录，用纯 API 供应商多开，实例只能用供应商 Key。
        let temp = tempfile::tempdir().unwrap();
        let main_home = temp.path().join("main-codex");
        let instance_home = temp.path().join("instance/codex-home");
        std::fs::create_dir_all(&main_home).unwrap();
        std::fs::create_dir_all(&instance_home).unwrap();
        std::fs::write(main_home.join("auth.json"), MAIN_CHATGPT_AUTH).unwrap();
        std::fs::write(main_home.join("config.toml"), "model = \"gpt-5.5\"\n").unwrap();
        // 旧版本留在实例里的官方登录态也要被换掉。
        std::fs::write(instance_home.join("auth.json"), MAIN_CHATGPT_AUTH).unwrap();
        // 从官方 profile 改成纯 API 时，快照会留着 ChatGPT tokens；会话身份选的是 openai。
        let mut snapshot: Value = serde_json::from_str(MAIN_CHATGPT_AUTH).unwrap();
        snapshot["OPENAI_API_KEY"] = json!("sk-relay");
        let profile = RelayProfile {
            id: "relay".into(),
            name: "中转".into(),
            relay_mode: RelayMode::PureApi,
            protocol: codex_plus_core::settings::RelayProtocol::Responses,
            config_contents: "model_provider = \"openai\"\nmodel = \"gpt-5.5\"\nopenai_base_url = \"http://127.0.0.1:57321/v1\"\n\n[model_providers.custom]\nname = \"中转\"\nwire_api = \"responses\"\nrequires_openai_auth = true\nbase_url = \"https://relay.example.com/v1\"\nexperimental_bearer_token = \"sk-relay\"\n".into(),
            auth_contents: serde_json::to_string_pretty(&snapshot).unwrap(),
            api_key: "sk-relay".into(),
            ..RelayProfile::default()
        };

        let written =
            write_multi_instance_codex_home(&instance_home, &main_home, &profile, "", 61234, false)
                .unwrap();

        let auth: Value =
            serde_json::from_str(&std::fs::read_to_string(instance_home.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth, json!({ "OPENAI_API_KEY": "sk-relay" }));
        let config = std::fs::read_to_string(instance_home.join("config.toml")).unwrap();
        let doc = config.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(doc["model_provider"].as_str(), Some("custom"), "{config}");
        assert!(doc.get("openai_base_url").is_none(), "{config}");
        let provider = &doc["model_providers"]["custom"];
        assert_eq!(provider["base_url"].as_str(), Some("https://relay.example.com/v1"));
        assert_eq!(provider["experimental_bearer_token"].as_str(), Some("sk-relay"));
        assert_ne!(provider.get("requires_openai_auth").and_then(|v| v.as_bool()), Some(true));
        assert!(!written.auth_contents.contains("tokens"));
        // 主实例的登录态原样保留。
        assert_eq!(
            std::fs::read_to_string(main_home.join("auth.json")).unwrap(),
            MAIN_CHATGPT_AUTH
        );
    }

    #[test]
    fn multi_instance_gateway_uses_the_manager_catalog() {
        let temp = tempfile::tempdir().unwrap();
        let main_home = temp.path().join("main-codex");
        let instance_home = temp.path().join("instance/codex-home");
        let catalog = main_home.join("model-catalogs/codex-plus-gateway.json");
        std::fs::create_dir_all(catalog.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&instance_home).unwrap();
        std::fs::write(&catalog, r#"{"models":[{"slug":"old"}]}"#).unwrap();
        std::fs::write(main_home.join("config.toml"),
            "model_catalog_json = 'model-catalogs/codex-plus-gateway.json'\n").unwrap();
        let profile = RelayProfile {
            id: codex_plus_core::gateway::apply::CODEX_GATEWAY_RELAY_ID.into(),
            name: "gateway".into(),
            relay_mode: RelayMode::PureApi,
            protocol: codex_plus_core::settings::RelayProtocol::Responses,
            model: "old".into(),
            model_list: "old\nother".into(),
            config_contents: "model_provider = 'custom'\nmodel = 'old'\n[model_providers.custom]\nname = 'gateway'\nwire_api = 'responses'\nbase_url = 'http://127.0.0.1:61234/gw/codex/v1'\n".into(),
            auth_contents: r#"{"OPENAI_API_KEY":"test"}"#.into(),
            api_key: "test".into(),
            ..RelayProfile::default()
        };

        write_multi_instance_codex_home(&instance_home, &main_home, &profile, "", 61235, false).unwrap();
        assert_eq!(codex_plus_core::model_catalog::gateway_catalog_path(&instance_home), Some(catalog.clone()));
        std::fs::write(&catalog, r#"{"models":[{"slug":"new"}]}"#).unwrap();
        let shared = codex_plus_core::model_catalog::gateway_catalog_path(&instance_home).unwrap();
        assert!(std::fs::read_to_string(shared).unwrap().contains(r#""new""#));
    }

    #[test]
    fn multi_instance_official_relogin_overrides_profile_snapshots_and_old_references() {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        let home = temp.path().join("instance/codex-home");
        std::fs::create_dir_all(&main).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(main.join("auth.json"), MAIN_CHATGPT_AUTH).unwrap();
        let mut profile = RelayProfile {
            id: "official".into(),
            relay_mode: RelayMode::Official,
            auth_contents: MAIN_CHATGPT_AUTH.into(),
            ..Default::default()
        };
        let apply = |profile: &RelayProfile| {
            write_multi_instance_codex_home(&home, &main, profile, "", 61235, false)
        };
        let read_account = || {
            let contents = std::fs::read_to_string(home.join("auth.json")).unwrap_or_default();
            codex_plus_core::official_login::chatgpt_account_id_from_auth_contents(&contents)
        };
        let written = apply(&profile).unwrap();
        assert_eq!(read_account(), "acct-main");
        assert!(written.auth_contents.is_empty());
        let independent = MAIN_CHATGPT_AUTH.replace("main", "independent");
        std::fs::write(home.join("auth.json"), &independent).unwrap();
        for reference in ["", "removed-reference"] {
            profile.official_account_ref = reference.into();
            let written = apply(&profile).unwrap();
            assert_eq!(read_account(), "acct-independent");
            assert!(written.official_account_ref.is_empty());
            assert!(written.auth_contents.is_empty());
        }
        let mut mixed = profile.clone();
        mixed.official_mix_api_key = true;
        mixed.api_key = "fixture-only".to_owned();
        mixed.base_url = "https://relay.example.invalid/v1".to_owned();
        mixed.upstream_base_url = mixed.base_url.clone();
        check_multi_instance_profile(&home, &main, &mixed, "").unwrap();
        let worker = apply(&mixed).unwrap();
        assert_eq!(read_account(), "acct-independent");
        assert!(worker.auth_contents.is_empty());
        assert!(worker.official_account_ref.is_empty());
        assert_eq!(worker.api_key, mixed.api_key);
        std::fs::write(home.join("auth.json"), b"{}").unwrap();
        apply(&profile).unwrap();
        assert!(read_account().is_empty());
        std::fs::remove_file(home.join("auth.json")).ok();
        std::fs::write(home.parent().unwrap().join("instance.json"), b"{}").unwrap();
        apply(&profile).unwrap();
        assert!(read_account().is_empty());
        std::fs::write(home.join("auth.json"), b"{").unwrap();
        assert!(apply(&profile).is_err());
        assert_eq!(std::fs::read(home.join("auth.json")).unwrap(), b"{");
    }

    #[test]
    fn multi_instance_official_profile_still_copies_main_login() {
        let temp = tempfile::tempdir().unwrap();
        let main_home = temp.path().join("main-codex");
        let instance_home = temp.path().join("instance/codex-home");
        std::fs::create_dir_all(&main_home).unwrap();
        std::fs::create_dir_all(&instance_home).unwrap();
        std::fs::write(main_home.join("auth.json"), MAIN_CHATGPT_AUTH).unwrap();
        let profile = RelayProfile {
            id: "official".into(),
            relay_mode: RelayMode::Official,
            ..RelayProfile::default()
        };

        write_multi_instance_codex_home(&instance_home, &main_home, &profile, "", 61235, false)
            .unwrap();

        let auth: Value =
            serde_json::from_str(&std::fs::read_to_string(instance_home.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["tokens"]["account_id"], json!("acct-main"));
    }

    #[test]
    fn multi_instance_windows_sandbox_follows_main_not_profile_snapshot() {
        // issue #3144：profile 快照里存着回填时的 `[windows] sandbox = "elevated"`，
        // 主实例现在是 unelevated；多开实例要跟主实例走，主实例自己不被改动。
        let temp = tempfile::tempdir().unwrap();
        let main_home = temp.path().join("main-codex");
        let instance_home = temp.path().join("instance/codex-home");
        std::fs::create_dir_all(&main_home).unwrap();
        std::fs::create_dir_all(&instance_home).unwrap();
        let main_config = "model = \"gpt-5.5\"\n\n[windows]\nsandbox = \"unelevated\"\n";
        std::fs::write(main_home.join("config.toml"), main_config).unwrap();
        let profile = RelayProfile {
            id: "relay".into(),
            name: "中转".into(),
            relay_mode: RelayMode::PureApi,
            protocol: codex_plus_core::settings::RelayProtocol::Responses,
            config_contents: "model_provider = \"custom\"\nmodel = \"gpt-5.5\"\n\n[model_providers.custom]\nname = \"中转\"\nwire_api = \"responses\"\nbase_url = \"https://relay.example.com/v1\"\n\n[windows]\nsandbox = \"elevated\"\n".into(),
            api_key: "sk-relay".into(),
            ..RelayProfile::default()
        };

        for _ in 0..2 {
            write_multi_instance_codex_home(&instance_home, &main_home, &profile, "", 61235, false)
                .unwrap();
            let config = std::fs::read_to_string(instance_home.join("config.toml")).unwrap();
            let doc = config.parse::<toml_edit::DocumentMut>().unwrap();
            assert_eq!(doc["windows"]["sandbox"].as_str(), Some("unelevated"), "{config}");
        }
        assert_eq!(
            std::fs::read_to_string(main_home.join("config.toml")).unwrap(),
            main_config
        );
    }

    #[test]
    fn multi_instance_user_data_is_scoped_to_explicit_manager_state() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("manager a");
        let second = temp.path().join("manager b");
        assert_eq!(
            multi_instance_user_data_dir_with_root("same-name", None, Some(first.clone())),
            first.join("codex-multi/same-name/user-data")
        );
        assert_eq!(
            multi_instance_user_data_dir_with_root("same-name", None, Some(second.clone())),
            second.join("codex-multi/same-name/user-data")
        );
        assert_ne!(
            multi_instance_user_data_dir_with_root("same-name", None, Some(first.clone())),
            multi_instance_user_data_dir_with_root("same-name", None, Some(second.clone()))
        );
        assert_ne!(
            multi_instance_user_data_dir_with_root("first", None, Some(first.clone())),
            multi_instance_user_data_dir_with_root("second", None, Some(first.clone()))
        );
        assert!(!first.exists());
        assert!(!second.exists());
    }

    #[test]
    fn multi_instance_user_data_without_state_keeps_legacy_layout() {
        let expected = legacy_multi_instance_user_data_dir("fixture");
        assert_eq!(
            multi_instance_user_data_dir_with_root("fixture", None, None),
            expected
        );
        assert_eq!(
            multi_instance_user_data_dir_with_root("fixture", None, Some(PathBuf::new())),
            expected
        );
    }

    #[test]
    fn multi_instance_manifest_roundtrips_runtime_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let instance = CodexMultiInstance {
            instance_id: "zhipu".to_string(),
            generation: 99,
            window_id: None,
            identity: None,
            profile_id: "profile-zhipu".to_string(),
            profile_name: "Zhipu GLM".to_string(),
            pid: Some(1234),
            worker_birth_id: Some(123456789),
            debug_port: 9456,
            helper_port: 9457,
            status: "starting".to_string(),
            running: true,
            started_at_ms: 99,
            is_main: false,
            app_path: Some("/Applications/Codex.app".to_string()),
            codex_home: Some("/tmp/codex-home".to_string()),
            sqlite_home: Some("/tmp/sqlite-home".to_string()),
            user_data_dir: Some("/tmp/user-data".to_string()),
            chatgpt_compat_enabled: false,
            launch_result: None,
        };
        save_multi_instance_manifest(temp.path(), &instance).unwrap();
        assert_eq!(
            load_multi_instance_manifest(temp.path())
                .unwrap()
                .profile_name,
            "Zhipu GLM"
        );
        assert_eq!(
            load_multi_instance_manifest(temp.path())
                .unwrap()
                .debug_port,
            9456
        );
    }

    #[test]
    fn multi_instance_receipt_requires_same_generation_paths_and_ports() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("user data");
        let app = temp.path().join("Codex.app");
        std::fs::create_dir(&data).unwrap();
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::write(app.join("Contents/MacOS/Codex"), "fixture").unwrap();
        // build_codex_executable 在 Windows 目标使用另一入口，测试仍只读临时目录。
        std::fs::write(app.join("Codex.exe"), "fixture").unwrap();
        let executable = codex_plus_core::app_paths::build_codex_executable(&app);
        let identity = codex_plus_core::multi_worker::CodexInstanceIdentity {
            instance_id: "fixture".into(),
            generation: 7,
            debug_port: 19401,
            helper_port: 19402,
            user_data_dir: data.canonicalize().unwrap(),
            browser_id: "browser-A".into(),
            process_id: 123,
            process_birth_id: 456,
            executable: executable.canonicalize().unwrap(),
        };
        let instance = CodexMultiInstance {
            instance_id: "fixture".into(),
            generation: 7,
            window_id: None,
            identity: None,
            profile_id: "p".into(),
            profile_name: "Fixture".into(),
            pid: None,
            worker_birth_id: None,
            debug_port: 19400,
            helper_port: 19402,
            status: "starting".into(),
            running: false,
            started_at_ms: 7,
            is_main: false,
            app_path: Some(app.to_string_lossy().into_owned()),
            codex_home: None,
            sqlite_home: None,
            user_data_dir: Some(data.to_string_lossy().into_owned()),
            chatgpt_compat_enabled: false,
            launch_result: None,
        };
        save_multi_instance_manifest(temp.path(), &instance).unwrap();
        let mut result = CodexMultiLaunchResult {
            instance_id: "fixture".into(),
            generation: 6,
            helper_port: Some(19402),
            identity: Some(identity.clone()),
            status: "ready".into(),
            message: "fixture".into(),
            finished_at_ms: 8,
            debug_port: Some(19401),
            pid: Some(123),
        };
        let result_path = temp.path().join(MULTI_LAUNCH_RESULT_FILE);
        write_multi_launch_result(&result_path, &result).unwrap();
        let old = load_multi_instance_manifest_with_absence(temp.path(), |_| Ok(false)).unwrap();
        assert!(old.identity.is_none());
        assert_eq!(old.debug_port, 19400);
        result.generation = 7;
        write_multi_launch_result(&result_path, &result).unwrap();
        let current = load_multi_instance_manifest_with_absence(temp.path(), |_| Ok(false)).unwrap();
        assert_eq!(current.debug_port, 19401);
        assert_eq!(current.identity, Some(identity.clone()));
        assert!(multi_manifest_identity_matches(&current, &identity));
        let mut wrong = identity.clone();
        wrong.instance_id = "neighbor".into();
        assert!(!multi_manifest_identity_matches(&current, &wrong));
        wrong = identity.clone();
        wrong.generation += 1;
        assert!(!multi_manifest_identity_matches(&current, &wrong));
        wrong = identity.clone();
        wrong.helper_port += 1;
        assert!(!multi_manifest_identity_matches(&current, &wrong));
        wrong = identity;
        wrong.user_data_dir = temp.path().canonicalize().unwrap();
        assert!(!multi_manifest_identity_matches(&current, &wrong));
        assert!(!multi_instance_is_running(&instance));
    }

    #[cfg(unix)]
    #[test]
    fn multi_instance_worker_stop_does_not_kill_a_pid_with_lookalike_arguments() {
        use std::os::unix::process::CommandExt;
        let temp = tempfile::tempdir().unwrap();
        let options = temp.path().join("worker-options.json");
        std::fs::write(&options, "{}").unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg0(format!(
                "CodexPlusPlus --codex-plus-multi-worker {}",
                options.display()
            ))
            .arg("30")
            .spawn()
            .unwrap();
        let result = terminate_multi_worker(child.id(), &options, None);
        let remained_alive = child.try_wait().unwrap().is_none();
        // 只清理本测试持有 Child 的合成进程，不借用真实应用的 PID。
        let _ = child.kill();
        let _ = child.wait();
        result.unwrap();
        assert!(remained_alive);
    }

    fn stopped_multi_instance_fixture(root: &Path) -> CodexMultiInstance {
        let data = root.join("user-data");
        let app = root.join("Codex.app");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::write(app.join("Contents/MacOS/Codex"), "fixture").unwrap();
        std::fs::write(app.join("Codex.exe"), "fixture").unwrap();
        let identity = codex_plus_core::multi_worker::CodexInstanceIdentity {
            instance_id: "fixture-stopped".into(),
            generation: 7,
            debug_port: 19401,
            helper_port: 19402,
            user_data_dir: data.canonicalize().unwrap(),
            browser_id: "browser-stopped".into(),
            process_id: 123,
            process_birth_id: 456,
            executable: codex_plus_core::app_paths::build_codex_executable(&app)
                .canonicalize()
                .unwrap(),
        };
        let result = CodexMultiLaunchResult {
            instance_id: identity.instance_id.clone(),
            generation: identity.generation,
            helper_port: Some(identity.helper_port),
            identity: Some(identity.clone()),
            status: "stopped".into(),
            message: "fixture stopped".into(),
            finished_at_ms: 8,
            debug_port: Some(identity.debug_port),
            pid: Some(identity.process_id),
        };
        let instance = CodexMultiInstance {
            instance_id: identity.instance_id.clone(),
            generation: identity.generation,
            window_id: None,
            identity: Some(identity),
            profile_id: "fixture".into(),
            profile_name: "Fixture".into(),
            pid: Some(124),
            worker_birth_id: Some(457),
            debug_port: 19401,
            helper_port: 19402,
            status: "starting".into(),
            running: true,
            started_at_ms: 7,
            is_main: false,
            app_path: Some(app.to_string_lossy().into_owned()),
            codex_home: None,
            sqlite_home: None,
            user_data_dir: Some(data.to_string_lossy().into_owned()),
            chatgpt_compat_enabled: false,
            launch_result: Some(result.clone()),
        };
        save_multi_instance_manifest(root, &instance).unwrap();
        write_multi_launch_result(&root.join(MULTI_LAUNCH_RESULT_FILE), &result).unwrap();
        instance
    }

    #[test]
    fn stopped_receipt_reconciliation_persists_and_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let original = stopped_multi_instance_fixture(temp.path());
        let probes = std::cell::Cell::new(0);
        let current = load_multi_instance_manifest_with_absence(temp.path(), |instance| {
            assert_eq!(instance.pid, original.pid);
            probes.set(probes.get() + 1);
            Ok(true)
        })
        .unwrap();
        assert_eq!(probes.get(), 2);
        assert_eq!(current.status, "stopped");
        assert!(!current.running);
        assert_eq!(current.pid, None);
        assert_eq!(current.worker_birth_id, None);
        assert_eq!(current.identity, original.identity);
        assert_eq!(
            current.launch_result.as_ref().unwrap().message,
            "fixture stopped"
        );
        let persisted: CodexMultiInstance = serde_json::from_slice(
            &std::fs::read(multi_instance_manifest_path(temp.path())).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted.status, "stopped");
        assert_eq!(persisted.pid, None);
        let again = load_multi_instance_manifest_with_absence(temp.path(), |_| {
            panic!("already synchronized")
        })
        .unwrap();
        assert_eq!(again.status, "stopped");
        assert_eq!(multi_instance_snapshot_status(&again, false), "stopped");
    }

    fn ready_multi_instance_fixture(root: &Path) -> CodexMultiInstance {
        let mut instance = stopped_multi_instance_fixture(root);
        instance.launch_result.as_mut().unwrap().status = "ready".into();
        save_multi_instance_manifest(root, &instance).unwrap();
        write_multi_launch_result(
            &root.join(MULTI_LAUNCH_RESULT_FILE),
            instance.launch_result.as_ref().unwrap(),
        )
        .unwrap();
        instance
    }

    #[test]
    fn multi_instance_verified_port_shift_is_used_until_cleanup() {
        for (debug, helper, interrupted) in [(9501, 19402, false), (19401, 9502, false), (9501, 9502, true)] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let ready = ready_multi_instance_fixture(root);
            let receipt = ready.launch_result.as_ref().unwrap();
            let starting = CodexMultiInstance {
                debug_port: debug,
                helper_port: helper,
                identity: None,
                launch_result: None,
                ..ready.clone()
            };
            save_multi_instance_manifest(root, &starting).unwrap();
            std::fs::remove_file(root.join(MULTI_LAUNCH_RESULT_FILE)).unwrap();
            let worker = CodexMultiInstance {
                identity: ready.identity.clone(),
                ..starting.clone()
            };
            for mismatch in ["generation", "worker", "data", "identity"] {
                let mut stale = worker.clone();
                match mismatch {
                    "generation" => stale.generation += 1,
                    "worker" => stale.worker_birth_id = Some(99),
                    "data" => stale.user_data_dir = None,
                    _ => stale.identity = None,
                }
                assert!(write_multi_instance_result(root, &stale, receipt).is_err());
                assert!(!root.join(MULTI_LAUNCH_RESULT_FILE).exists());
            }
            write_multi_instance_result(root, &worker, receipt).unwrap();
            let saved = read_multi_instance_manifest(root).unwrap().unwrap();
            assert_eq!(saved.debug_port, ready.debug_port);
            assert_eq!(saved.helper_port, ready.helper_port);
            assert_eq!(saved.identity, ready.identity);
            if interrupted {
                save_multi_instance_manifest(root, &starting).unwrap();
            }
            let failed = finish_multi_instance_cleanup(root, &worker, Ok(()), |instance| {
                assert_eq!(instance.debug_port, ready.debug_port);
                assert_eq!(instance.helper_port, ready.helper_port);
                Ok(false)
            }).unwrap_err();
            assert!(!failed.to_string().contains("回执未写入"));
            let retry = load_multi_launch_result(root).unwrap();
            assert_eq!(retry.status, "cleanup_failed");
            assert_eq!(retry.identity, ready.identity);
            assert_eq!(retry.debug_port, Some(ready.debug_port));
            assert_eq!(retry.helper_port, Some(ready.helper_port));
            finish_multi_instance_cleanup(root, &ready, Ok(()), |instance| {
                assert_eq!(instance.debug_port, ready.debug_port);
                assert_eq!(instance.helper_port, ready.helper_port);
                Ok(true)
            }).unwrap();
            let stopped = load_multi_launch_result(root).unwrap();
            assert_eq!(stopped.status, "stopped");
            assert_eq!(stopped.identity, ready.identity);
            assert_eq!(stopped.debug_port, Some(ready.debug_port));
            assert_eq!(stopped.helper_port, Some(ready.helper_port));
        }
    }

    #[test]
    fn multi_instance_absolute_paths_match_the_worker_environment() {
        let relative = multi_instance_root_in(Path::new("relative-state/codex-multi"), "example").unwrap();
        assert!(relative.is_absolute());
        assert!(relative.ends_with("relative-state/codex-multi/example"));
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut current = ready_multi_instance_fixture(root);
        let paths = [
            ("HOME", root.join("worker-home")),
            ("CODEX_HOME", root.join("codex-home")),
            ("CODEX_SQLITE_HOME", root.join("sqlite-home")),
            (codex_plus_core::paths::STATE_DIR_ENV, root.join("worker-home/.codex-session-delete")),
        ];
        for (_, path) in &paths {
            std::fs::create_dir_all(path).unwrap();
        }
        current.codex_home = Some(paths[1].1.to_string_lossy().into_owned());
        current.sqlite_home = Some(paths[2].1.to_string_lossy().into_owned());
        let options = CodexMultiWorkerOptions {
            instance_id: current.instance_id.clone(),
            generation: current.generation,
            app_path: current.app_path.clone().unwrap(),
            debug_port: current.debug_port,
            helper_port: current.helper_port,
            user_data_dir: current.user_data_dir.clone().unwrap(),
            state_dir: paths[3].1.to_string_lossy().into_owned(),
        };
        let lookup = |key: &str| paths.iter().find(|(name, _)| *name == key).map(|(_, path)| path.clone());
        validate_multi_worker_paths(root, &current, &options, lookup).unwrap();
        for (bad, _) in &paths {
            assert!(validate_multi_worker_paths(root, &current, &options, |key| {
                if key == *bad { Some(PathBuf::from("relative")) } else { lookup(key) }
            }).is_err());
        }
        assert!(validate_multi_worker_paths(Path::new("relative"), &current, &options, lookup).is_err());
    }

    #[test]
    fn multi_instance_corrupt_or_missing_manifest_blocks_overwriting_the_home() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let ready = ready_multi_instance_fixture(root);
        let config = root.join("codex-home/config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let before = b"model = 'old'\n";
        std::fs::write(&config, before).unwrap();
        let options = CodexMultiInstanceOptions {
            instance_id: ready.instance_id.clone(),
            disable_windows_sandbox: true,
            chatgpt_compat_enabled: false,
        };
        let manifest = multi_instance_manifest_path(root);
        for bytes in [Some(b"{".as_slice()), Some(b"{}"), None] {
            match bytes {
                Some(bytes) => std::fs::write(&manifest, bytes).unwrap(),
                None => std::fs::remove_file(&manifest).unwrap(),
            }
            assert!(read_multi_instance_manifest(root).is_err());
            assert!(save_multi_instance_sandbox_options(root, &options).is_err());
            assert_eq!(std::fs::read(&config).unwrap(), before);
            assert!(!multi_instance_options_path(root).exists());
        }
        std::fs::remove_file(root.join(MULTI_LAUNCH_RESULT_FILE)).unwrap();
        assert!(read_multi_instance_manifest(root).is_err());
        assert!(save_multi_instance_sandbox_options(root, &options).is_err());
        assert_eq!(std::fs::read(&config).unwrap(), before);
        let mut updated = ready.clone();
        assert!(multi_instance_launch_unchanged(&ready.instance_id, Some(&ready), Some(&updated)));
        updated.worker_birth_id = Some(801);
        assert!(!multi_instance_launch_unchanged(&ready.instance_id, Some(&ready), Some(&updated)));
        assert!(!multi_instance_launch_unchanged(&ready.instance_id, Some(&ready), None));
    }

    #[test]
    fn multi_instance_commands_require_the_confirmed_worker_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let instance = ready_multi_instance_fixture(temp.path());
        let request = CodexMultiInstanceRequest {
            instance_id: instance.instance_id.clone(),
            generation: instance.generation,
            started_at_ms: instance.started_at_ms,
            pid: instance.pid,
        };
        assert!(request.matches(&instance));
        assert!(serde_json::from_value::<CodexMultiInstanceRequest>(
            json!({ "instanceId": instance.instance_id })
        )
        .is_err());
        for stale in [
            CodexMultiInstanceRequest { generation: request.generation + 1, ..request.clone() },
            CodexMultiInstanceRequest { started_at_ms: request.started_at_ms + 1, ..request.clone() },
            CodexMultiInstanceRequest { pid: None, ..request.clone() },
            CodexMultiInstanceRequest { pid: Some(999), ..request.clone() },
            CodexMultiInstanceRequest { instance_id: "other".into(), ..request.clone() },
        ] {
            assert!(!stale.matches(&instance));
        }
    }

    #[test]
    fn restore_window_requires_a_unique_live_generation_including_main() {
        let temp = tempfile::tempdir().unwrap();
        let mut worker = ready_multi_instance_fixture(temp.path());
        worker.running = true;
        worker.window_id = Some("123-133999999999999999".to_string());
        let mut main = worker.clone();
        main.instance_id = "main".into();
        main.is_main = true;
        main.generation = 0;
        main.debug_port += 1;
        main.window_id = Some("222-133999999999999990".into());
        let instances = [worker.clone(), main.clone()];
        for instance in &instances {
            let request = RestoreCodexWindowRequest {
                instance_id: instance.instance_id.clone(),
                is_main: instance.is_main,
                generation: instance.generation,
                started_at_ms: instance.started_at_ms,
                debug_port: instance.debug_port,
                window_id: instance.window_id.clone().unwrap(),
            };
            assert_eq!(
                requested_codex_window(&instances, &request).unwrap().instance_id,
                instance.instance_id
            );
            for stale in [
                RestoreCodexWindowRequest { is_main: !request.is_main, ..request.clone() },
                RestoreCodexWindowRequest { generation: request.generation + 1, ..request.clone() },
                RestoreCodexWindowRequest { started_at_ms: request.started_at_ms + 1, ..request.clone() },
                RestoreCodexWindowRequest { debug_port: request.debug_port + 1, ..request.clone() },
                RestoreCodexWindowRequest { window_id: "123-133999999999999998".into(), ..request.clone() },
            ] {
                assert!(requested_codex_window(&instances, &stale).is_none());
            }
            let mut stopped = instance.clone();
            stopped.running = false;
            assert!(requested_codex_window(&[stopped], &request).is_none());
            let mut duplicate = instance.clone();
            duplicate.instance_id = "another".into();
            assert!(requested_codex_window(&[instance.clone(), duplicate], &request).is_none());
        }
    }

    #[test]
    fn multi_instance_relaunch_requires_two_confirmed_absence_checks() {
        let temp = tempfile::tempdir().unwrap();
        let mut instance = ready_multi_instance_fixture(temp.path());
        for failed_probe in [0, 1, 2] {
            let calls = std::cell::Cell::new(0);
            assert!(!multi_instance_relaunch_is_safe_with(&instance, |_| {
                calls.set(calls.get() + 1);
                if failed_probe == 0 {
                    anyhow::bail!("query unavailable");
                }
                Ok(calls.get() != failed_probe)
            }));
        }
        let calls = std::cell::Cell::new(0);
        assert!(multi_instance_relaunch_is_safe_with(&instance, |_| {
            calls.set(calls.get() + 1);
            Ok(true)
        }));
        assert_eq!(calls.get(), 2);
        instance.identity = None;
        assert!(!multi_instance_relaunch_is_safe_with(&instance, |_| Ok(false)));
        instance.generation = 0;
        assert!(multi_instance_relaunch_is_safe_with(&instance, |_| {
            panic!("legacy instances retain their existing admission checks")
        }));
    }

    #[cfg(windows)]
    #[test]
    fn multi_instance_relaunch_rejects_live_identity_without_cdp() {
        let temp = tempfile::tempdir().unwrap();
        let mut instance = ready_multi_instance_fixture(temp.path());
        let codex_plus_core::watcher::ProcessInstanceState::Running { birth_id, .. } =
            codex_plus_core::watcher::inspect_process_instance(std::process::id())
        else {
            panic!("test process must be alive");
        };
        let birth = birth_id.unwrap().parse().unwrap();
        let identity = instance.identity.as_mut().unwrap();
        identity.process_id = std::process::id();
        identity.process_birth_id = birth;
        instance.pid = None;
        assert!(!multi_instance_relaunch_is_safe_with(
            &instance,
            stale_multi_instance_is_absent
        ));
    }

    #[cfg(windows)]
    #[test]
    fn multi_instance_starting_rejects_stop_without_consuming_ready() {
        let temp = tempfile::tempdir().unwrap();
        let mut instance = ready_multi_instance_fixture(temp.path());
        let ready = instance.launch_result.take().unwrap();
        instance.identity = None;
        instance.running = false;
        instance.pid = Some(std::process::id());
        let codex_plus_core::watcher::ProcessInstanceState::Running { birth_id, .. } =
            codex_plus_core::watcher::inspect_process_instance(std::process::id())
        else {
            panic!("test process must be alive");
        };
        let birth = birth_id.and_then(|birth| birth.parse().ok());
        assert!(birth.is_some());
        let receipt_path = temp.path().join(MULTI_LAUNCH_RESULT_FILE);
        std::fs::write(&receipt_path, "{}").unwrap();
        for worker_birth in [birth, None, Some(0)] {
            instance.worker_birth_id = worker_birth;
            save_multi_instance_manifest(temp.path(), &instance).unwrap();
            assert_eq!(multi_instance_snapshot_status(&instance, false), "starting");
            assert!(stop_multi_instance_lifecycle(temp.path(), &instance).is_err());
            assert_eq!(std::fs::read_to_string(&receipt_path).unwrap(), "{}");
        }
        write_multi_instance_result(temp.path(), &instance, &ready).unwrap();
        let running = load_multi_instance_manifest(temp.path()).unwrap();
        assert_eq!(running.launch_result.unwrap().status, "ready");
        instance.status = "stopped".into();
        assert!(!multi_instance_is_starting(&instance));
    }

    #[test]
    fn multi_instance_starting_keeps_guard_when_worker_query_is_uncertain() {
        let temp = tempfile::tempdir().unwrap();
        let mut instance = ready_multi_instance_fixture(temp.path());
        instance.launch_result = None;
        instance.identity = None;
        instance.pid = Some(123);
        instance.worker_birth_id = None;

        assert!(multi_instance_is_starting_with(&instance, |pid, birth| {
            assert_eq!((pid, birth), (123, None));
            Err(std::io::Error::other("query unavailable").into())
        }));
        assert!(multi_instance_is_starting_with(&instance, |_, _| Ok(false)));
        assert!(!multi_instance_is_starting_with(&instance, |_, _| Ok(true)));
    }

    #[test]
    fn multi_instance_absence_wait_retries_reads_but_not_identity_conflicts() {
        use std::cell::Cell;
        use std::time::Duration;
        let temp = tempfile::tempdir().unwrap();
        let instance = ready_multi_instance_fixture(temp.path());
        let calls = Cell::new(0);
        wait_for_multi_instance_absence_with_timeout(
            &instance,
            |_| {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
                }
                Ok(true)
            },
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(calls.get(), 3);
        let calls = Cell::new(0);
        let error = wait_for_multi_instance_absence_with_timeout(
            &instance,
            |_| {
                calls.set(calls.get() + 1);
                Err(std::io::Error::other("last read failure").into())
            },
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("last read failure"));
        assert!(calls.get() >= 1);
        let calls = Cell::new(0);
        assert!(
            wait_for_multi_instance_absence_with_timeout(
                &instance,
                |_| {
                    calls.set(calls.get() + 1);
                    anyhow::bail!("identity conflict")
                },
                Duration::from_secs(1)
            )
            .is_err()
        );
        assert_eq!(calls.get(), 1);
        let calls = Cell::new(0);
        wait_for_multi_instance_absence_with_timeout(
            &instance,
            |_| {
                calls.set(calls.get() + 1);
                Ok(calls.get() > 1)
            },
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn multi_instance_missing_receipt_reconciles_only_confirmed_absence_and_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let mut instance = ready_multi_instance_fixture(temp.path());
        instance.launch_result = None;
        let root = temp.path().join("no-receipt");
        std::fs::create_dir(&root).unwrap();
        save_multi_instance_manifest(&root, &instance).unwrap();
        for failure in [0, 1, 2] {
            let calls = std::cell::Cell::new(0);
            let uncertain = load_multi_instance_manifest_with_absence(&root, |_| {
                calls.set(calls.get() + 1);
                if failure == 0 {
                    anyhow::bail!("query denied");
                }
                Ok(calls.get() != failure)
            })
            .unwrap();
            assert_ne!(uncertain.status, "stopped");
            assert!(load_multi_launch_result(&root).is_none());
        }
        let final_instance =
            load_multi_instance_manifest_with_absence(&root, |_| Ok(true)).unwrap();
        assert_eq!(final_instance.status, "stopped");
        assert_eq!(final_instance.pid, None);
        assert!(multi_instance_stopped_receipt_matches(
            &final_instance,
            &load_multi_launch_result(&root).unwrap()
        ));
        let bytes = std::fs::read(root.join(MULTI_LAUNCH_RESULT_FILE)).unwrap();
        load_multi_instance_manifest_with_absence(&root, |_| panic!("already synchronized"))
            .unwrap();
        assert_eq!(
            std::fs::read(root.join(MULTI_LAUNCH_RESULT_FILE)).unwrap(),
            bytes
        );
    }

    #[test]
    fn multi_instance_auto_reconciliation_preserves_ready_or_generation_written_during_probe() {
        for replace_receipt in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let instance = ready_multi_instance_fixture(temp.path());
            let root = temp.path().join("no-receipt");
            std::fs::create_dir(&root).unwrap();
            save_multi_instance_manifest(&root, &instance).unwrap();
            let calls = std::cell::Cell::new(0);
            assert!(
                load_multi_instance_manifest_with_absence(&root, |_| {
                    calls.set(calls.get() + 1);
                    if calls.get() == 2 {
                        if replace_receipt {
                            write_multi_launch_result(
                                &root.join(MULTI_LAUNCH_RESULT_FILE),
                                instance.launch_result.as_ref().unwrap(),
                            )?;
                        } else {
                            let mut next = instance.clone();
                            next.generation += 1;
                            save_multi_instance_manifest(&root, &next)?;
                        }
                    }
                    Ok(true)
                })
                .is_err()
            );
            let saved: CodexMultiInstance = serde_json::from_slice(
                &std::fs::read(multi_instance_manifest_path(&root)).unwrap(),
            )
            .unwrap();
            assert_ne!(saved.status, "stopped");
            if replace_receipt {
                assert_eq!(load_multi_launch_result(&root).unwrap().status, "ready");
            } else {
                assert_eq!(saved.generation, instance.generation + 1);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn multi_instance_missing_receipt_uses_native_birth_scan_and_port_ownership_checks() {
        let temp = tempfile::tempdir().unwrap();
        let mut instance = ready_multi_instance_fixture(temp.path());
        let codex_plus_core::watcher::ProcessInstanceState::Running { birth_id, .. } =
            codex_plus_core::watcher::inspect_process_instance(std::process::id())
        else {
            panic!("test process must be alive");
        };
        let birth: u64 = birth_id.unwrap().parse().unwrap();
        instance.pid = Some(std::process::id());
        instance.worker_birth_id = Some(birth);
        let debug = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let helper = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        instance.debug_port = debug.local_addr().unwrap().port();
        instance.helper_port = helper.local_addr().unwrap().port();
        let identity = instance.identity.as_mut().unwrap();
        identity.process_id = std::process::id();
        identity.process_birth_id = birth + 1;
        identity.debug_port = instance.debug_port;
        identity.helper_port = instance.helper_port;
        instance.launch_result = None;
        let root = temp.path().join("no-receipt");
        std::fs::create_dir(&root).unwrap();
        save_multi_instance_manifest(&root, &instance).unwrap();
        assert!(multi_instance_is_starting(&CodexMultiInstance {
            identity: None,
            ..instance.clone()
        }));
        assert_ne!(
            load_multi_instance_manifest(&root).unwrap().status,
            "stopped"
        );
        instance.worker_birth_id = Some(birth + 1);
        save_multi_instance_manifest(&root, &instance).unwrap();
        let stopped = load_multi_instance_manifest(&root).unwrap();
        assert_eq!(stopped.status, "stopped");
        assert!(
            codex_plus_core::multi_worker::codex_process_generation_exited(
                std::process::id(),
                Some(birth + 1)
            )
            .unwrap()
        );
        assert!(
            !codex_plus_core::multi_worker::codex_process_generation_exited(
                std::process::id(),
                Some(birth)
            )
            .unwrap()
        );
        assert!(debug.local_addr().is_ok() && helper.local_addr().is_ok());
    }

    #[test]
    fn multi_instance_auto_reconciliation_closes_valid_receipts_but_keeps_main_and_unreadable_records()
    {
        for status in ["ready", "ready_degraded", "failed", "cleanup_failed"] {
            let temp = tempfile::tempdir().unwrap();
            let mut instance = ready_multi_instance_fixture(temp.path());
            instance.launch_result.as_mut().unwrap().status = status.into();
            write_multi_launch_result(
                &temp.path().join(MULTI_LAUNCH_RESULT_FILE),
                instance.launch_result.as_ref().unwrap(),
            )
            .unwrap();
            let stopped =
                load_multi_instance_manifest_with_absence(temp.path(), |_| Ok(true)).unwrap();
            assert_eq!(stopped.status, "stopped");
            assert_eq!(
                load_multi_launch_result(temp.path()).unwrap().status,
                "stopped"
            );
        }
        let temp = tempfile::tempdir().unwrap();
        let instance = ready_multi_instance_fixture(temp.path());
        for invalid in ["corrupt", "unreadable", "main"] {
            let root = temp.path().join(invalid);
            std::fs::create_dir(&root).unwrap();
            let mut saved = instance.clone();
            saved.launch_result = None;
            saved.is_main = invalid == "main";
            save_multi_instance_manifest(&root, &saved).unwrap();
            if invalid == "corrupt" {
                std::fs::write(root.join(MULTI_LAUNCH_RESULT_FILE), "{").unwrap();
            } else if invalid == "unreadable" {
                std::fs::create_dir(root.join(MULTI_LAUNCH_RESULT_FILE)).unwrap();
            }
            let current = load_multi_instance_manifest_with_absence(&root, |_| {
                panic!("uncertain receipt or main instance must not be reconciled")
            })
            .unwrap();
            assert_ne!(current.status, "stopped");
        }
    }

    #[test]
    fn multi_instance_lifecycle_stop_and_natural_close_write_read_final_receipt() {
        for worker_has_exited in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let instance = ready_multi_instance_fixture(temp.path());
            assert_eq!(multi_instance_snapshot_status(&instance, false), "unknown");
            finish_multi_instance_cleanup(temp.path(), &instance, Ok(()), |_| Ok(true)).unwrap();
            let receipt = load_multi_launch_result(temp.path()).unwrap();
            assert_eq!(receipt.status, "stopped");
            assert_eq!(receipt.generation, instance.generation);
            assert_eq!(receipt.identity, instance.identity);
            let pending =
                load_multi_instance_manifest_with_absence(temp.path(), |_| Ok(worker_has_exited))
                    .unwrap();
            assert_eq!(
                pending.pid,
                if worker_has_exited {
                    None
                } else {
                    instance.pid
                }
            );
            let final_instance =
                load_multi_instance_manifest_with_absence(temp.path(), |_| Ok(true)).unwrap();
            assert_eq!(final_instance.status, "stopped");
            assert_eq!(final_instance.pid, None);
            assert_eq!(final_instance.worker_birth_id, None);
            let reloaded = load_multi_instance_manifest_with_absence(temp.path(), |_| {
                panic!("already cleared")
            })
            .unwrap();
            assert_eq!(multi_instance_snapshot_status(&reloaded, false), "stopped");
        }
    }

    #[test]
    fn multi_instance_lifecycle_cleanup_failure_never_writes_stopped_and_can_retry() {
        for failure in ["shutdown", "occupied", "query"] {
            let temp = tempfile::tempdir().unwrap();
            let instance = ready_multi_instance_fixture(temp.path());
            let cleanup = if failure == "shutdown" {
                Err(anyhow::anyhow!("shutdown failed"))
            } else {
                Ok(())
            };
            assert!(
                finish_multi_instance_cleanup(temp.path(), &instance, cleanup, |_| {
                    if failure == "shutdown" {
                        panic!("failed shutdown must not be promoted");
                    }
                    if failure == "query" {
                        anyhow::bail!("process query failed");
                    }
                    Ok(false)
                })
                .is_err()
            );
            let receipt = load_multi_launch_result(temp.path()).unwrap();
            assert_eq!(receipt.status, "cleanup_failed");
            assert_eq!(receipt.identity, instance.identity);
            let uncertain =
                load_multi_instance_manifest_with_absence(temp.path(), |_| Ok(false)).unwrap();
            assert_eq!(uncertain.pid, instance.pid);
            assert_eq!(multi_instance_snapshot_status(&uncertain, false), "unknown");
            finish_multi_instance_cleanup(temp.path(), &uncertain, Ok(()), |_| Ok(true)).unwrap();
            let final_instance =
                load_multi_instance_manifest_with_absence(temp.path(), |_| Ok(true)).unwrap();
            assert_eq!(final_instance.status, "stopped");
            assert_eq!(final_instance.pid, None);
        }
    }

    #[test]
    fn multi_instance_lifecycle_unready_and_legacy_records_require_explicit_verified_cleanup() {
        for generation in [0, 7] {
            let temp = tempfile::tempdir().unwrap();
            let mut instance = ready_multi_instance_fixture(temp.path());
            instance.generation = generation;
            instance.identity = None;
            instance.launch_result = None;
            save_multi_instance_manifest(temp.path(), &instance).unwrap();
            let mut previous_receipt = load_multi_launch_result(temp.path()).unwrap();
            previous_receipt.generation = generation.saturating_add(1);
            write_multi_launch_result(
                &temp.path().join(MULTI_LAUNCH_RESULT_FILE),
                &previous_receipt,
            )
            .unwrap();
            let old = load_multi_instance_manifest_with_absence(temp.path(), |_| {
                panic!("no stopped receipt")
            })
            .unwrap();
            assert_eq!(multi_instance_snapshot_status(&old, false), "unknown");
            assert!(
                finish_multi_instance_cleanup(temp.path(), &instance, Ok(()), |_| Ok(false))
                    .is_err()
            );
            assert_eq!(
                load_multi_launch_result(temp.path()).unwrap().status,
                "cleanup_failed"
            );
            finish_multi_instance_cleanup(temp.path(), &instance, Ok(()), |_| Ok(true)).unwrap();
            let final_instance =
                load_multi_instance_manifest_with_absence(temp.path(), |_| Ok(true)).unwrap();
            assert_eq!(final_instance.status, "stopped");
            assert_eq!(final_instance.pid, None);
        }
    }

    #[test]
    fn multi_instance_lifecycle_writer_rejects_changed_identity_and_new_generation() {
        for change in ["generation", "identity", "paths", "receipt"] {
            let temp = tempfile::tempdir().unwrap();
            let original = ready_multi_instance_fixture(temp.path());
            let mut replacement = original.clone();
            match change {
                "generation" => {
                    replacement.generation += 1;
                    replacement.identity.as_mut().unwrap().generation += 1;
                    replacement.launch_result.as_mut().unwrap().generation += 1;
                    replacement
                        .launch_result
                        .as_mut()
                        .unwrap()
                        .identity
                        .as_mut()
                        .unwrap()
                        .generation += 1;
                }
                "identity" => replacement.identity.as_mut().unwrap().process_birth_id += 1,
                "paths" => replacement.user_data_dir = Some(temp.path().display().to_string()),
                _ => {
                    replacement
                        .launch_result
                        .as_mut()
                        .unwrap()
                        .identity
                        .as_mut()
                        .unwrap()
                        .browser_id = "replacement".into()
                }
            }
            save_multi_instance_manifest(temp.path(), &replacement).unwrap();
            write_multi_launch_result(
                &temp.path().join(MULTI_LAUNCH_RESULT_FILE),
                replacement.launch_result.as_ref().unwrap(),
            )
            .unwrap();
            let manifest = std::fs::read(multi_instance_manifest_path(temp.path())).unwrap();
            let receipt = std::fs::read(temp.path().join(MULTI_LAUNCH_RESULT_FILE)).unwrap();
            assert!(
                finish_multi_instance_cleanup(temp.path(), &original, Ok(()), |_| Ok(true))
                    .is_err()
            );
            assert_eq!(
                std::fs::read(multi_instance_manifest_path(temp.path())).unwrap(),
                manifest
            );
            assert_eq!(
                std::fs::read(temp.path().join(MULTI_LAUNCH_RESULT_FILE)).unwrap(),
                receipt
            );
        }
    }

    #[test]
    fn multi_instance_lifecycle_terminal_receipt_is_not_downgraded_by_delayed_ready() {
        let temp = tempfile::tempdir().unwrap();
        let instance = ready_multi_instance_fixture(temp.path());
        finish_multi_instance_cleanup(temp.path(), &instance, Ok(()), |_| Ok(true)).unwrap();
        write_multi_instance_result(
            temp.path(),
            &instance,
            instance.launch_result.as_ref().unwrap(),
        )
        .unwrap();
        assert_eq!(
            load_multi_launch_result(temp.path()).unwrap().status,
            "stopped"
        );
    }

    #[test]
    fn stopped_receipt_reconciliation_keeps_uncertain_or_changed_instances() {
        for failed_probe in [0, 1, 2] {
            let temp = tempfile::tempdir().unwrap();
            stopped_multi_instance_fixture(temp.path());
            let original = std::fs::read(multi_instance_manifest_path(temp.path())).unwrap();
            let probes = std::cell::Cell::new(0);
            let current = load_multi_instance_manifest_with_absence(temp.path(), |_| {
                probes.set(probes.get() + 1);
                if failed_probe == 0 {
                    anyhow::bail!("query unavailable");
                }
                Ok(probes.get() != failed_probe)
            })
            .unwrap();
            assert_eq!(current.status, "starting");
            assert_eq!(current.pid, Some(124));
            assert_eq!(multi_instance_snapshot_status(&current, false), "unknown");
            assert_eq!(
                std::fs::read(multi_instance_manifest_path(temp.path())).unwrap(),
                original
            );
        }
    }

    #[test]
    fn stopped_receipt_reconciliation_rejects_mismatched_or_incomplete_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let original = stopped_multi_instance_fixture(temp.path());
        let receipt = original.launch_result.clone().unwrap();
        assert!(multi_instance_stopped_receipt_matches(&original, &receipt));
        let mut variants = Vec::new();
        let mut result = receipt.clone();
        result.generation += 1;
        variants.push(result);
        let mut result = receipt.clone();
        result.instance_id = "neighbor".into();
        variants.push(result);
        let mut result = receipt.clone();
        result.debug_port = Some(19403);
        variants.push(result);
        let mut result = receipt.clone();
        result.helper_port = None;
        variants.push(result);
        let mut result = receipt.clone();
        result.pid = None;
        variants.push(result);
        let mut result = receipt.clone();
        result.identity = None;
        variants.push(result);
        let mut result = receipt.clone();
        result.identity.as_mut().unwrap().process_birth_id += 1;
        variants.push(result);
        let mut result = receipt;
        result.identity.as_mut().unwrap().user_data_dir = temp.path().into();
        variants.push(result);
        for result in variants {
            assert!(!multi_instance_stopped_receipt_matches(&original, &result));
            write_multi_launch_result(&temp.path().join(MULTI_LAUNCH_RESULT_FILE), &result)
                .unwrap();
            let current = load_multi_instance_manifest_with_absence(temp.path(), |_| {
                panic!("must not probe mismatched receipt")
            })
            .unwrap();
            assert_eq!(current.status, "starting");
            assert_eq!(current.pid, original.pid);
        }
    }

    /// 模拟 #2904：重启电脑后（Codex 期间被商店更新），清单里的安装路径已不存在，
    /// 记录的进程身份因此对不上清单。
    fn orphaned_multi_instance_fixture(root: &Path) -> CodexMultiInstance {
        let mut instance = ready_multi_instance_fixture(root);
        instance.app_path = Some(
            root.join("Codex-removed-version.app")
                .to_string_lossy()
                .into_owned(),
        );
        save_multi_instance_manifest(root, &instance).unwrap();
        instance
    }

    #[test]
    fn orphaned_identities_only_cover_mismatched_records_of_this_generation() {
        let temp = tempfile::tempdir().unwrap();
        let ready = ready_multi_instance_fixture(temp.path());
        // 身份与清单一致：交给原有核验路径。
        assert!(multi_instance_orphaned_identities(&ready).is_empty());

        let orphan = orphaned_multi_instance_fixture(temp.path());
        assert_eq!(multi_instance_orphaned_identities(&orphan).len(), 2);
        // 修复前的表现：身份对不上就一直是「未知」。
        assert_eq!(multi_instance_snapshot_status(&orphan, false), "unknown");

        // 已停止但清单仍留着对不上的旧身份（#2940）：同样需要核验清理。
        let mut stopped = orphan.clone();
        stopped.status = "stopped".into();
        assert_eq!(multi_instance_orphaned_identities(&stopped).len(), 2);
        // 已停止且清单无身份：本来就显示已停止，不再核验。
        stopped.identity = None;
        assert!(multi_instance_orphaned_identities(&stopped).is_empty());
        // 已停止且身份仍与清单一致：交给原有路径。
        let mut stopped_ready = ready.clone();
        stopped_ready.status = "stopped".into();
        assert!(multi_instance_orphaned_identities(&stopped_ready).is_empty());

        let mut main = orphan.clone();
        main.is_main = true;
        assert!(multi_instance_orphaned_identities(&main).is_empty());

        let mut foreign = orphan.clone();
        foreign.identity.as_mut().unwrap().instance_id = "neighbor".into();
        assert!(multi_instance_orphaned_identities(&foreign).is_empty());

        let mut older = orphan.clone();
        let receipt = older.launch_result.as_mut().unwrap();
        receipt.identity.as_mut().unwrap().generation += 1;
        assert!(multi_instance_orphaned_identities(&older).is_empty());

        let mut no_birth = orphan.clone();
        no_birth.identity.as_mut().unwrap().process_birth_id = 0;
        assert!(multi_instance_orphaned_identities(&no_birth).is_empty());

        // 清单还没写入身份、只有同代回执带身份时同样可核验。
        let mut receipt_only = orphan.clone();
        receipt_only.identity = None;
        assert_eq!(multi_instance_orphaned_identities(&receipt_only).len(), 1);

        let mut legacy = orphan;
        legacy.identity = None;
        legacy.launch_result = None;
        assert!(multi_instance_orphaned_identities(&legacy).is_empty());
    }

    #[test]
    fn orphaned_record_is_cleared_once_exit_is_confirmed_and_stop_can_finish() {
        let temp = tempfile::tempdir().unwrap();
        let original = orphaned_multi_instance_fixture(temp.path());
        let probes = std::cell::Cell::new(0);
        let current = load_multi_instance_manifest_with_probes(
            temp.path(),
            |_| panic!("mismatched identity must not use the regular probe"),
            |instance| {
                assert_eq!(instance.identity, original.identity);
                assert_eq!(instance.pid, original.pid);
                probes.set(probes.get() + 1);
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(probes.get(), 2);
        assert_eq!(current.status, "stopped");
        assert!(!current.running);
        assert_eq!(current.identity, None);
        assert_eq!(current.pid, None);
        assert_eq!(current.worker_birth_id, None);
        assert_eq!(multi_instance_snapshot_status(&current, false), "stopped");
        assert!(!multi_instance_is_running(&current));

        let receipt = load_multi_launch_result(temp.path()).unwrap();
        assert_eq!(receipt.status, "stopped");
        assert!(receipt.identity.is_none() && receipt.pid.is_none());
        assert!(multi_instance_stopped_receipt_matches(&current, &receipt));
        let persisted: CodexMultiInstance = serde_json::from_slice(
            &std::fs::read(multi_instance_manifest_path(temp.path())).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted.status, "stopped");
        assert_eq!(persisted.identity, None);

        // 幂等：再次读取不再探测、不再改写。
        let bytes = std::fs::read(temp.path().join(MULTI_LAUNCH_RESULT_FILE)).unwrap();
        let again = load_multi_instance_manifest_with_probes(
            temp.path(),
            |_| panic!("already synchronized"),
            |_| panic!("already synchronized"),
        )
        .unwrap();
        assert_eq!(again.status, "stopped");
        assert_eq!(
            std::fs::read(temp.path().join(MULTI_LAUNCH_RESULT_FILE)).unwrap(),
            bytes
        );
        // 停止流程最后写回执的一步不再报「实例身份改变，未覆盖回执」。
        finish_multi_instance_cleanup(temp.path(), &again, Ok(()), |_| Ok(true)).unwrap();
        // 丢弃旧身份后仍须确认数据目录和端口没有被重新占用。
        assert!(!multi_instance_relaunch_is_safe_with(&again, |_| Ok(false)));
        assert!(multi_instance_relaunch_is_safe_with(&again, |instance| {
            assert!(instance.identity.is_none() && instance.pid.is_none());
            Ok(true)
        }));
    }

    /// 模拟 #2940：重启前实例已停止（清单 status stopped / running false / pid null），
    /// 但清单与回执里仍留着旧身份；重启后安装路径变了，身份对不上清单。
    fn stopped_orphaned_multi_instance_fixture(root: &Path) -> CodexMultiInstance {
        let mut instance = stopped_multi_instance_fixture(root);
        instance.status = "stopped".into();
        instance.running = false;
        instance.pid = None;
        instance.worker_birth_id = None;
        instance.app_path = Some(
            root.join("Codex-removed-version.app")
                .to_string_lossy()
                .into_owned(),
        );
        save_multi_instance_manifest(root, &instance).unwrap();
        instance
    }

    #[test]
    fn stopped_record_with_stale_identity_is_cleared_and_shown_stopped() {
        let temp = tempfile::tempdir().unwrap();
        let original = stopped_orphaned_multi_instance_fixture(temp.path());
        // 修复前的表现：清单已停止，列表却一直是「未知」，重新启动也不放行。
        assert_eq!(multi_instance_snapshot_status(&original, false), "unknown");
        assert!(!multi_instance_relaunch_is_safe_with(
            &original,
            stale_multi_instance_is_absent
        ));

        let probes = std::cell::Cell::new(0);
        let current = load_multi_instance_manifest_with_probes(
            temp.path(),
            |_| panic!("mismatched identity must not use the regular probe"),
            |instance| {
                assert_eq!(instance.identity, original.identity);
                probes.set(probes.get() + 1);
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(probes.get(), 2);
        assert_eq!(current.status, "stopped");
        assert!(!current.running);
        assert_eq!(current.identity, None);
        assert_eq!(current.pid, None);
        assert_eq!(multi_instance_snapshot_status(&current, false), "stopped");
        assert!(!multi_instance_is_running(&current));

        let receipt = load_multi_launch_result(temp.path()).unwrap();
        assert_eq!(receipt.status, "stopped");
        assert!(receipt.identity.is_none() && receipt.pid.is_none());
        assert!(multi_instance_stopped_receipt_matches(&current, &receipt));

        // 再读一次不再探测；「结束实例」最后写回执的一步成功，重新启动放行。
        let again = load_multi_instance_manifest_with_probes(
            temp.path(),
            |_| panic!("already synchronized"),
            |_| panic!("already synchronized"),
        )
        .unwrap();
        assert_eq!(multi_instance_snapshot_status(&again, false), "stopped");
        finish_multi_instance_cleanup(temp.path(), &again, Ok(()), |_| Ok(true)).unwrap();
        let mut checks = 0;
        assert!(multi_instance_relaunch_is_safe_with(&again, |instance| {
            assert!(instance.identity.is_none() && instance.pid.is_none());
            checks += 1;
            Ok(true)
        }));
        assert_eq!(checks, 2);
    }

    #[test]
    fn stopped_record_with_stale_identity_stays_untouched_while_exit_is_uncertain() {
        for failed_probe in [0, 1, 2] {
            let temp = tempfile::tempdir().unwrap();
            let original = stopped_orphaned_multi_instance_fixture(temp.path());
            let manifest = std::fs::read(multi_instance_manifest_path(temp.path())).unwrap();
            let receipt = std::fs::read(temp.path().join(MULTI_LAUNCH_RESULT_FILE)).unwrap();
            let probes = std::cell::Cell::new(0);
            let current = load_multi_instance_manifest_with_probes(
                temp.path(),
                |_| panic!("stopped records never use the regular probe"),
                |_| {
                    probes.set(probes.get() + 1);
                    if failed_probe == 0 {
                        anyhow::bail!("query denied");
                    }
                    // 旧身份那一代进程仍在（PID 未复用）、数据目录或端口仍被占用。
                    Ok(probes.get() != failed_probe)
                },
            )
            .unwrap();
            assert_eq!(current.identity, original.identity);
            assert_eq!(multi_instance_snapshot_status(&current, false), "unknown");
            assert_eq!(
                std::fs::read(multi_instance_manifest_path(temp.path())).unwrap(),
                manifest
            );
            assert_eq!(
                std::fs::read(temp.path().join(MULTI_LAUNCH_RESULT_FILE)).unwrap(),
                receipt
            );
        }
    }

    #[test]
    fn stopped_record_with_matching_identity_is_not_reprobed() {
        let temp = tempfile::tempdir().unwrap();
        let mut instance = stopped_multi_instance_fixture(temp.path());
        instance.status = "stopped".into();
        instance.running = false;
        instance.pid = None;
        instance.worker_birth_id = None;
        save_multi_instance_manifest(temp.path(), &instance).unwrap();
        let manifest = std::fs::read(multi_instance_manifest_path(temp.path())).unwrap();
        let current = load_multi_instance_manifest_with_probes(
            temp.path(),
            |_| panic!("already stopped"),
            |_| panic!("identity still matches the manifest"),
        )
        .unwrap();
        assert_eq!(current.identity, instance.identity);
        assert_eq!(
            std::fs::read(multi_instance_manifest_path(temp.path())).unwrap(),
            manifest
        );
    }

    #[test]
    fn orphaned_record_stays_untouched_while_exit_is_uncertain() {
        for failed_probe in [0, 1, 2] {
            let temp = tempfile::tempdir().unwrap();
            let original = orphaned_multi_instance_fixture(temp.path());
            let manifest = std::fs::read(multi_instance_manifest_path(temp.path())).unwrap();
            let receipt = std::fs::read(temp.path().join(MULTI_LAUNCH_RESULT_FILE)).unwrap();
            let probes = std::cell::Cell::new(0);
            let current = load_multi_instance_manifest_with_probes(
                temp.path(),
                |_| Ok(true),
                |_| {
                    probes.set(probes.get() + 1);
                    if failed_probe == 0 {
                        anyhow::bail!("query denied");
                    }
                    // 进程仍在（或 PID 复用后创建身份仍一致）、数据目录或端口仍被占用。
                    Ok(probes.get() != failed_probe)
                },
            )
            .unwrap();
            assert_ne!(current.status, "stopped");
            assert_eq!(current.identity, original.identity);
            assert_eq!(current.pid, original.pid);
            assert_eq!(multi_instance_snapshot_status(&current, false), "unknown");
            assert_eq!(
                std::fs::read(multi_instance_manifest_path(temp.path())).unwrap(),
                manifest
            );
            assert_eq!(
                std::fs::read(temp.path().join(MULTI_LAUNCH_RESULT_FILE)).unwrap(),
                receipt
            );
        }
    }

    #[test]
    fn orphaned_record_is_not_overwritten_when_files_change_during_probe() {
        let temp = tempfile::tempdir().unwrap();
        let original = orphaned_multi_instance_fixture(temp.path());
        let probes = std::cell::Cell::new(0);
        let loaded = load_multi_instance_manifest_with_probes(
            temp.path(),
            |_| Ok(true),
            |_| {
                probes.set(probes.get() + 1);
                if probes.get() == 2 {
                    let mut next = original.clone();
                    next.generation += 1;
                    save_multi_instance_manifest(temp.path(), &next)?;
                }
                Ok(true)
            },
        );
        assert!(loaded.is_err());
        let saved: CodexMultiInstance = serde_json::from_slice(
            &std::fs::read(multi_instance_manifest_path(temp.path())).unwrap(),
        )
        .unwrap();
        assert_eq!(saved.generation, original.generation + 1);
        assert_ne!(saved.status, "stopped");
    }

    fn verbatim_windows_path(path: &Path) -> PathBuf {
        // Windows 上 canonicalize 的结果本身就带 `\\?\`，不能再叠一层（否则成了 `\\?\\\?\C:\…`）。
        let text = path.display().to_string();
        if text.starts_with(r"\\?\") {
            return path.to_path_buf();
        }
        PathBuf::from(format!(r"\\?\{text}"))
    }

    /// #3021: Store upgrade deletes the package directory. The manifest still
    /// names that package, and the saved executable is `\\?\...\app\ChatGPT.exe`.
    fn vanished_store_package_instance(root: &Path) -> CodexMultiInstance {
        let mut instance = ready_multi_instance_fixture(root);
        let package = root.join("OpenAI.Codex_26.1103.4239.0_x64__2p2nqsd0c76g0");
        assert!(!package.exists());
        instance.app_path = Some(package.to_string_lossy().into_owned());
        instance.status = "starting".into();
        instance.running = false;
        instance.identity.as_mut().unwrap().executable =
            verbatim_windows_path(&package.join("app").join("ChatGPT.exe"));
        let identity = instance.identity.clone().unwrap();
        let receipt = instance.launch_result.as_mut().unwrap();
        receipt.status = "stopped".into();
        receipt.message = "Codex 多开实例已停止，清理完成。".into();
        receipt.identity = Some(identity);
        receipt.pid = Some(instance.identity.as_ref().unwrap().process_id);
        receipt.debug_port = Some(instance.debug_port);
        receipt.helper_port = Some(instance.helper_port);
        save_multi_instance_manifest(root, &instance).unwrap();
        write_multi_launch_result(
            &root.join(MULTI_LAUNCH_RESULT_FILE),
            instance.launch_result.as_ref().unwrap(),
        )
        .unwrap();
        instance
    }

    #[test]
    fn vanished_store_package_identity_matches_verbatim_app_executable() {
        let temp = tempfile::tempdir().unwrap();
        let instance = vanished_store_package_instance(temp.path());
        let identity = instance.identity.clone().unwrap();
        let package = PathBuf::from(instance.app_path.clone().unwrap());
        let built = codex_plus_core::app_paths::build_codex_executable(&package);
        assert_eq!(built, package.join("ChatGPT.exe"));
        assert_ne!(
            normalized_identity_path(&built),
            normalized_identity_path(&identity.executable)
        );
        assert!(multi_manifest_identity_matches(&instance, &identity));
        assert!(multi_instance_orphaned_identities(&instance).is_empty());
        assert_eq!(multi_instance_snapshot_status(&instance, false), "unknown");

        let mut prefix_only = instance.clone();
        prefix_only.identity.as_mut().unwrap().executable = verbatim_windows_path(&built);
        assert!(multi_manifest_identity_matches(
            &prefix_only,
            prefix_only.identity.as_ref().unwrap()
        ));

        #[cfg(windows)]
        {
            let mut cased = prefix_only.clone();
            let upper = built.to_string_lossy().to_ascii_uppercase();
            cased.identity.as_mut().unwrap().executable = PathBuf::from(format!(r"\\?\{upper}"));
            assert!(multi_manifest_identity_matches(
                &cased,
                cased.identity.as_ref().unwrap()
            ));
        }
        #[cfg(not(windows))]
        {
            let mut cased = prefix_only;
            let lower = built
                .to_string_lossy()
                .replace("ChatGPT.exe", "chatgpt.exe");
            cased.identity.as_mut().unwrap().executable = verbatim_windows_path(Path::new(&lower));
            assert!(!multi_manifest_identity_matches(
                &cased,
                cased.identity.as_ref().unwrap()
            ));
        }

        let mut prefixed_data = instance.clone();
        let canonical = Path::new(prefixed_data.user_data_dir.as_ref().unwrap())
            .canonicalize()
            .unwrap();
        prefixed_data.user_data_dir = Some(canonical.display().to_string());
        prefixed_data.identity.as_mut().unwrap().user_data_dir = verbatim_windows_path(&canonical);
        assert!(multi_manifest_identity_matches(
            &prefixed_data,
            prefixed_data.identity.as_ref().unwrap()
        ));

        let mut outside = instance.clone();
        outside.identity.as_mut().unwrap().executable =
            verbatim_windows_path(&temp.path().join("other").join("ChatGPT.exe"));
        assert!(!multi_manifest_identity_matches(
            &outside,
            outside.identity.as_ref().unwrap()
        ));

        let live = temp
            .path()
            .join("OpenAI.Codex_26.1103.7773.0_x64__2p2nqsd0c76g0");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("ChatGPT.exe"), "live").unwrap();
        let mut live_instance = instance;
        live_instance.app_path = Some(live.to_string_lossy().into_owned());
        live_instance.identity.as_mut().unwrap().executable =
            verbatim_windows_path(&live.join("app").join("ChatGPT.exe"));
        assert!(!multi_manifest_identity_matches(
            &live_instance,
            live_instance.identity.as_ref().unwrap()
        ));
    }

    #[test]
    fn vanished_store_package_reconciles_when_the_process_is_gone() {
        let temp = tempfile::tempdir().unwrap();
        let original = vanished_store_package_instance(temp.path());
        let current = load_multi_instance_manifest_with_absence(temp.path(), |_| Ok(true)).unwrap();
        assert_eq!(current.status, "stopped");
        assert!(!current.running);
        assert_eq!(current.pid, None);
        assert_eq!(current.worker_birth_id, None);
        assert_eq!(
            current.identity.as_ref().unwrap().executable,
            original.identity.unwrap().executable
        );
        assert_eq!(multi_instance_snapshot_status(&current, false), "stopped");
        assert!(multi_instance_relaunch_is_safe_with(&current, |_| Ok(true)));
        finish_multi_instance_cleanup(temp.path(), &current, Ok(()), |_| Ok(true)).unwrap();
        assert_eq!(
            load_multi_launch_result(temp.path()).unwrap().status,
            "stopped"
        );
    }

    #[test]
    fn multi_instance_cleanup_keeps_underlying_error_when_receipt_write_fails() {
        let temp = tempfile::tempdir().unwrap();
        let instance = ready_multi_instance_fixture(temp.path());
        let mut replaced = instance.clone();
        replaced.generation += 1;
        save_multi_instance_manifest(temp.path(), &replaced).unwrap();
        let receipt_before = std::fs::read(temp.path().join(MULTI_LAUNCH_RESULT_FILE)).unwrap();
        let error = finish_multi_instance_cleanup(
            temp.path(),
            &instance,
            Err(anyhow::anyhow!("worker 未正常结束")),
            |_| Ok(true),
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("worker 未正常结束"), "{message}");
        assert!(message.contains("回执未写入"), "{message}");
        assert_eq!(
            std::fs::read(temp.path().join(MULTI_LAUNCH_RESULT_FILE)).unwrap(),
            receipt_before
        );
    }

    #[test]
    fn orphan_probe_errors_are_logged_and_do_not_clear_the_record() {
        struct RestoreDiagnosticLog(Option<PathBuf>);
        impl Drop for RestoreDiagnosticLog {
            fn drop(&mut self) {
                codex_plus_core::diagnostic_log::set_diagnostic_log_path_for_tests(self.0.take());
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("instance");
        let log_path = temp.path().join("diag.log");
        let _restore = RestoreDiagnosticLog(
            codex_plus_core::diagnostic_log::swap_diagnostic_log_path_for_tests(Some(
                log_path.clone(),
            )),
        );
        let original = orphaned_multi_instance_fixture(&root);
        assert!(!multi_instance_orphaned_identities(&original).is_empty());
        let manifest = std::fs::read(multi_instance_manifest_path(&root)).unwrap();
        let current = load_multi_instance_manifest_with_probes(
            &root,
            |_| panic!("mismatched identity must not use the regular probe"),
            |_| anyhow::bail!("query denied"),
        )
        .unwrap();
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            log.contains("manager.multi_instance_stale_record_probe_failed"),
            "{log}"
        );
        assert!(log.contains("query denied"), "{log}");
        assert_eq!(current.identity, original.identity);
        assert_ne!(current.status, "stopped");
        assert_eq!(
            std::fs::read(multi_instance_manifest_path(&root)).unwrap(),
            manifest
        );
    }

    #[test]
    fn stopped_receipt_reconciliation_does_not_overwrite_replaced_files() {
        for replace_receipt in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let original = stopped_multi_instance_fixture(temp.path());
            let probes = std::cell::Cell::new(0);
            let loaded = load_multi_instance_manifest_with_absence(temp.path(), |_| {
                probes.set(probes.get() + 1);
                if probes.get() == 2 {
                    if replace_receipt {
                        let mut result = original.launch_result.clone().unwrap();
                        result.generation += 1;
                        write_multi_launch_result(
                            &temp.path().join(MULTI_LAUNCH_RESULT_FILE),
                            &result,
                        )?;
                    } else {
                        let mut next = original.clone();
                        next.generation += 1;
                        save_multi_instance_manifest(temp.path(), &next)?;
                    }
                }
                Ok(true)
            });
            assert!(loaded.is_err());
            let saved: CodexMultiInstance = serde_json::from_slice(
                &std::fs::read(multi_instance_manifest_path(temp.path())).unwrap(),
            )
            .unwrap();
            assert_eq!(saved.status, "starting");
            assert_eq!(saved.pid, original.pid);
            assert_eq!(
                saved.generation,
                original.generation + u64::from(!replace_receipt)
            );
            let result = load_multi_launch_result(temp.path()).unwrap();
            assert_eq!(
                result.generation,
                original.generation + u64::from(replace_receipt)
            );
        }
    }

    // 多开在 Windows 上曾经「窗口没出现、列表却显示运行中」：现在状态由
    // worker 落盘的启动结果 + 端口判活共同决定，两者都要有测试守住。
    #[test]
    fn multi_instance_status_reports_worker_failure_instead_of_running() {
        let failed = CodexMultiLaunchResult {
            instance_id: String::new(),
            generation: 0,
            helper_port: None,
            identity: None,
            status: "failed".to_string(),
            message: "调试端口 9456 未就绪".to_string(),
            finished_at_ms: 12,
            debug_port: Some(9456),
            pid: None,
        };
        let ready = CodexMultiLaunchResult {
            instance_id: String::new(),
            generation: 0,
            helper_port: None,
            identity: None,
            status: "ready".to_string(),
            message: "Codex 多开实例已就绪。".to_string(),
            finished_at_ms: 13,
            debug_port: Some(9456),
            pid: Some(4321),
        };

        let degraded = CodexMultiLaunchResult {
            instance_id: String::new(),
            generation: 0,
            helper_port: None,
            identity: None,
            status: "ready_degraded".to_string(),
            message: "实例已就绪但增强未注入".to_string(),
            finished_at_ms: 14,
            debug_port: Some(9456),
            pid: Some(4321),
        };

        assert_eq!(multi_instance_status(true, Some(&failed)), "running");
        assert_eq!(multi_instance_status(false, Some(&failed)), "failed");
        // 注入降级要如实显示，不能当成就绪也不能当成失败。
        assert_eq!(
            multi_instance_status(true, Some(&degraded)),
            "running_degraded"
        );
        assert_eq!(multi_instance_status(false, Some(&ready)), "stopped");
        assert_eq!(multi_instance_status(false, Some(&degraded)), "stopped");
        // 没有结果文件（worker 还没写、或用户自己关了窗口）不算失败。
        assert_eq!(multi_instance_status(false, None), "stopped");
    }

    #[test]
    fn multi_launch_result_roundtrips_through_instance_directory() {
        let temp = tempfile::tempdir().unwrap();
        let result = CodexMultiLaunchResult {
            instance_id: String::new(),
            generation: 0,
            helper_port: None,
            identity: None,
            status: "failed".to_string(),
            message: "Codex 多开实例启动后调试端口 9456 未就绪，Codex 可能已退出。".to_string(),
            finished_at_ms: 1234,
            debug_port: Some(9456),
            pid: None,
        };

        assert!(load_multi_launch_result(temp.path()).is_none());
        write_multi_launch_result(&temp.path().join(MULTI_LAUNCH_RESULT_FILE), &result).unwrap();
        let loaded = load_multi_launch_result(temp.path()).unwrap();
        assert_eq!(loaded.status, "failed");
        assert_eq!(loaded.debug_port, Some(9456));
        assert_eq!(loaded.message, result.message);
    }

    #[test]
    fn multi_launch_result_message_prefers_launcher_failure_detail() {
        let ready = multi_launch_result_message(true, 9456, None);
        assert!(ready.contains("已就绪"));

        let without_detail = multi_launch_result_message(false, 9456, None);
        assert!(without_detail.contains("9456"));
        assert!(without_detail.contains("可能已退出"));

        let with_detail = multi_launch_result_message(
            false,
            9456,
            Some(&codex_plus_core::status::LaunchStatus {
                status: "failed".to_string(),
                message: "该进程没有程序包标识符".to_string(),
                ..Default::default()
            }),
        );
        assert!(with_detail.contains("该进程没有程序包标识符"));
        assert!(!with_detail.contains("Microsoft Store"));
        assert!(with_detail.contains("codex-plus.log"));
    }

    // 旧版 manifest 里没有 launchResult 字段，升级后必须仍能读出来（默认 None）。
    #[test]
    fn legacy_multi_instance_manifest_without_launch_result_still_loads() {
        let temp = tempfile::tempdir().unwrap();
        let legacy = serde_json::json!({
            "instanceId": "zhipu",
            "profileId": "profile-zhipu",
            "profileName": "Zhipu GLM",
            "pid": 1234,
            "debugPort": 9456,
            "helperPort": 9457,
            "status": "running",
            "running": true,
            "startedAtMs": 99,
            "isMain": false
        });
        let bytes = serde_json::to_vec_pretty(&legacy).unwrap();
        codex_plus_core::settings::atomic_write(&multi_instance_manifest_path(temp.path()), &bytes)
            .unwrap();

        let instance = load_multi_instance_manifest(temp.path()).unwrap();
        assert!(instance.launch_result.is_none());
        assert!(instance.worker_birth_id.is_none());
        assert_eq!(instance.debug_port, 9456);
    }

    #[cfg(windows)]
    #[test]
    fn multi_worker_reaper_observes_normal_and_failed_child_exit() {
        use std::os::windows::process::CommandExt;
        for code in [0, 7] {
            let child = std::process::Command::new("cmd.exe")
                .args(["/d", "/c", &format!("exit {code}")])
                .creation_flags(codex_plus_core::windows_create_no_window())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let pid = child.id();
            let birth = codex_plus_core::multi_worker::worker_birth_id(&child);
            let status = reap_multi_worker(child).join().unwrap().unwrap();
            assert_eq!(status.code(), Some(code));
            assert!(birth.is_some());
            assert!(codex_plus_core::multi_worker::codex_process_generation_exited(pid, birth).unwrap());
        }
    }

    #[cfg(unix)]
    #[test]
    fn multi_worker_stop_never_terminates_current_process() {
        let options = std::env::temp_dir().join("codex-plus-worker-options-test.json");
        let pid = std::process::id();
        terminate_multi_worker(pid, &options, None).unwrap();
    }

    #[test]
    fn multi_instance_catalog_pointer_is_absolute() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("model-catalogs")).unwrap();
        std::fs::write(
            temp.path().join("model-catalogs/catalog.json"),
            "{\"models\":[]}",
        )
        .unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            "model_catalog_json = \"model-catalogs/catalog.json\"\n",
        )
        .unwrap();

        absolutize_multi_instance_model_catalog(temp.path()).unwrap();

        let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
        let doc = config.parse::<toml_edit::DocumentMut>().unwrap();
        let pointer = doc["model_catalog_json"].as_str().unwrap();
        assert!(Path::new(pointer).is_absolute(), "{pointer}");
        assert!(Path::new(pointer).is_file(), "{pointer}");
    }

    #[test]
    fn multi_instance_onboarding_state_is_seeded_without_account_data() {
        let temp = tempfile::tempdir().unwrap();
        let main = tempfile::tempdir().unwrap();
        seed_multi_instance_state(temp.path(), main.path()).unwrap();

        let state: Value = serde_json::from_slice(
            &std::fs::read(temp.path().join(".codex-global-state.json")).unwrap(),
        )
        .unwrap();
        let atoms = &state["electron-persisted-atom-state"];
        assert_eq!(atoms["electron:onboarding-projectless-completed"], true);
        assert!(atoms["last_completed_onboarding"].is_number());
        assert!(state.get("auth").is_none());
    }

    #[test]
    fn multi_instance_state_keeps_bom_projects_and_preserves_invalid_input() {
        let main = tempfile::tempdir().unwrap();
        let instance = tempfile::tempdir().unwrap();
        let path = instance.path().join(MULTI_INSTANCE_STATE);
        let body = serde_json::to_string(&json!({
            "local-projects": [{"id": "project"}],
            MULTI_INSTANCE_SIGNED_OUT: {
                "permission-selection-by-host-id:local": {"kind": "agent-mode"}
            }
        })).unwrap();
        for text in [body.clone(), format!("\u{feff}{body}")] {
            std::fs::write(&path, text.as_bytes()).unwrap();
            seed_multi_instance_state(instance.path(), main.path()).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), text.as_bytes());
            let state = read_multi_instance_state(instance.path()).unwrap().unwrap();
            assert_eq!(state["local-projects"][0]["id"], "project");
            assert_eq!(state[MULTI_INSTANCE_SIGNED_OUT]["permission-selection-by-host-id:local"]["kind"], "agent-mode");
        }
        for bad in [&body.as_bytes()[..body.len() - 1], b"[]", b"null", b"\xff"] {
            std::fs::write(&path, bad).unwrap();
            assert!(seed_multi_instance_state(instance.path(), main.path()).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bad);
        }
    }

    #[test]
    fn multi_instance_permissions_follow_the_active_account_or_use_defaults() {
        const KEY: &str = "permission-selection-by-host-id:local";
        let main = tempfile::tempdir().unwrap();
        let main_state = main.path().join(MULTI_INSTANCE_STATE);
        let a = "electron-owner-atoms:a-old";
        let b = "electron-owner-atoms:acct-main";
        let full = json!({"kind": "full-access"});
        let limited = json!({"kind": "agent-mode", "agentMode": "guardian-approvals"});
        let mut original = json!({
            a: {KEY: full},
            b: {KEY: limited, "other": "private"},
        });
        std::fs::write(&main_state, serde_json::to_vec(&original).unwrap()).unwrap();
        let seed = || {
            let temp = tempfile::tempdir().unwrap();
            seed_multi_instance_state(temp.path(), main.path()).unwrap();
            read_multi_instance_state(temp.path()).unwrap().unwrap()
        };
        let unknown = seed();
        assert!(!unknown.contains_key(MULTI_INSTANCE_SIGNED_OUT));
        assert!(!unknown.contains_key(a));
        assert!(!unknown.contains_key(b));

        std::fs::write(main.path().join("auth.json"), MAIN_CHATGPT_AUTH).unwrap();
        let current = seed();
        assert!(!current.contains_key(a));
        assert!(current[b].get("other").is_none());
        assert_eq!(current[MULTI_INSTANCE_SIGNED_OUT][KEY], limited);
        assert_eq!(current[b][KEY], limited);

        let legacy = tempfile::tempdir().unwrap();
        let legacy_path = legacy.path().join(MULTI_INSTANCE_STATE);
        let previous = json!({
            a: {KEY: full},
            b: {KEY: limited},
            MULTI_INSTANCE_SIGNED_OUT: {KEY: full, "other": "keep"},
            "local-projects": ["mine"],
        });
        std::fs::write(&legacy_path, serde_json::to_vec(&previous).unwrap()).unwrap();
        original.as_object_mut().unwrap().remove(a);
        std::fs::write(&main_state, serde_json::to_vec(&original).unwrap()).unwrap();
        seed_multi_instance_state(legacy.path(), main.path()).unwrap();
        let repaired = read_multi_instance_state(legacy.path()).unwrap().unwrap();
        assert_eq!(repaired[MULTI_INSTANCE_SIGNED_OUT][KEY], limited);
        assert_eq!(repaired[MULTI_INSTANCE_SIGNED_OUT]["other"], "keep");
        assert_eq!(repaired["local-projects"][0], "mine");

        // 单独修改过的实例不能被当作旧版的首账号副本。
        let mut edited = previous;
        edited[MULTI_INSTANCE_SIGNED_OUT][KEY]["explicit"] = json!(true);
        std::fs::write(&legacy_path, serde_json::to_vec(&edited).unwrap()).unwrap();
        seed_multi_instance_state(legacy.path(), main.path()).unwrap();
        let kept = read_multi_instance_state(legacy.path()).unwrap().unwrap();
        assert_eq!(kept[MULTI_INSTANCE_SIGNED_OUT], edited[MULTI_INSTANCE_SIGNED_OUT]);

        original[MULTI_INSTANCE_SIGNED_OUT] = json!({KEY: {"kind": "explicit"}});
        std::fs::write(&main_state, serde_json::to_vec(&original).unwrap()).unwrap();
        assert_eq!(seed()[MULTI_INSTANCE_SIGNED_OUT][KEY]["kind"], "explicit");
    }

    #[test]
    fn multi_instance_permissions_prefer_desktop_user_and_workspace_over_shared_workspace() {
        use base64::Engine;
        let main = tempfile::tempdir().unwrap();
        let instance = tempfile::tempdir().unwrap();
        let claims = json!({"https://api.openai.com/auth": {"chatgpt_user_id": "person-b"}});
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        let auth = MAIN_CHATGPT_AUTH.replace("main-id", &format!("e30.{payload}.fixture"));
        std::fs::write(main.path().join("auth.json"), auth).unwrap();
        let id = codex_plus_core::update::sha256_hex(br#"["person-b","acct-main"]"#);
        let owner = format!("electron-owner-atoms:{id}");
        let key = "permission-selection-by-host-id:local";
        let main_state = json!({
            "electron-owner-atoms:acct-main": {key: {"kind": "full-access"}},
            owner.clone(): {key: {"kind": "agent-mode"}},
        });
        std::fs::write(main.path().join(MULTI_INSTANCE_STATE), serde_json::to_vec(&main_state).unwrap()).unwrap();
        seed_multi_instance_state(instance.path(), main.path()).unwrap();
        let state = read_multi_instance_state(instance.path()).unwrap().unwrap();
        assert_eq!(state[MULTI_INSTANCE_SIGNED_OUT][key]["kind"], "agent-mode");
        assert_eq!(state[&owner][key]["kind"], "agent-mode");
        assert!(!state.contains_key("electron-owner-atoms:acct-main"));
    }

    #[test]
    fn multi_instance_inherits_main_permission_selection_once() {
        let main = tempfile::tempdir().unwrap();
        let instance = tempfile::tempdir().unwrap();
        std::fs::write(main.path().join("auth.json"), MAIN_CHATGPT_AUTH).unwrap();
        std::fs::write(
            main.path().join(".codex-global-state.json"),
            serde_json::to_vec(&json!({
                "electron-owner-atoms:acct-main": {
                    "permission-selection-by-host-id:local": { "kind": "full-access" },
                    "preferred-non-full-access-agent-mode-by-host-id": { "local": "guardian-approvals" },
                    "unrelated": 1
                }
            }))
            .unwrap(),
        )
        .unwrap();

        seed_multi_instance_state(instance.path(), main.path()).unwrap();
        let read = || -> Value {
            serde_json::from_slice(&std::fs::read(instance.path().join(".codex-global-state.json")).unwrap()).unwrap()
        };
        let state = read();
        // 同一身份照搬；纯 API 实例的未登录身份也拿到主实例的选择（#3259）。
        for owner in ["electron-owner-atoms:acct-main", "electron-owner-atoms:signed-out"] {
            assert_eq!(state[owner]["permission-selection-by-host-id:local"]["kind"], "full-access", "{owner}");
            assert!(state[owner].get("unrelated").is_none());
        }

        // 实例里改过以后不再被主实例覆盖。
        let mut changed = state.clone();
        changed["electron-owner-atoms:signed-out"]["permission-selection-by-host-id:local"] =
            json!({ "kind": "agent-mode", "agentMode": "guardian-approvals" });
        std::fs::write(instance.path().join(".codex-global-state.json"), serde_json::to_vec(&changed).unwrap()).unwrap();
        seed_multi_instance_state(instance.path(), main.path()).unwrap();
        assert_eq!(
            read()["electron-owner-atoms:signed-out"]["permission-selection-by-host-id:local"]["kind"],
            "agent-mode"
        );
    }

    #[test]
    fn multi_instance_sandbox_failure_keeps_both_files_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut options = CodexMultiInstanceOptions {
            instance_id: "demo".into(),
            disable_windows_sandbox: false,
            chatgpt_compat_enabled: false,
        };
        save_multi_instance_sandbox_options(root, &options).unwrap();
        let original_options = std::fs::read(multi_instance_options_path(root)).unwrap();
        let config = root.join("codex-home/config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        options.disable_windows_sandbox = true;
        let malformed = b"features = true\n";
        std::fs::write(&config, malformed).unwrap();
        assert!(save_multi_instance_sandbox_options(root, &options).is_err());
        assert_eq!(std::fs::read(multi_instance_options_path(root)).unwrap(), original_options);
        assert_eq!(std::fs::read(&config).unwrap(), malformed);
        let invalid = b"api_key = 'fixture-unterminated\n";
        std::fs::write(&config, invalid).unwrap();
        let error = save_multi_instance_sandbox_options(root, &options).unwrap_err();
        assert!(!format!("{error:#}").contains("fixture-unterminated"));
        assert_eq!(std::fs::read(&config).unwrap(), invalid);
        assert_eq!(std::fs::read(multi_instance_options_path(root)).unwrap(), original_options);
        let valid = b"model = 'original'\n[features]\nmemories = true\n";
        std::fs::write(&config, valid).unwrap();
        assert!(save_multi_instance_sandbox_options_with(root, &options, |_, _| {
            let pending = std::fs::read_to_string(&config)?;
            assert!(pending.contains("windows_sandbox_service = false"));
            anyhow::bail!("fixture: publish failed")
        }).is_err());
        assert_eq!(std::fs::read(multi_instance_options_path(root)).unwrap(), original_options);
        assert!(!load_multi_instance_options(root, "demo").unwrap().disable_windows_sandbox);
        assert_eq!(std::fs::read(&config).unwrap(), valid);
        save_multi_instance_sandbox_options(root, &options).unwrap();
        assert!(load_multi_instance_options(root, "demo").unwrap().disable_windows_sandbox);
        assert!(std::fs::read_to_string(&config).unwrap().contains("windows_sandbox_service = false"));
    }

    #[test]
    fn multi_instance_options_keep_local_login_when_sandbox_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let options = CodexMultiInstanceOptions {
            instance_id: "demo".into(),
            disable_windows_sandbox: false,
            chatgpt_compat_enabled: true,
        };
        save_multi_instance_sandbox_options(root, &options).unwrap();

        let mut changed = load_multi_instance_options(root, "demo").unwrap();
        changed.disable_windows_sandbox = true;
        save_multi_instance_sandbox_options(root, &changed).unwrap();
        let reloaded = load_multi_instance_options(root, "demo").unwrap();
        assert!(reloaded.disable_windows_sandbox);
        assert!(reloaded.chatgpt_compat_enabled);

        // 旧版 options.json 没有新字段时仍按关闭处理。
        std::fs::write(
            multi_instance_options_path(root),
            br#"{"instanceId":"demo","disableWindowsSandbox":false}"#,
        )
        .unwrap();
        let legacy = load_multi_instance_options(root, "demo").unwrap();
        assert!(!legacy.chatgpt_compat_enabled);
    }

    #[test]
    fn multi_instance_sandbox_resolves_colliding_legacy_ids_by_full_owner() {
        let base = tempfile::tempdir().unwrap();
        let prefix = format!("ccs-{}", "x".repeat(60));
        let owner = format!("{prefix}-first");
        let other = format!("{prefix}-second");
        let legacy = base.path().join(&prefix);
        let mut instance = ready_multi_instance_fixture(&legacy);
        instance.instance_id = owner.clone();
        save_multi_instance_manifest(&legacy, &instance).unwrap();
        let config = legacy.join("codex-home/config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let original = b"model = 'first'\n";
        std::fs::write(&config, original).unwrap();

        let other_options = CodexMultiInstanceOptions {
            instance_id: other.clone(),
            disable_windows_sandbox: true,
            chatgpt_compat_enabled: false,
        };
        assert_eq!(multi_instance_root_in(base.path(), &owner).unwrap(), legacy);
        let isolated = multi_instance_root_in(base.path(), &other).unwrap();
        assert_ne!(legacy, isolated);
        let exact_prefix = multi_instance_root_in(base.path(), &prefix).unwrap();
        assert_ne!(legacy, exact_prefix);
        assert_ne!(isolated, exact_prefix);
        save_multi_instance_sandbox_options(&exact_prefix, &CodexMultiInstanceOptions {
            instance_id: prefix.clone(),
            disable_windows_sandbox: true,
            chatgpt_compat_enabled: false,
        }).unwrap();
        assert!(save_multi_instance_sandbox_options(&legacy, &other_options).is_err());
        save_multi_instance_sandbox_options(&isolated, &other_options).unwrap();
        assert!(load_multi_instance_options(&isolated, &other).unwrap().disable_windows_sandbox);
        assert!(load_multi_instance_options(&isolated, &owner).is_err());
        assert!(!multi_instance_options_path(&legacy).exists());
        assert_eq!(std::fs::read(&config).unwrap(), original);
        std::fs::rename(&legacy, base.path().join("old-instance")).unwrap();
        assert_eq!(multi_instance_root_in(base.path(), &prefix).unwrap(), exact_prefix);
    }

    #[test]
    fn multi_instance_windows_sandbox_toggle_writes_and_clears_feature_flags() {
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join("config.toml");
        std::fs::write(&config, "model = \"gpt-5.5\"\n\n[features]\nmemories = true\n").unwrap();

        write_multi_instance_sandbox_features(home.path(), true).unwrap();
        let doc = std::fs::read_to_string(&config).unwrap().parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(doc["features"]["experimental_windows_sandbox"].as_bool(), Some(false));
        assert_eq!(doc["features"]["windows_sandbox_service"].as_bool(), Some(false));
        assert_eq!(doc["features"]["memories"].as_bool(), Some(true));
        assert_eq!(doc["model"].as_str(), Some("gpt-5.5"));

        write_multi_instance_sandbox_features(home.path(), false).unwrap();
        let text = std::fs::read_to_string(&config).unwrap();
        assert!(!text.contains("windows_sandbox"), "{text}");
        assert!(text.contains("memories = true"), "{text}");

        // 实例还没建过：恢复时不凭空创建 config.toml。
        let fresh = tempfile::tempdir().unwrap();
        write_multi_instance_sandbox_features(fresh.path(), false).unwrap();
        assert!(!fresh.path().join("config.toml").exists());
    }

    #[test]
    fn multi_instance_removes_mcp_entries_without_transport() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join("config.toml"),
            "[mcp_servers.stitch.http_headers]\nkey = \"redacted\"\n\n[mcp_servers.node_repl]\ncommand = \"node\"\n",
        )
        .unwrap();

        remove_invalid_multi_instance_mcp_servers(temp.path()).unwrap();

        let config = std::fs::read_to_string(temp.path().join("config.toml")).unwrap();
        assert!(!config.contains("stitch"));
        assert!(config.contains("[mcp_servers.node_repl]"));
    }

    #[test]
    fn normalize_settings_before_save_preserves_invalid_legacy_gateway_snapshot_config_contents() {
        // #3930：旧网关快照在 normalize_relay_profile_for_storage 校验失败后，
        // 不能再被公共配置剥离改写 config_contents，否则会破坏 settings.rs 的「未改旧快照放行」比对。
        let legacy_config = "model_reasoning_effort = \"high\"\nmodel_provider = \"custom\"\n[model_providers.custom]\nname = \"custom\"\nbase_url = \"http://127.0.0.1:57321/gw/codex/v1\"\nwire_api = \"responses\"\n";
        let mut settings = BackendSettings::default();
        settings.relay_common_config_contents = "model_reasoning_effort = \"high\"\n".to_string();
        settings.relay_profiles = vec![codex_plus_core::settings::RelayProfile {
            id: "relay-legacy-gw".to_string(),
            name: "系统默认".to_string(),
            relay_mode: codex_plus_core::settings::RelayMode::PureApi,
            upstream_base_url: "http://127.0.0.1:57321/gw/codex/v1".to_string(),
            config_contents: legacy_config.to_string(),
            auth_contents: "{\"OPENAI_API_KEY\":\"cpx_stale\"}".to_string(),
            use_common_config: true,
            ..Default::default()
        }];

        let normalized = normalize_settings_before_save(settings);
        let profile = normalized
            .relay_profiles
            .iter()
            .find(|item| item.id == "relay-legacy-gw")
            .unwrap();
        assert_eq!(
            profile.config_contents, legacy_config,
            "校验失败的旧网关快照应保持原 config_contents 不变"
        );
    }

    #[test]
    fn set_active_tool_succeeds_when_inactive_legacy_gateway_snapshot_exists() {
        // #3930：仅切换侧栏 Agent 时走独立稀疏更新，不被未激活的旧网关快照拦截。
        let _guard = lock_codex_home_for_test();
        let temp = tempfile::tempdir().unwrap();
        let settings_path = temp.path().join("settings.json");
        let legacy_config = "model_provider = \"custom\"\n[model_providers.custom]\nname = \"custom\"\nbase_url = \"http://127.0.0.1:57321/gw/codex/v1\"\nwire_api = \"responses\"\n";
        let raw = json!({
            "activeTool": "claude-desktop",
            "activeRelayId": "healthy",
            "relayProfiles": [
                {
                    "id": "healthy",
                    "name": "正常直连",
                    "upstreamBaseUrl": "https://api.example.com/v1",
                    "protocol": "responses",
                    "relayMode": "pureApi",
                    "apiKeys": [{ "id": "default", "name": "默认", "apiKey": "sk-healthy" }],
                    "activeApiKeyId": "default"
                },
                {
                    "id": "relay-legacy-gw",
                    "name": "系统默认",
                    "upstreamBaseUrl": "http://127.0.0.1:57321/gw/codex/v1",
                    "protocol": "responses",
                    "relayMode": "pureApi",
                    "configContents": legacy_config,
                    "authContents": "{\"OPENAI_API_KEY\":\"cpx_stale_token\"}",
                    "useCommonConfig": true
                }
            ]
        });
        std::fs::write(&settings_path, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();
        let previous =
            codex_plus_core::paths::set_settings_path_for_tests(Some(settings_path.clone()));

        let result = set_active_tool("codex".to_string());
        codex_plus_core::paths::set_settings_path_for_tests(previous);

        assert_eq!(result.status, "ok", "message: {}", result.message);
        assert_eq!(result.payload.settings.active_tool, codex_plus_core::tools::ToolId::Codex);
        let reloaded = SettingsStore::new(settings_path).load().unwrap();
        assert_eq!(reloaded.active_tool, codex_plus_core::tools::ToolId::Codex);
    }
}
