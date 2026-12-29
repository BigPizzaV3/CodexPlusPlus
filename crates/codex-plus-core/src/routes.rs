use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context;
use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};

use crate::models::{DeleteResult, DeleteStatus, ExportResult, ExportStatus, SessionRef};
use crate::settings::{BackendSettings, SettingsStore};
use crate::status::StatusStore;
use crate::user_scripts::UserScriptManager;

pub type UserScriptEvaluator = Arc<dyn Fn(&str, &str) -> anyhow::Result<Value> + Send + Sync>;
pub type DevtoolsOpener = Arc<dyn Fn(&str) -> anyhow::Result<()> + Send + Sync>;

#[derive(Clone)]
pub struct BridgeContext {
    settings: Arc<dyn BridgeSettingsService>,
    runtime: Arc<dyn BridgeRuntimeService>,
    data: Arc<dyn BridgeDataService>,
    helper_port: Option<u16>,
}

impl BridgeContext {
    #[cfg(test)]
    pub(crate) fn with_test_settings(store: SettingsStore, app_dir: PathBuf) -> Self {
        Self::new(
            Arc::new(CoreSettingsService { store, app_dir: Some(app_dir.clone()) }),
            Arc::new(CoreRuntimeService::new(0, StatusStore::new(app_dir.join("status.json")))),
            Arc::new(UnavailableDataService),
        )
    }

    pub fn new(
        settings: Arc<dyn BridgeSettingsService>,
        runtime: Arc<dyn BridgeRuntimeService>,
        data: Arc<dyn BridgeDataService>,
    ) -> Self {
        Self {
            settings,
            runtime,
            data,
            helper_port: None,
        }
    }

    pub fn with_helper_port(mut self, helper_port: u16) -> Self {
        self.helper_port = Some(helper_port);
        self
    }

    pub fn core(runtime: Arc<dyn BridgeRuntimeService>) -> Self {
        Self::core_with_data(runtime, Arc::new(UnavailableDataService))
    }

    pub fn core_with_data(
        runtime: Arc<dyn BridgeRuntimeService>,
        data: Arc<dyn BridgeDataService>,
    ) -> Self {
        Self::new(Arc::new(CoreSettingsService::default()), runtime, data)
    }

    pub fn core_with_data_and_app_dir(
        runtime: Arc<dyn BridgeRuntimeService>,
        data: Arc<dyn BridgeDataService>,
        app_dir: PathBuf,
    ) -> Self {
        Self::new(
            Arc::new(CoreSettingsService::with_app_dir(app_dir)),
            runtime,
            data,
        )
    }
}

#[async_trait]
pub trait BridgeSettingsService: Send + Sync {
    async fn get_settings(&self) -> anyhow::Result<BackendSettings>;
    async fn set_settings(&self, payload: Value) -> anyhow::Result<BackendSettings>;

    async fn usage_history_enabled(&self) -> anyhow::Result<bool> {
        Ok(self.get_settings().await?.usage_history_enabled)
    }

    fn codex_home_dir(&self) -> PathBuf {
        crate::relay_config::default_codex_home_dir()
    }

    async fn codex_app_version(&self) -> anyhow::Result<String> {
        Ok(String::new())
    }

    /// Agent 桌宠图片缓存目录；测试可覆盖成临时目录，避免写进真实状态目录。
    fn agent_pet_cache_dir(&self) -> PathBuf {
        crate::agent_pet::default_cache_dir()
    }

    /// Agent 桌宠自定义音效目录；测试可覆盖成临时目录。
    fn agent_pet_custom_dir(&self) -> PathBuf {
        crate::agent_pet::default_custom_dir()
    }

    fn whale_ledger_path(&self) -> PathBuf {
        // 账本固定在状态目录：迁移设置文件路径后不能跟着换位置，否则余额历史看似清空。
        crate::paths::default_app_state_dir().join("whale-balance.sqlite3")
    }

    fn gateway_store(&self) -> crate::gateway::store::GatewayStore {
        crate::gateway::store::GatewayStore::default()
    }

    /// 有没有启用中的拓展包在清单里声明了这条路由。桌宠 / 大肥鱼的数据路由（图片、音效、用量、余额）
    /// 只在有拓展用它时才干活：Agent 桌宠拓展停用后不联网、不扫会话日志、不查余额。测试可覆盖。
    fn extension_route_declared(&self, route: &str) -> bool {
        cached_route_declared(route)
    }

    /// 该路由是否由指定的启用中、清单有效的拓展包声明。
    /// 公开桥接请求会在这里再次核对清单，不能只依赖 renderer 里可被修改的副本。
    fn extension_route_permission(&self, extension_id: &str, route: &str) -> Option<bool> {
        crate::user_scripts::default_user_script_manager()
            .route_permission_for_extension(extension_id, route)
    }

    /// 虚拟账号（本地 ChatGPT 兼容后端）当前是否实际生效；测试可覆盖。
    fn chatgpt_compat_active(&self) -> bool {
        crate::chatgpt_compat_apply::enabled_for(&self.codex_home_dir())
    }

    /// 虚拟账号的账号级设置存储；测试可覆盖到临时目录。
    fn chatgpt_account_settings_store(
        &self,
    ) -> crate::chatgpt_compat::account_settings::AccountSettingsStore {
        crate::chatgpt_compat::account_settings::store()
    }
}

/// [`BridgeSettingsService::extension_route_declared`] 的默认实现：按默认拓展目录判断，3 秒缓存。
fn cached_route_declared(route: &str) -> bool {
    static CACHE: std::sync::Mutex<Option<(std::time::Instant, std::collections::BTreeMap<String, bool>)>> =
        std::sync::Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.as_ref().is_none_or(|(at, _)| at.elapsed() >= std::time::Duration::from_secs(3)) {
        *cache = Some((std::time::Instant::now(), Default::default()));
    }
    let (_, entries) = cache.as_mut().expect("cache initialized");
    if let Some(value) = entries.get(route) {
        return *value;
    }
    let declared = crate::user_scripts::default_user_script_manager().route_declared(route);
    entries.insert(route.to_string(), declared);
    declared
}

/// 大肥鱼数据路由用的设置：拓展用到了就按「选中大肥鱼」处理，余额接口按请求里带的 `balance`（来自 Agent 桌宠拓展的配置）。
fn whale_settings(mut settings: BackendSettings, payload: &Value) -> BackendSettings {
    settings.agent_pet = crate::settings::AgentPetSettings::whale_widget();
    if let Some(balance) = payload.get("balance").and_then(Value::as_object) {
        if let Some(protocol) = balance.get("protocol").and_then(Value::as_str) {
            settings.codex_app_whale_balance_protocol = match protocol {
                "custom" | "off" => protocol.to_string(),
                _ => "auto".to_string(),
            };
        }
        if let Some(path) = balance.get("path").and_then(Value::as_str) {
            settings.codex_app_whale_balance_path = path.trim().to_string();
        }
        if let Some(field) = balance.get("field").and_then(Value::as_str) {
            settings.codex_app_whale_balance_field = field.trim().to_string();
        }
        if let Some(currency) = balance.get("currency").and_then(Value::as_str) {
            settings.codex_app_whale_balance_currency = currency.trim().to_ascii_uppercase();
        }
        if let Some(scale) = balance.get("scale").and_then(Value::as_f64).filter(|scale| scale.is_finite() && *scale > 0.0) {
            settings.codex_app_whale_balance_scale = scale;
        }
    }
    settings
}


// 移走拓展目录、更新内置开关都可能先于配置落盘；即使落盘失败也要按现状同步钩子。
fn finish_script_change(
    manager: &UserScriptManager,
    result: anyhow::Result<crate::user_scripts::UserScriptConfig>,
    sync: impl FnOnce(&UserScriptManager) -> Value,
) -> anyhow::Result<Value> {
    let report = sync(manager);
    result?;
    crate::user_scripts::notify_user_scripts_changed(false);
    Ok(script_sync_response(manager.inventory()?, &report, "拓展变更已保存"))
}

fn script_sync_response(mut result: Value, report: &Value, action: &str) -> Value {
    if let Some(error) = report["error"].as_str() {
        result["status"] = json!("warning");
        result["sync_error"] = json!(error);
        result["error"] = json!(error);
        result["message"] = json!(format!("{action}，资源同步未完成：{error}。修复后请热重载拓展重试。"));
    }
    result
}

fn saved_extension_config(manager: &UserScriptManager, config: Value) -> Value {
    let report = crate::extension_hooks::sync_default(manager);
    script_sync_response(json!({"status": "ok", "config": config}), &report, "拓展配置已保存")
}

#[async_trait]
pub trait BridgeRuntimeService: Send + Sync {
    fn user_script_manager(&self) -> anyhow::Result<&UserScriptManager> {
        anyhow::bail!("当前运行时未连接拓展管理器")
    }
    async fn user_script_inventory(&self) -> anyhow::Result<Value>;
    async fn user_script_inventory_with_runtime_status(
        &self,
        _payload: Value,
    ) -> anyhow::Result<Value> {
        self.user_script_inventory().await
    }
    async fn set_user_scripts_enabled(&self, enabled: bool) -> anyhow::Result<Value> {
        let manager = self.user_script_manager()?;
        let result = manager.set_global_enabled(enabled);
        finish_script_change(manager, result, crate::extension_hooks::sync_default)
    }
    async fn set_user_script_enabled(&self, key: String, enabled: bool) -> anyhow::Result<Value> {
        let manager = self.user_script_manager()?;
        let result = manager.set_script_enabled(&key, enabled);
        finish_script_change(manager, result, crate::extension_hooks::sync_default)
    }
    async fn delete_user_script(&self, key: String) -> anyhow::Result<Value> {
        let manager = self.user_script_manager()?;
        let result = manager.delete_user_script(&key);
        finish_script_change(manager, result, crate::extension_hooks::sync_default)
    }
    /// 保存一个拓展包的配置（Codex 里「拓展」详情页的设置面板用），回 `{status, config}`，config 是生效配置。
    async fn set_extension_config(&self, key: String, values: serde_json::Map<String, Value>) -> anyhow::Result<Value> {
        let manager = self.user_script_manager()?;
        let config = manager.set_extension_config(&key, &values)?;
        Ok(saved_extension_config(manager, config))
    }
    /// 同上，但只覆盖给出的项、其余已存的值保留。拓展自己调的 `saveConfig(values)` 走这个：
    /// 拓展常常只传改动的那一项，整份替换会把别的项（含密钥）悄悄打回默认值。
    async fn merge_extension_config(&self, key: String, values: serde_json::Map<String, Value>) -> anyhow::Result<Value> {
        let manager = self.user_script_manager()?;
        let config = manager.update_extension_config(&key, &values)?;
        Ok(saved_extension_config(manager, config))
    }
    /// 拓展的 README（Codex 里「拓展」详情页的「细节」页签用），见 [`crate::user_scripts::UserScriptManager::extension_readme`]。
    async fn extension_readme(&self, key: String) -> anyhow::Result<Value> {
        self.user_script_manager()?.extension_readme(&key)
    }
    async fn reload_user_scripts(&self) -> anyhow::Result<Value>;
    async fn load_user_scripts(&self) -> anyhow::Result<Value> {
        self.user_script_inventory().await
    }
    /// 列出拓展可注入的 Codex 页面。默认关闭，具体 runtime 再接 CDP。
    async fn cdp_targets(&self) -> anyhow::Result<Value> {
        anyhow::bail!("CDP targets are unavailable")
    }
    /// 在指定 Codex 页面执行表达式。默认关闭。
    async fn cdp_evaluate(&self, _payload: Value) -> anyhow::Result<Value> {
        anyhow::bail!("CDP evaluate is unavailable")
    }
    /// 按需开启 app-server 客户端捕获（拓展的 codex/request 中间件需要）。默认不可用。
    async fn request_app_server_client_capture(&self) -> anyhow::Result<Value> {
        anyhow::bail!("app-server client capture is unavailable")
    }
    async fn set_thread_goal_in_owner(&self, _payload: Value) -> anyhow::Result<Value> {
        anyhow::bail!("会话目标转发暂不可用")
    }
    /// 拉市场清单，并合并本地已安装状态。
    async fn script_market_list(&self) -> anyhow::Result<Value> {
        anyhow::bail!("script market is unavailable")
    }
    /// 按 id 从市场安装脚本。
    async fn script_market_install(&self, _payload: Value) -> anyhow::Result<Value> {
        anyhow::bail!("script market is unavailable")
    }
    /// 精选 / 官方拓展包的安装步骤（prepare / install / discard）。
    async fn script_market_package(&self, _action: &str, _payload: Value) -> anyhow::Result<Value> {
        anyhow::bail!("script market is unavailable")
    }
    /// 独立插件市场只读取索引，安装时才获取目标插件。
    async fn plugin_market_list(&self, payload: Value) -> anyhow::Result<Value> {
        crate::plugin_market::list_plugins(
            &crate::codex_home::default_codex_home_dir(),
            payload
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("public"),
            payload
                .get("refresh")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
        .await
    }
    async fn plugin_market_install(&self, payload: Value) -> anyhow::Result<Value> {
        crate::plugin_market::install_plugin(
            &crate::codex_home::default_codex_home_dir(),
            payload
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("public"),
            payload
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
        .await
    }
    async fn plugin_market_install_status(&self, payload: Value) -> anyhow::Result<Value> {
        crate::plugin_market::install_status(
            &crate::codex_home::default_codex_home_dir(),
            payload
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("public"),
            payload
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
    }
    /// 注入层适配原生插件页面的列表、详情与安装协议。
    async fn plugin_market_native(&self, payload: Value) -> anyhow::Result<Value> {
        crate::plugin_market::native_request(
            &crate::codex_home::default_codex_home_dir(),
            payload
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            payload.get("params").cloned().unwrap_or_else(|| json!({})),
        )
        .await
    }
    async fn open_devtools(&self) -> anyhow::Result<Value>;
    async fn open_manager(&self, payload: Value) -> anyhow::Result<Value>;
    async fn open_transient_manager(&self, payload: Value) -> anyhow::Result<Value> {
        self.open_manager(payload).await
    }
    async fn backend_status(&self) -> anyhow::Result<Value>;
    async fn codex_model_catalog(&self) -> anyhow::Result<Value>;
    async fn ads(&self) -> anyhow::Result<Value>;
}

#[async_trait]
pub trait BridgeDataService: Send + Sync {
    async fn whale_history(&self, _payload: Value) -> anyhow::Result<Value> {
        Ok(json!({"status":"unavailable","message":"本机用量统计暂不可用"}))
    }
    async fn delete(&self, session: SessionRef) -> anyhow::Result<DeleteResult>;
    async fn undo(&self, undo_token: String) -> anyhow::Result<DeleteResult>;
    async fn export_markdown(&self, session: SessionRef) -> anyhow::Result<ExportResult>;
    /// Codex 设置页「会话维护」：立即检查一次会话索引，补回可从 rollout 确认的缺失消息。
    /// 和管理器「会话 → 修复会话索引」同一套实现；修复本身带文件锁，和启动时 / 定时的自动检查不会撞上。
    async fn repair_session_index(&self) -> anyhow::Result<Value> {
        Ok(json!({"status": "unavailable", "message": "会话索引修复暂不可用"}))
    }
    /// 最近一次会话索引修复报告（含历史轮次补载状态），没修过时 `report` 为 null。
    async fn session_index_repair_report(&self) -> anyhow::Result<Value> {
        Ok(json!({"status": "unavailable", "message": "会话索引修复报告暂不可用"}))
    }
    async fn thread_usage_history(&self, session: SessionRef) -> anyhow::Result<Value>;
    /// Codex 输入框下方状态栏的轻量用量快照：只给最近的 token 事件，不返回全量历史。
    /// 内置状态栏和拓展（路由白名单里的只读项）共用。
    async fn thread_usage_live(&self, _session: SessionRef) -> anyhow::Result<Value> {
        Ok(json!({"status": "unavailable", "message": "本机用量快照暂不可用", "events": []}))
    }
    /// 向本机拓展提供只读用量历史，与状态栏和 Gateway 计费分离。
    async fn usage_history(&self, _query: Value) -> anyhow::Result<Value> {
        Ok(json!({
            "status": "unavailable",
            "complete": false,
            "message": "结构化用量历史服务未接入",
        }))
    }
    /// 本机工具分类元数据，不读取原会话正文。
    async fn usage_executions(&self, _query: Value) -> anyhow::Result<Value> {
        Ok(json!({"status":"unavailable","complete":false}))
    }
    /// 按调用读取已索引的本机工具原文，不接受路径或 URL。
    async fn usage_execution_detail(&self, _query: Value) -> anyhow::Result<Value> {
        Ok(json!({"status":"unavailable"}))
    }
    /// 独立消费者封存，不是原生账单或归属验证，不参与 usage_history。
    async fn usage_archive(&self, _request: Value) -> anyhow::Result<Value> {
        Ok(json!({"status":"unavailable","code":"archive-unavailable"}))
    }
    async fn usage_history_storage_info(&self) -> anyhow::Result<Value> {
        Ok(json!({"status": "unavailable"}))
    }
    /// 关闭查询时释放本进程的只读缓存，默认实现兼容其他数据服务。
    async fn clear_usage_history(&self) {}
    /// 只有用户明确关闭记录时才释放等待授权的日志保护。
    async fn disable_usage_history(&self) {
        self.clear_usage_history().await;
    }
    async fn whale_session(&self, _session: SessionRef) -> anyhow::Result<Value> {
        Ok(json!({"status": "unavailable", "message": "当前后端暂不支持会话用量摘要"}))
    }
    async fn find_archived_thread_by_title(
        &self,
        title: String,
    ) -> anyhow::Result<Option<SessionRef>>;
    async fn recover_remote_control_session(&self, _thread_id: String) -> anyhow::Result<Value> {
        anyhow::bail!("Remote Control session recovery is unavailable")
    }
    async fn prepare_thread_provider(&self, _request: Value) -> anyhow::Result<Value> {
        Ok(json!({"status": "unavailable", "changed": false, "message": "Thread provider preparation is unavailable"}))
    }
}

/// 拓展脚本在独立 Codex 页面（例如宠物 overlay）执行表达式。
/// 只走 Runtime.evaluate，且必须指定 kind 或 target_id，避免误打到管理页。
pub const EXTENSION_CDP_EXPRESSION_MAX_BYTES: usize = 256 * 1024;

fn nonempty_payload_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub async fn evaluate_extension_cdp(debug_port: u16, payload: &Value) -> anyhow::Result<Value> {
    let expression = nonempty_payload_str(payload, "expression")
        .ok_or_else(|| anyhow::anyhow!("expression 不能为空"))?;
    if expression.len() > EXTENSION_CDP_EXPRESSION_MAX_BYTES {
        anyhow::bail!(
            "expression 超过 {} 字节上限",
            EXTENSION_CDP_EXPRESSION_MAX_BYTES
        );
    }
    let target_id = nonempty_payload_str(payload, "target_id")
        .or_else(|| nonempty_payload_str(payload, "targetId"));
    let kind = nonempty_payload_str(payload, "kind");
    let targets = crate::cdp::list_targets(debug_port).await?;
    let selected = crate::cdp::select_extension_cdp_targets(&targets, target_id, kind)?;
    let mut results = Vec::new();
    for target in selected {
        let websocket = target
            .web_socket_debugger_url
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("CDP 页面没有 WebSocket URL"))?;
        let result = match crate::bridge::evaluate_script_return_by_value(websocket, expression)
            .await
        {
            Ok(response) => json!({
                "id": target.id,
                "ok": true,
                "value": response.pointer("/result/result/value").cloned().unwrap_or(Value::Null),
            }),
            Err(error) => json!({
                "id": target.id,
                "ok": false,
                "error": error.to_string(),
            }),
        };
        results.push(result);
    }
    Ok(json!({ "status": "ok", "results": results }))
}

/// 宿主路由返回的 future。
pub type HostRouteFuture = std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<Value>> + Send>>;
/// 宿主（管理器进程）登记的桥接路由处理函数，入参是页面传来的整份 payload。
pub type HostRouteHandler = Arc<dyn Fn(Value) -> HostRouteFuture + Send + Sync>;

/// 宿主登记的桥接路由。实现依赖管理器里的状态（Skills、托管 MCP 事务、gh 发布），core 拿不到，
/// 只负责分发：管理器启动时登记，桥接收到同名路径就交给它；没登记（独立 helper、测试）时按未知路径处理。
static HOST_ROUTES: std::sync::RwLock<std::collections::BTreeMap<String, HostRouteHandler>> =
    std::sync::RwLock::new(std::collections::BTreeMap::new());

/// 登记（或替换）一条宿主路由。
pub fn register_host_route(path: &str, handler: HostRouteHandler) {
    HOST_ROUTES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(path.to_string(), handler);
}

fn host_route(path: &str) -> Option<HostRouteHandler> {
    HOST_ROUTES
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(path)
        .cloned()
}

fn local_helper_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(2)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

async fn fetch_proxy_status(
    helper_port: u16,
    resident_port: Option<u16>,
) -> anyhow::Result<Value> {
    // 桥接与常驻 helper 在同一进程内时直接读内存快照，省去回环 HTTP 与序列化唤醒 helper 线程。
    if resident_port == Some(helper_port) {
        return Ok(crate::request_log::proxy_status_snapshot());
    }
    match local_helper_client()
        .post(format!("http://127.0.0.1:{helper_port}/proxy-status"))
        .json(&serde_json::json!({}))
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
    {
        Ok(response) => crate::http_client::read_response_json_limited(response, 1024 * 1024)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string())),
        Err(error) => Ok(serde_json::json!({
            "status": "failed",
            "message": error.to_string()
        })),
    }
}

pub async fn handle_bridge_request(
    ctx: BridgeContext,
    path: &str,
    mut payload: Value,
) -> serde_json::Value {
    let bridge_kind = payload
        .as_object_mut()
        .and_then(|object| object.remove("__codexPlusBridgeKind"))
        .and_then(|value| value.as_str().map(str::to_owned));
    let extension_id = payload
        .as_object_mut()
        .and_then(|object| object.remove("__codexPlusExtensionId"))
        .and_then(|value| {
            value
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        });
    let _ = payload
        .as_object_mut()
        .and_then(|object| object.remove("__codexPlusExtensionManifest"));
    if bridge_kind.as_deref() == Some("extension") {
        let Some(extension_id) = extension_id.as_deref() else {
            return json!({ "status": "failed", "message": "拓展桥接请求缺少扩展身份" });
        };
        if !extension_route_is_public(path) {
            return json!({ "status": "failed", "message": "该路由未开放给拓展" });
        }
        if ctx
            .settings
            .extension_route_permission(extension_id, path)
            .is_some_and(|allowed| !allowed)
        {
            return json!({ "status": "failed", "message": "拓展未在清单 permissions.routes 里声明该路由" });
        }
    }
    let started = Instant::now();
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "bridge.request",
        json!({
            "path": path,
            "payload_keys": payload
                .as_object()
                .map(|object| object.keys().cloned().collect::<Vec<_>>())
                .unwrap_or_default()
        }),
    );
    let result = match path {
        "/settings/get" => settings_value(&ctx, ctx.settings.get_settings().await).await,
        "/gateway/connection-generation" => match ctx.settings.get_settings().await {
            Ok(settings) => {
                let active = settings.relay_profiles_enabled
                    && settings.active_relay_id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID;
                if active {
                    crate::gateway::connection_generation::read(&ctx.settings.codex_home_dir())
                        .map(|generation| json!({ "status": "ok", "active": true, "generation": generation }))
                } else {
                    Ok(json!({ "status": "ok", "active": false, "generation": "" }))
                }
            }
            Err(error) => Err(error),
        },
        // 只读：额度恢复后自动继续用的额度可用性查询，不开放给第三方拓展白名单，不泄露凭据或地址。
        "/quota/availability" => match ctx.settings.get_settings().await {
            Ok(settings) => {
                let model = payload
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or_default();
                let availability = crate::gateway::quota::check_codex_quota_availability(
                    &settings,
                    &ctx.settings.gateway_store(),
                    ctx.settings.chatgpt_compat_active(),
                    model,
                )
                .await;
                Ok(json!({
                    "status": "ok",
                    "source": availability.source,
                    "state": availability.state,
                    "observedAtMs": availability.observed_at_ms,
                    "resetAtMs": availability.reset_at_ms,
                }))
            }
            Err(_) => Ok(json!({
                "status": "ok",
                "source": "relay",
                "state": "unknown",
                "observedAtMs": null,
                "resetAtMs": null,
            })),
        },
        "/dictation/status" => ctx.settings.get_settings().await.map(|settings| {
            let effective = crate::dictation::effective_settings(&settings);
            let mut status = crate::dictation::public_status(&effective);
            if effective.enabled {
                status["helperToken"] = json!(crate::dictation::helper_token());
                status["serviceRevision"] = json!(crate::dictation::service_revision(&effective));
            }
            status
        }),
        "/dictation/transcribe" => match ctx.settings.get_settings().await {
            Ok(settings) => crate::dictation::transcribe_bridge(
                &crate::dictation::effective_settings(&settings),
                &payload,
            )
            .await
            .map_err(anyhow::Error::from),
            Err(_) => Err(anyhow::anyhow!("无法读取语音设置")),
        },
        "/dictation/cancel" => {
            crate::dictation::cancel_bridge(&payload).map_err(anyhow::Error::from)
        }
        // Codex 设置页「语音输入」一节（46-service-settings.js）。都不在拓展路由白名单里。
        // 本地模型状态只读缓存与下载任务，不触发下载。
        "/dictation/local-model/status" => Ok(crate::dictation::local_model_status()),
        // 下载约 229 MiB，桥接请求等不了这么久：放到后台跑，页面轮询上面的状态看进度。
        "/dictation/local-model/download" => Ok(start_local_dictation_model_download()),
        "/dictation/global-hotkey" => {
            serde_json::to_value(crate::global_dictation::load_config()).map_err(anyhow::Error::from)
        }
        "/dictation/global-hotkey/set" => global_dictation_hotkey_set_value(&payload),
        // Codex 设置页「原生 Edge / Chrome 请求标识兼容」下面的只读状态（以前在管理器里）。
        // 补丁状态要读文件，放到阻塞线程池；连接检测本身是异步的。
        "/native-browser/status" => {
            let compatibility =
                tokio::task::spawn_blocking(crate::native_browser::read_status)
                    .await
                    .unwrap_or_else(|_| crate::native_browser::BrowserStatus {
                        state: "unavailable".into(),
                        detail: String::new(),
                    });
            let connection = crate::native_browser_connection::check_connection().await;
            Ok(json!({ "compatibility": compatibility, "connection": connection }))
        }
        "/settings/set" => {
            let result = ctx.settings.set_settings(payload.clone()).await;
            if let Ok(settings) = &result
                && !settings.usage_history_enabled
            {
                if payload.get("usageHistoryEnabled") == Some(&Value::Bool(false)) {
                    ctx.data.disable_usage_history().await;
                } else {
                    ctx.data.clear_usage_history().await;
                }
            }
            // Codex 设置页改了设置：通知管理器重新读取，两边开关保持一致。
            if result.is_ok() {
                crate::settings::notify_external_settings_change();
            }
            settings_value(&ctx, result).await
        }
        // 只读：设置项清单（标题、说明、分组等），注入页据此生成设置行。
        "/settings/catalog" => crate::settings_catalog::enhancement_settings_catalog(),
        "/settings/usage-history-storage" => ctx.data.usage_history_storage_info().await,
        // Feature Lab 读写虚拟账号推理强度可见性（model_picker_reasoning_effort_visibility）；不放进拓展路由白名单。
        "/chatgpt-compat/reasoning-effort-visibility/get" => match ctx.settings.get_settings().await {
            Ok(settings) => {
                let active = settings.chatgpt_compat_enabled && ctx.settings.chatgpt_compat_active();
                let store = ctx.settings.chatgpt_account_settings_store();
                let visibility = crate::chatgpt_compat::account_settings::effective_reasoning_effort_visibility(
                    crate::chatgpt_compat::settings_user_baseline_body(),
                    &store,
                );
                Ok(json!({
                    "status": "ok",
                    "active": active,
                    "visibility": visibility,
                }))
            }
            Err(error) => Err(error),
        },
        "/chatgpt-compat/reasoning-effort-visibility/set" => match ctx.settings.get_settings().await {
            Ok(settings) => {
                let active = settings.chatgpt_compat_enabled && ctx.settings.chatgpt_compat_active();
                if !active {
                    Err(anyhow::anyhow!("当前未开启「解锁更多入口」，无法写入账号推理偏好"))
                } else {
                    let store = ctx.settings.chatgpt_account_settings_store();
                    let baseline = crate::chatgpt_compat::settings_user_baseline_body();
                    let visibility = if payload.get("reset") == Some(&Value::Bool(true)) {
                        crate::chatgpt_compat::account_settings::reset_reasoning_effort_visibility(
                            baseline, &store,
                        )
                    } else if let Some(patch) = payload.get("patch").and_then(Value::as_object) {
                        crate::chatgpt_compat::account_settings::patch_reasoning_effort_visibility(
                            patch, baseline, &store,
                        )
                    } else {
                        Err(anyhow::anyhow!("缺少 patch 参数"))
                    };
                    visibility.map(|visibility| {
                        json!({
                            "status": "ok",
                            "active": true,
                            "visibility": visibility,
                        })
                    })
                }
            }
            Err(error) => Err(error),
        },
        // 只读：Codex 自定义 prompt（<CODEX_HOME>/prompts/*.md），给「prompt 参数展开」发送前展开占位符。
        "/custom-prompts/list" => Ok(json!({
            "status": "ok",
            "prompts": crate::custom_prompts::list_custom_prompts(&crate::codex_home::default_codex_home_dir()),
        })),
        // Codex++ 设置页「Hooks 编辑器」（96-hooks-editor.js）。不在拓展路由白名单里：能写 hooks.json、能执行命令。
        "/hooks/files" => {
            let payload = payload.clone();
            let home = crate::codex_home::default_codex_home_dir();
            tokio::task::spawn_blocking(move || crate::hooks_editor::list_files(&home, &payload))
                .await
                .map_err(anyhow::Error::from)
        }
        "/hooks/file/write" => {
            let payload = payload.clone();
            let home = crate::codex_home::default_codex_home_dir();
            tokio::task::spawn_blocking(move || crate::hooks_editor::write_file(&home, &payload))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result)
        }
        "/hooks/test-run" => {
            crate::hooks_editor::test_run(&crate::codex_home::default_codex_home_dir(), &payload).await
        }
        // Codex++ 设置页「上下文与子代理」（96-context-tuning.js）：把压缩 / 精简系统提示等键同步进通用配置。
        // 不在拓展路由白名单里：会改 Codex++ 设置。
        "/session-tuning/read" => tokio::task::spawn_blocking(|| {
            crate::session_tuning::read(&crate::settings::SettingsStore::default())
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result),
        "/session-tuning/write" => {
            let payload = payload.clone();
            tokio::task::spawn_blocking(move || {
                crate::session_tuning::write(&crate::settings::SettingsStore::default(), &payload)
            })
            .await
            .map_err(anyhow::Error::from)
            .and_then(|result| result)
        }
        // Codex 页面里的「供应商」页（43-provider-page.js）。不在拓展路由白名单里：会改供应商、带 Key。
        "/providers/list" => crate::provider_page::route_list(),
        // 保存 / 切换走管理器的同步命令（文件锁、live 文件读写），放到阻塞线程池里跑。
        "/providers/commit" => {
            let payload = payload.clone();
            tokio::task::spawn_blocking(move || crate::provider_page::route_commit(&payload))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result)
        }
        // 网关共享供应商：分发到管理器的网关命令（同步命令里有文件锁、可能联网），放到阻塞线程池。
        "/providers/gateway" => {
            let payload = payload.clone();
            tokio::task::spawn_blocking(move || crate::provider_page::route_gateway(&payload))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result)
        }
        // Codex 页面里的「远程控制」页（46-remote-control-page.js）。不在拓展路由白名单里：能开关服务、管理设备。
        // 启停要等监听线程就绪，放到阻塞线程池里跑。
        "/remote-control" => {
            if let Some(handler) = host_route(path) {
                handler(payload.clone()).await
            } else {
                let payload = payload.clone();
                tokio::task::spawn_blocking(move || crate::remote_control::bridge_route(&payload))
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|result| result)
            }
        }
        // 同一页里的「钉钉与飞书通知」。不在拓展路由白名单里：能改机器人 Webhook、开关推送。
        "/remote-control/robots" => {
            if let Some(handler) = host_route(path) {
                handler(payload.clone()).await
            } else {
                crate::remote_control::robots_bridge_route(&payload).await
            }
        }
        // Codex 页面里的「微信连接」页（45-weixin-connect-page.js）。不在拓展路由白名单里：能扫码登录、启停连接、改微信设置。
        // 扫码会话和运行中的连接都在管理器进程内存里，由管理器启动时登记成宿主路由（与它的 Tauri 命令共用实现）；
        // bridge 不在管理器进程里时没有登记，照实提示，而不是报「未知路径」。
        crate::connect::page::BRIDGE_ROUTE => match host_route(path) {
            Some(handler) => handler(payload.clone()).await,
            None => Err(anyhow::anyhow!(
                "Codex++ 管理器未运行，暂时不能在 Codex 里操作微信连接；请先打开 Codex++。"
            )),
        },
        // Codex 页面里的「任务面板」（47-task-board-page.js）。不在拓展路由白名单里：能新建、改、删任务文件。
        "/task-board" => {
            let payload = payload.clone();
            tokio::task::spawn_blocking(move || crate::task_board::bridge_route(&payload))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result)
        }
        "/providers/test" => crate::provider_page::route_test(&payload).await,
        "/providers/models" => crate::provider_page::route_models(&payload).await,
        // 开放给拓展的设置只读子集：当前供应商的名称、模式、模型与上下文窗口。整份设置（/settings/get）仍不开放。
        "/settings/public" => match ctx.settings.get_settings().await {
            Ok(settings) => {
                let codex_app_version = ctx.settings.codex_app_version().await.unwrap_or_default();
                Ok(public_settings_value(&settings, codex_app_version))
            }
            Err(error) => Err(error),
        },
        // 供应商配置价只读投影；读取失败仍返回失败，但不向页面暴露状态文件路径。
        "/provider-prices/public" => ctx.settings.gateway_store().load()
            .map(|gateway| crate::extension_manager_data::gateway_provider_prices(&gateway))
            .map_err(|_| anyhow::anyhow!("无法读取供应商配置价")),
        "/user-scripts/list" => {
            ctx.runtime
                .user_script_inventory_with_runtime_status(payload.clone())
                .await
        }
        "/user-scripts/set-enabled" => {
            let enabled = payload
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            ctx.runtime.set_user_scripts_enabled(enabled).await
        }
        "/user-scripts/set-script-enabled" => {
            let key = payload
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let enabled = payload
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            ctx.runtime.set_user_script_enabled(key, enabled).await
        }
        "/user-scripts/delete" => {
            let key = payload
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            ctx.runtime.delete_user_script(key).await
        }
        // Codex++ 内部用：「拓展」详情页里拓展自己的设置面板保存配置。只写这一个拓展清单里声明过的配置项，
        // 不进拓展路由白名单（拓展经 ctx.registerSettingsPanel 拿到的 saveConfig 只能存它自己的）。
        "/user-scripts/set-config" => {
            let key = payload.get("key").and_then(Value::as_str).unwrap_or_default().trim().to_string();
            let values = payload.get("values").and_then(Value::as_object).cloned().unwrap_or_default();
            if key.is_empty() {
                Ok(json!({ "status": "failed", "message": "拓展 key 不能为空" }))
            } else {
                // merge：拓展自己的设置面板和通用表单逐项保存时只覆盖给出的项。
                let saved = if payload.get("merge").and_then(Value::as_bool).unwrap_or(false) {
                    ctx.runtime.merge_extension_config(key, values).await
                } else {
                    ctx.runtime.set_extension_config(key, values).await
                };
                match saved {
                    Ok(value) => {
                        crate::user_scripts::notify_user_scripts_changed(false);
                        Ok(value)
                    }
                    Err(error) => Ok(json!({ "status": "failed", "message": format!("{error:#}") })),
                }
            }
        }
        // Codex++ 内部用：「拓展」详情页「细节」页签读拓展的 README。只读，不进拓展路由白名单。
        "/user-scripts/readme" => {
            let key = payload.get("key").and_then(Value::as_str).unwrap_or_default().trim().to_string();
            if key.is_empty() {
                Ok(json!({ "status": "failed", "message": "拓展 key 不能为空" }))
            } else {
                match ctx.runtime.extension_readme(key).await {
                    Ok(value) => Ok(value),
                    Err(error) => Ok(json!({ "status": "failed", "message": format!("{error:#}") })),
                }
            }
        }
        "/user-scripts/load" => {
            let result = ctx.runtime.load_user_scripts().await;
            if result.as_ref().is_ok_and(|inventory| inventory["initial_ran"] == true) {
                crate::user_scripts::notify_user_scripts_changed(false);
            }
            result
        }
        "/user-scripts/reload" => {
            // 启停、安装与卸载都在重载前落盘；即使重载失败，管理器也要重新读取实际状态。
            let result = ctx.runtime.reload_user_scripts().await;
            crate::user_scripts::notify_user_scripts_changed(false);
            match result {
                Err(error) if error.is::<crate::user_scripts::ReloadOutcomeUnknown>() => {
                    Ok(json!({ "status": "unknown", "message": error.to_string() }))
                }
                result => result,
            }
        }
        "/cdp/targets" => ctx.runtime.cdp_targets().await,
        "/cdp/evaluate" => ctx.runtime.cdp_evaluate(payload.clone()).await,
        // 系统鼠标位置：拓展写「桌宠跟随鼠标」这类功能用（页面里拿不到窗口外的鼠标）。只读。
        "/system/cursor-position" => crate::launcher::cursor_position()
            .map(|(x, y)| json!({ "status": "ok", "x": x, "y": y })),
        // Codex++ 内部用：拓展要改写发往 app-server 的请求时补开客户端捕获。不进拓展路由白名单。
        "/extensions/request-capture" => ctx.runtime.request_app_server_client_capture().await,
        // 拓展常驻后台：页面侧 ctx.backend 用。进程由处理桥接的这个进程托管，与具体运行时无关。
        "/extensions/backend/call" => crate::extension_backend::route_call(&payload).await,
        "/extensions/backend/events" => crate::extension_backend::route_events(&payload).await,
        "/extensions/backend/stop" => crate::extension_backend::route_stop(&payload).await,
        "/extensions/services/call" => crate::extension_backend::route_service_call(&payload).await,
        // 拓展自己调模型（ctx.llm）：经协议代理用当前供应商，不跑拓展网关中间件。
        "/extensions/llm/complete" => crate::extension_llm::route_complete(&payload).await,
        "/extensions/llm/models" => crate::extension_llm::route_models(),
        "/extensions/history" => {
            let payload = payload.clone();
            tokio::task::spawn_blocking(move || crate::extension_history::route(&payload))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result)
        }
        "/thread-goal/set-in-owner" => Ok(match ctx.settings.get_settings().await {
            Ok(settings) if settings.enhancements_enabled => thread_goal_result_value(
                ctx.runtime.set_thread_goal_in_owner(payload.clone()).await,
            ),
            Ok(_) => crate::native_thread_goal::GoalForwardError::EnhancementsDisabled.response(),
            Err(_) => crate::native_thread_goal::GoalForwardError::ForwardFailed.response(),
        }),
        "/devtools/open" => ctx.runtime.open_devtools().await,
        "/manager/open" => ctx.runtime.open_manager(payload.clone()).await,
        "/manager/open-transient" => ctx.runtime.open_transient_manager(payload.clone()).await,
        "/backend/status" => {
            let status = ctx.runtime.backend_status().await;
            let settings = ctx.settings.get_settings().await;
            let home = ctx.settings.codex_home_dir();
            let is_multi_instance = std::env::var_os("CODEX_PLUS_MULTI_INSTANCE").as_deref()
                == Some(std::ffi::OsStr::new("1"));
            tokio::task::spawn_blocking(move || {
                backend_status_value(status, settings, &home, is_multi_instance)
            })
            .await
            .map_err(anyhow::Error::from)
            .and_then(std::convert::identity)
        }
        "/codex-model-catalog" | "/codex-config-model" => ctx.runtime.codex_model_catalog().await,
        // 开放给拓展的模型目录：只给模型列表与每模型元数据（含上下文窗口），去掉来源地址、config 路径。
        "/model-catalog/public" => ctx.runtime.codex_model_catalog().await.map(public_model_catalog_value),
        "/diagnostics/log" => diagnostic_log_value(payload.clone()),
        "/llm-proxy" => llm_proxy_value(payload.clone()).await,
        "/ads" => ctx.runtime.ads().await,
        "/script-market/list" => ctx.runtime.script_market_list().await,
        "/script-market/install" => ctx.runtime.script_market_install(payload.clone()).await,
        // 精选 / 官方拓展包：prepare（下载校验、返回权限）→ install（用户确认后放进拓展目录）/ discard。
        "/script-market/package/prepare" => ctx.runtime.script_market_package("prepare", payload.clone()).await,
        "/script-market/package/install" => ctx.runtime.script_market_package("install", payload.clone()).await,
        "/script-market/package/discard" => ctx.runtime.script_market_package("discard", payload.clone()).await,
        "/plugin-market/list" => ctx.runtime.plugin_market_list(payload.clone()).await,
        "/plugin-market/install" => ctx.runtime.plugin_market_install(payload.clone()).await,
        "/plugin-market/install-status" => {
            ctx.runtime
                .plugin_market_install_status(payload.clone())
                .await
        }
        "/plugin-market/native" => ctx.runtime.plugin_market_native(payload.clone()).await,
        "/stepwise/settings" => stepwise_settings_value(ctx.settings.get_settings().await),
        "/stepwise/generate" => {
            stepwise_generate_value(ctx.settings.get_settings().await, payload.clone()).await
        }
        "/stepwise/test" => {
            stepwise_test_value(ctx.settings.get_settings().await, payload.clone()).await
        }
        "/prompt/enhance" => match ctx.settings.get_settings().await {
            Ok(settings) => {
                let prompt = payload.get("prompt").and_then(Value::as_str).unwrap_or_default().to_string();
                let locale = payload.get("locale").and_then(Value::as_str).unwrap_or_default().to_string();
                match crate::stepwise::enhance_prompt(&prompt, &locale, &settings).await {
                    Ok(value) => Ok(value),
                    Err(error) => Ok(json!({ "status": "failed", "message": error.to_string() })),
                }
            }
            Err(error) => Err(error),
        },
        "/skills/quick-list" => Ok(quick_list_skills_value()),
        "/delete" => {
            let session = session_from_payload(&payload);
            match session.require_local_delete() {
                Ok(()) => result_value(ctx.data.delete(session).await),
                Err(error) => Err(error),
            }
        }
        "/undo" => {
            let undo_token = payload
                .get("undo_token")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            result_value(ctx.data.undo(undo_token).await)
        }
        // 会话维护（Codex 设置页「会话」分组）：会改会话库，只给内置页面用，不在拓展白名单里。
        "/session-index/repair" => ctx.data.repair_session_index().await,
        "/session-index/report" => ctx.data.session_index_repair_report().await,
        "/export-markdown" => {
            let session = session_from_payload(&payload);
            if !local_session_scope(&payload, &session) {
                Err(anyhow::anyhow!("本地导出仅支持本机会话"))
            } else {
                result_value(ctx.data.export_markdown(session).await)
            }
        }
        "/thread-usage-history" | "/thread-usage-live" => {
            let session = session_from_payload(&payload);
            let live = path == "/thread-usage-live";
            if !local_session_scope(&payload, &session) {
                let field = if live { "events" } else { "history" };
                Ok(json!({
                    "status": "failed", "session_id": session.session_id,
                    "message": "本地用量仅支持本机会话", (field): []
                }))
            } else if live {
                ctx.data.thread_usage_live(session).await
            } else {
                ctx.data.thread_usage_history(session).await
            }
        }
        "/usage/archive" => match ctx.settings.get_settings().await {
            Ok(settings) if settings.usage_history_enabled => {
                ctx.data.usage_archive(payload.clone()).await
            }
            _ => Ok(json!({"status":"unavailable","enabled":false})),
        },
        "/usage/history" => match ctx.settings.usage_history_enabled().await {
            Ok(true) => {
                ctx.data.usage_history(payload.clone()).await
            }
            _ => {
                ctx.data.clear_usage_history().await;
                Ok(json!({
                    "status": "unavailable",
                    "enabled": false,
                    "complete": false,
                    "records": [],
                    "message": "本机用量历史未开启或设置不可用",
                }))
            }
        },
        "/usage/executions" => match ctx.settings.usage_history_enabled().await {
            Ok(true) => ctx.data.usage_executions(payload.clone()).await,
            _ => {
                ctx.data.clear_usage_history().await;
                Ok(
                    json!({"status":"unavailable","enabled":false,"complete":false,
                    "message":"本机用量历史未开启或设置不可用"}),
                )
            }
        },
        "/usage/execution-detail" => match ctx.settings.usage_history_enabled().await {
            Ok(true) => {
                if !ctx.settings.extension_route_declared(path) {
                    return json!({"status":"unavailable","reason":"extension-route-not-declared"});
                }
                ctx.data.usage_execution_detail(payload.clone()).await
            }
            Ok(false) => {
                ctx.data.clear_usage_history().await;
                Ok(json!({
                    "status":"unavailable","enabled":false,"permission":"history",
                    "message":"请在「设置 → 拓展权限」开启「本机用量历史」",
                }))
            }
            Err(error) => {
                ctx.data.clear_usage_history().await;
                Ok(json!({"status":"unavailable","message":error.to_string()}))
            }
        },
        // 大肥鱼（Agent 桌宠拓展）的数据路由：拓展白名单里开放，但只有启用中的拓展在清单里声明了它才干活。
        // 本机用量统计与余额查询都在 Codex++ 里做，供应商的 Key 不交给页面。
        "/whale/media" if ctx.settings.extension_route_declared(path) => Ok(crate::assets::whale_media()),
        "/whale/media" => Ok(json!({"status":"disabled"})),
        "/whale/history" => match ctx.settings.get_settings().await {
            Ok(_)
                if ctx.settings.extension_route_declared(path)
                    && crate::whale_full::history_enabled(&ctx.settings.whale_ledger_path()) =>
            {
                ctx.data.whale_history(payload.clone()).await
            }
            Ok(_) => Ok(json!({"status":"disabled"})),
            Err(_) => Ok(json!({"status":"unavailable","message":"无法读取挂件设置"})),
        },
        "/whale/full" if !ctx.settings.extension_route_declared(path) => {
            Ok(json!({"status":403,"body":{"ok":false,"error":"Codex 用量挂件已关闭"}}))
        }
        "/whale/full" => match ctx.settings.get_settings().await {
            Ok(settings) => {
                let settings = whale_settings(settings, &payload);
                let path = ctx.settings.whale_ledger_path();
                let requested_path = payload
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let history = if crate::whale::enabled(&settings)
                    && crate::whale_full::history_enabled(&path)
                    && matches!(
                        requested_path,
                        "/dsh-whale/usage-records.json" | "/dsh-whale/api-models.json"
                    ) {
                    ctx.data
                        .whale_history(crate::whale_full::history_query(&path))
                        .await
                        .unwrap_or_else(|_| json!({"status":"unavailable"}))
                } else {
                    Value::Null
                };
                Ok(crate::whale_full::handle(&settings, path, payload.clone(), history).await)
            }
            Err(_) => Ok(json!({"status":503,"body":{"ok":false,"error":"无法读取挂件设置"}})),
        },
        "/whale/balance" => match ctx.settings.get_settings().await {
            Ok(settings) if ctx.settings.extension_route_declared(path) => {
                let settings = whale_settings(settings, &payload);
                Ok(crate::whale::balance(&settings, ctx.settings.whale_ledger_path()).await)
            }
            Ok(_) => Ok(json!({"status":"disabled","provider":{"id":"","name":"","accountId":""},"balances":[],"updatedAt":0,"stale":false})),
            Err(_) => Ok(crate::whale::unavailable("无法读取挂件设置")),
        },
        "/whale/session" => match ctx.settings.get_settings().await {
            Ok(_)
                if ctx.settings.extension_route_declared(path)
                    && crate::whale_full::history_enabled(&ctx.settings.whale_ledger_path()) =>
            {
                let session = session_from_payload(&payload);
                if local_session_scope(&payload, &session) {
                    ctx.data.whale_session(session).await
                } else {
                    Ok(json!({
                        "status":"unavailable", "complete":false, "sessionId":session.session_id,
                        "message":"本地用量仅支持本机会话", "total":null, "today":null,
                        "lastTurn":null, "model":null, "rateLimits":[]
                    }))
                }
            }
            Ok(_) => Ok(json!({"status": "disabled"})),
            Err(_) => Ok(json!({"status": "unavailable", "message": "无法读取挂件设置"})),
        },
        // Agent 桌宠拓展的数据路由（图库、图片、音效、导入自定义音效）：参数来自拓展配置，按原来的设置规则校验；
        // 下载走 Codex++ 的地址校验（只 https、拦截本机地址）与缓存。只有启用中的拓展声明了它才干活。
        "/agent-pet/catalog" | "/agent-pet/image" | "/agent-pet/sound" | "/agent-pet/import-sound" => {
            if ctx.settings.extension_route_declared(path) {
                Ok(crate::agent_pet::route(path, &payload, &ctx.settings.agent_pet_cache_dir(), &ctx.settings.agent_pet_custom_dir())
                    .await
                    .unwrap_or_else(|| json!({"status": "failed", "message": "未知的桌宠路由"})))
            } else {
                Ok(json!({"status": "disabled"}))
            }
        }
        // 背景图拓展的读图路由：只读这个拓展配置里的那张本机图片（页面拿不到本机文件）。
        // 只有启用中的拓展在清单里声明了它才干活。
        "/image-overlay/image" => {
            if ctx.settings.extension_route_declared(path) {
                tokio::task::spawn_blocking(|| {
                    crate::bundled_extensions::image_overlay_image(&crate::user_scripts::default_user_script_manager())
                })
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))
            } else {
                Ok(json!({"status": "disabled", "dataUrl": ""}))
            }
        }
        "/archived-thread" => {
            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            archived_thread_value(ctx.data.find_archived_thread_by_title(title).await)
        }
        "/remote-control-session/recover" => {
            let thread_id = payload
                .get("thread_id")
                .or_else(|| payload.get("threadId"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            ctx.data.recover_remote_control_session(thread_id).await
        }
        "/thread-provider/prepare" => {
            if payload.get("host_id").and_then(Value::as_str) != Some("local")
                || !payload.get("hostId").is_none_or(|host| host.as_str() == Some("local"))
            {
                Err(anyhow::anyhow!("Thread provider preparation is local-only"))
            } else {
                ctx.data.prepare_thread_provider(payload.clone()).await
            }
        }
        "/thread-resume-model-metadata" => {
            let request = payload.clone();
            tokio::task::spawn_blocking(move || {
                anyhow::ensure!(
                    request.get("host_id").and_then(Value::as_str) == Some("local")
                        && request.get("hostId").is_none_or(|host| host.as_str() == Some("local")),
                    "Thread model metadata is local-only"
                );
                let thread_id = request.get("thread_id").and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("Thread ID is required"))?;
                let snapshot = crate::codex_sqlite::thread_resume_model_metadata(
                    &crate::codex_home::default_codex_home_dir(), thread_id,
                )?.ok_or_else(|| anyhow::anyhow!("Saved thread model settings were not found"))?;
                let mut value = serde_json::to_value(snapshot)?;
                value["status"] = json!("ok");
                Ok(value)
            }).await.unwrap_or_else(|error| Err(anyhow::anyhow!(error.to_string())))
        }
        "/side-chat/source" | "/side-chat/save" => {
            let request = payload.clone();
            let operation = if path == "/side-chat/source" {
                crate::side_chat::source_snapshot
            } else {
                crate::side_chat::save
            };
            tokio::task::spawn_blocking(move || {
                operation(&crate::codex_home::default_codex_home_dir(), &request)
            })
            .await
            .unwrap_or_else(|error| Err(anyhow::anyhow!(error.to_string())))
        }
        "/request-log/recent" => {
            // 只读：最近已完成的模型请求（与托盘「实时请求」同一份 request-log.jsonl），
            // 开放给拓展做请求提示这类功能。进行中的请求只在代理进程内存里，这里不返回，
            // 需要的话走 /proxy-status。
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(20)
                .clamp(1, 100) as usize;
            tokio::task::spawn_blocking(move || {
                crate::request_log::read_recent_request_logs_at(
                    &crate::request_log::request_log_path(),
                    limit,
                )
            })
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))
            .and_then(|result| result.map_err(|error| anyhow::anyhow!(error.to_string())))
            .map(|entries| json!({ "status": "ok", "entries": entries }))
        }
        "/proxy-status" => {
            // 代理进程的实时请求状态只存在管理器内存里；同进程常驻 helper 直接读取快照，
            // 独立桥接进程则复用共享本地 HTTP 客户端访问 helper。
            let Some(helper_port) = ctx.helper_port else {
                return json!({ "status": "failed", "message": "当前桥接未配置 helper 端口" });
            };
            fetch_proxy_status(helper_port, crate::resident_helper::resident_helper_port()).await
        }
        _ if host_route(path).is_some() => match host_route(path) {
            Some(handler) => handler(payload.clone()).await,
            None => Err(anyhow::anyhow!("宿主路由 {path} 已撤销")),
        },
        _ => {
            let _ = crate::diagnostic_log::append_diagnostic_log(
                "bridge.unknown_path",
                json!({
                    "path": path
                }),
            );
            return json!({
                "status": "failed",
                "session_id": "",
                "message": "Unknown bridge path"
            });
        }
    };

    let response = result.unwrap_or_else(|error| {
        if matches!(path, "/dictation/transcribe" | "/dictation/cancel") {
            failed_from_error(&Value::Null, error)
        } else {
            failed_from_error(&payload, error)
        }
    });
    let _ = crate::diagnostic_log::append_diagnostic_log(
        "bridge.response",
        json!({
            "path": path,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "status": response.get("status").and_then(Value::as_str).unwrap_or("")
        }),
    );
    response
}

/// 与 renderer 的公开拓展路由白名单保持一致。这里必须有 Rust 侧复核，不能只信任
/// 注入脚本中的 Set，因为页面脚本可以被同一 renderer 中的其它代码修改。
fn extension_route_is_public(path: &str) -> bool {
    matches!(
        path,
        "/diagnostics/log"
            | "/thread-usage-history"
            | "/usage/history"
            | "/usage/executions"
            | "/usage/execution-detail"
            | "/usage/archive"
            | "/archived-thread"
            | "/export-markdown"
            | "/user-scripts/list"
            | "/cdp/targets"
            | "/cdp/evaluate"
            | "/system/cursor-position"
            | "/request-log/recent"
            | "/proxy-status"
            | "/thread-usage-live"
            | "/backend/status"
            | "/settings/public"
            | "/provider-prices/public"
            | "/model-catalog/public"
            | "/agent-pet/catalog"
            | "/agent-pet/image"
            | "/agent-pet/sound"
            | "/agent-pet/import-sound"
            | "/whale/media"
            | "/whale/full"
            | "/whale/history"
            | "/whale/session"
            | "/image-overlay/image"
    )
}

#[derive(Default)]
pub struct CoreSettingsService {
    store: SettingsStore,
    app_dir: Option<PathBuf>,
}

impl CoreSettingsService {
    fn with_app_dir(app_dir: PathBuf) -> Self {
        Self {
            store: SettingsStore::default(),
            app_dir: Some(app_dir),
        }
    }
}

#[async_trait]
impl BridgeSettingsService for CoreSettingsService {
    async fn get_settings(&self) -> anyhow::Result<BackendSettings> {
        self.store.clone().load_for_proxy().await
    }

    async fn usage_history_enabled(&self) -> anyhow::Result<bool> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.usage_history_enabled()).await?
    }

    async fn set_settings(&self, payload: Value) -> anyhow::Result<BackendSettings> {
        self.store.update(payload)
    }

    async fn codex_app_version(&self) -> anyhow::Result<String> {
        if let Some(app_dir) = self.app_dir.as_deref() {
            return Ok(crate::app_paths::codex_app_version(app_dir).unwrap_or_default());
        }
        let settings = self.store.load().unwrap_or_default();
        let app_dir = crate::app_paths::resolve_codex_app_dir_with_saved(
            None,
            Some(settings.codex_app_path.as_str()),
        );
        Ok(app_dir
            .as_deref()
            .and_then(crate::app_paths::codex_app_version)
            .unwrap_or_default())
    }
}

#[derive(Clone)]
pub struct CoreRuntimeService {
    debug_port: u16,
    status_store: StatusStore,
    user_scripts: Option<UserScriptManager>,
    websocket_url: Option<String>,
    user_script_evaluator: Option<UserScriptEvaluator>,
    devtools_opener: Option<DevtoolsOpener>,
    devtools_target_id: Option<String>,
}

impl CoreRuntimeService {
    pub fn new(debug_port: u16, status_store: StatusStore) -> Self {
        Self {
            debug_port,
            status_store,
            user_scripts: None,
            websocket_url: None,
            user_script_evaluator: None,
            devtools_opener: None,
            devtools_target_id: None,
        }
    }

    pub fn with_user_scripts(mut self, user_scripts: UserScriptManager) -> Self {
        self.user_scripts = Some(user_scripts);
        self
    }

    pub fn with_websocket_url(mut self, websocket_url: impl Into<String>) -> Self {
        self.websocket_url = Some(websocket_url.into());
        self
    }

    pub fn with_user_script_evaluator(mut self, evaluator: UserScriptEvaluator) -> Self {
        self.user_script_evaluator = Some(evaluator);
        self
    }

    pub fn with_devtools_opener(mut self, opener: DevtoolsOpener) -> Self {
        self.devtools_opener = Some(opener);
        self
    }

    pub fn with_devtools_target_id(mut self, target_id: impl Into<String>) -> Self {
        self.devtools_target_id = Some(target_id.into());
        self
    }
}

#[async_trait]
impl BridgeRuntimeService for CoreRuntimeService {
    fn user_script_manager(&self) -> anyhow::Result<&UserScriptManager> {
        self.user_scripts.as_ref().context("当前运行时未连接拓展管理器")
    }

    async fn user_script_inventory(&self) -> anyhow::Result<Value> {
        self.user_script_inventory_with_runtime_status(Value::Null).await
    }

    async fn user_script_inventory_with_runtime_status(&self, payload: Value) -> anyhow::Result<Value> {
        self.user_script_manager()?.inventory_with_runtime_status(payload.get("runtime_status"))
    }

    async fn load_user_scripts(&self) -> anyhow::Result<Value> {
        let user_scripts = self.user_script_manager()?;
        let websocket_url = self.websocket_url.as_deref().context("Codex 页面尚未连接")?;
        if let Some(evaluator) = &self.user_script_evaluator {
            return user_scripts.load_initial_with(|bundle| evaluator(websocket_url, bundle));
        }
        crate::user_scripts::load_scripts_at(websocket_url, user_scripts).await
    }

    async fn script_market_list(&self) -> anyhow::Result<Value> {
        let Some(user_scripts) = &self.user_scripts else {
            anyhow::bail!("用户脚本目录不可用");
        };
        crate::script_market::list_market_scripts(user_scripts).await
    }

    async fn script_market_install(&self, payload: Value) -> anyhow::Result<Value> {
        let Some(user_scripts) = &self.user_scripts else {
            anyhow::bail!("用户脚本目录不可用");
        };
        let id = payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if id.is_empty() {
            anyhow::bail!("脚本 id 不能为空");
        }
        crate::script_market::install_market_script_by_id(user_scripts, id).await
    }

    async fn script_market_package(&self, action: &str, payload: Value) -> anyhow::Result<Value> {
        let Some(user_scripts) = &self.user_scripts else {
            anyhow::bail!("用户脚本目录不可用");
        };
        crate::script_market::market_package_request(user_scripts, action, &payload).await
    }

    async fn reload_user_scripts(&self) -> anyhow::Result<Value> {
        let user_scripts = self.user_script_manager()?;
        let report = crate::extension_hooks::sync_default(user_scripts);
        let websocket_url = self.websocket_url.as_deref().context("Codex 页面尚未连接")?;
        let result = if let Some(evaluator) = &self.user_script_evaluator {
            let bundle = user_scripts.build_reload_bundle()?;
            evaluator(websocket_url, &bundle)?;
            user_scripts.inventory()?
        } else {
            crate::user_scripts::reload_scripts_at(websocket_url, user_scripts).await?
        };
        Ok(script_sync_response(result, &report, "拓展页面已重载"))
    }

    async fn cdp_targets(&self) -> anyhow::Result<Value> {
        crate::cdp::list_extension_cdp_targets(self.debug_port).await
    }

    async fn cdp_evaluate(&self, payload: Value) -> anyhow::Result<Value> {
        evaluate_extension_cdp(self.debug_port, &payload).await
    }

    async fn request_app_server_client_capture(&self) -> anyhow::Result<Value> {
        let websocket_url = self
            .websocket_url
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("Codex 页面尚未连接"))?;
        let started = crate::bridge::request_app_server_client_capture(websocket_url);
        Ok(json!({ "status": "ok", "started": started }))
    }

    async fn set_thread_goal_in_owner(&self, payload: Value) -> anyhow::Result<Value> {
        crate::native_thread_goal::set_in_owner(self.debug_port, payload).await
    }

    async fn open_devtools(&self) -> anyhow::Result<Value> {
        let target_id = self
            .devtools_target_id
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("No DevTools target configured"))?;
        let url = devtools_url(self.debug_port, target_id);
        if let Some(opener) = &self.devtools_opener {
            opener(&url)?;
        }
        Ok(json!({
            "status": "ok",
            "target_id": target_id,
            "url": url
        }))
    }

    async fn open_manager(&self, payload: Value) -> anyhow::Result<Value> {
        let navigation =
            crate::manager_navigation::save_pending_manager_navigation_from_payload(&payload)?;
        let target = crate::install::open_or_activate_manager().map_err(|error| {
            crate::manager_navigation::rollback_pending_manager_navigation_after_launch_failure(
                navigation.as_ref(),
                error,
            )
        })?;
        Ok(json!({
            "status": "ok",
            "path": target,
            "navigation": navigation
        }))
    }

    async fn open_transient_manager(&self, payload: Value) -> anyhow::Result<Value> {
        let navigation =
            crate::manager_navigation::save_pending_manager_navigation_from_payload(&payload)?;
        let target = crate::install::spawn_companion(
            crate::install::MANAGER_BINARY,
            ["--transient"],
        )
        .map_err(|error| {
            crate::manager_navigation::rollback_pending_manager_navigation_after_launch_failure(
                navigation.as_ref(),
                error,
            )
        })?;
        Ok(json!({
            "status": "ok",
            "path": target,
            "navigation": navigation
        }))
    }

    async fn backend_status(&self) -> anyhow::Result<Value> {
        let _ = self.status_store.load_latest();
        let _ = crate::diagnostic_log::append_diagnostic_log(
            "bridge.backend_status_ok",
            json!({
                "debug_port": self.debug_port,
                "version": crate::version::VERSION
            }),
        );
        Ok(json!({"status": "ok", "message": "后端已连接", "version": crate::version::VERSION}))
    }

    async fn codex_model_catalog(&self) -> anyhow::Result<Value> {
        Ok(crate::model_catalog::read_codex_model_catalog().await)
    }

    async fn ads(&self) -> anyhow::Result<Value> {
        crate::ads::fetch_ad_list().await
    }
}

struct UnavailableDataService;

#[async_trait]
impl BridgeDataService for UnavailableDataService {
    async fn delete(&self, session: SessionRef) -> anyhow::Result<DeleteResult> {
        Ok(DeleteResult {
            status: DeleteStatus::Failed,
            session_id: session.session_id,
            message: "Delete service is not wired in core launcher hooks".to_string(),
            undo_token: None,
            backup_path: None,
        })
    }

    async fn undo(&self, undo_token: String) -> anyhow::Result<DeleteResult> {
        Ok(DeleteResult {
            status: DeleteStatus::Failed,
            session_id: String::new(),
            message: "Undo service is not wired in core launcher hooks".to_string(),
            undo_token: Some(undo_token),
            backup_path: None,
        })
    }

    async fn export_markdown(&self, session: SessionRef) -> anyhow::Result<ExportResult> {
        Ok(ExportResult {
            status: ExportStatus::Failed,
            session_id: session.session_id,
            message: "Markdown export service is not wired in core launcher hooks".to_string(),
            filename: None,
            markdown: None,
        })
    }

    async fn thread_usage_history(&self, session: SessionRef) -> anyhow::Result<Value> {
        Ok(json!({
            "status": "failed",
            "session_id": session.session_id,
            "message": "Thread usage history service is not wired in core launcher hooks",
            "history": []
        }))
    }

    async fn find_archived_thread_by_title(
        &self,
        _title: String,
    ) -> anyhow::Result<Option<SessionRef>> {
        Ok(None)
    }
}

fn settings_payload_value(
    mut settings: BackendSettings,
    codex_app_version: String,
    is_multi_instance: bool,
) -> anyhow::Result<Value> {
    let managed_session_connection = managed_session_connection(&settings);
    let active_relay_session_provider = settings.active_relay_session_provider();
    let active_relay_codex_provider = crate::model_catalog::codex_model_provider_for_relay_profile(
        &crate::relay_config::default_codex_home_dir(),
        &settings.active_relay_profile(),
    );
    settings.dictation = crate::dictation::effective_settings(&settings);
    let local_api =
        crate::native_fast::local_api_modes(&crate::codex_home::default_codex_home_dir());
    // 页面心跳比较这两项，发拓展事件 relayProfile/switched、modelCatalog/changed（见 40-backend-settings.js）。
    let active_relay_profile_public = public_active_relay_profile(&settings);
    let catalog_fingerprint = model_catalog_fingerprint(&settings);
    let catalog_source_identity = model_catalog_source_identity(&settings);
    let mut value = serde_json::to_value(settings)?;
    fn remove_named_keys(value: &mut Value) {
        match value {
            Value::Object(object) => {
                object.remove("apiKeys");
                object.remove("inactiveMixedApi");
                for child in object.values_mut() {
                    remove_named_keys(child);
                }
            }
            Value::Array(array) => {
                for child in array {
                    remove_named_keys(child);
                }
            }
            _ => {}
        }
    }
    remove_named_keys(&mut value);
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "weixinDesktopSync".to_string(),
            serde_json::to_value(crate::connect::desktop_sync::pending())?,
        );
        // Key 本身不回给页面，只告诉它「已配置」，设置页据此显示「已配置（留空不改）」。
        let stepwise_key_configured = object
            .remove("codexAppStepwiseApiKey")
            .and_then(|value| value.as_str().map(|value| !value.trim().is_empty()))
            .unwrap_or(false);
        object.insert(
            "codexAppStepwiseApiKeyConfigured".to_string(),
            json!(stepwise_key_configured),
        );
        if let Some(dictation) = object.get_mut("dictation").and_then(Value::as_object_mut) {
            let configured = dictation
                .remove("apiKey")
                .and_then(|value| value.as_str().map(|value| !value.trim().is_empty()))
                .unwrap_or(false);
            dictation.insert("apiKeyConfigured".to_string(), json!(configured));
        }
        if let Some(web_search) = object.get_mut("webSearch").and_then(Value::as_object_mut) {
            for (key, configured_key) in [
                ("exaApiKey", "exaApiKeyConfigured"),
                ("tavilyApiKey", "tavilyApiKeyConfigured"),
            ] {
                let configured = web_search
                    .remove(key)
                    .and_then(|value| value.as_str().map(|value| !value.trim().is_empty()))
                    .unwrap_or(false);
                web_search.insert(configured_key.to_string(), json!(configured));
            }
        }
        object.insert(
            "managedSessionConnection".to_string(),
            managed_session_connection,
        );
        object.insert(
            "activeRelaySessionProvider".to_string(),
            Value::String(active_relay_session_provider.as_str().to_string()),
        );
        object.insert(
            "activeRelayCodexProvider".to_string(),
            Value::String(active_relay_codex_provider),
        );
        object.insert(
            "codexAppVersion".to_string(),
            Value::String(codex_app_version),
        );
        object.insert("activeRelayProfilePublic".to_string(), active_relay_profile_public);
        object.insert("modelCatalogFingerprint".to_string(), Value::String(catalog_fingerprint));
        object.insert("modelCatalogSourceIdentity".to_string(), Value::String(catalog_source_identity));
        object.insert("codexMultiInstance".to_string(), Value::Bool(is_multi_instance));
        object.insert(
            "nativeFastLocalApiConfigured".to_string(),
            Value::Bool(local_api.fast),
        );
        object.insert(
            "nativePredictionsLocalApiConfigured".to_string(),
            Value::Bool(local_api.predictions_provider.is_some()),
        );
        object.insert(
            "nativePredictionsProvider".to_string(),
            json!(local_api.predictions_provider),
        );
    }
    Ok(value)
}

/// 当前供应商里拓展能看的部分（`/settings/public` 与设置载荷的 `activeRelayProfilePublic` 共用）。
/// 只有名称、模式、模型和窗口这类展示用字段：不含地址、Key、config.toml / auth.json 内容。
fn public_active_relay_profile(settings: &BackendSettings) -> Value {
    let profile = settings.active_relay_profile();
    json!({
        "id": profile.id,
        "name": profile.name,
        "relayMode": profile.relay_mode,
        "protocol": profile.protocol,
        "model": crate::relay_config::relay_profile_model(&profile),
        "contextWindow": profile.context_window,
        "autoCompactLimit": profile.auto_compact_limit,
        "aggregate": settings.active_aggregate_relay_profile().is_some(),
    })
}

/// 当前供应商的模型目录指纹：决定 Codex 模型目录的字段（模型列表、每模型窗口 / 压缩 / 元数据、聚合成员、换供应商）
/// 变了它就变。页面比较前后两次的值发 `modelCatalog/changed`；只用来判断「变没变」，不承诺跨版本稳定。
fn model_catalog_fingerprint(settings: &BackendSettings) -> String {
    use std::hash::{Hash, Hasher};
    let profile = settings.active_relay_profile();
    let aggregate = settings.active_aggregate_relay_profile();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let hash_profile = |profile: &crate::settings::RelayProfile,
                        hasher: &mut std::collections::hash_map::DefaultHasher| {
        (
            profile.id.as_str(),
            profile.name.as_str(),
            profile.model.as_str(),
            crate::relay_config::relay_profile_model(profile),
            profile.model_list.as_str(),
            profile.model_windows.as_str(),
            profile.model_auto_compact.as_str(),
            profile.model_metadata.as_str(),
            profile.context_window.as_str(),
            profile.auto_compact_limit.as_str(),
            crate::official_login::is_official_login_profile(profile),
            crate::relay_config::upstream_rejects_tool_search(profile),
        )
            .hash(&mut *hasher);
        profile.strips_responses_image_detail().hash(hasher);
        crate::relay_rotation::member_relay_ready(profile).hash(hasher);
    };
    settings.relay_profiles_enabled.hash(&mut hasher);
    hash_profile(&profile, &mut hasher);
    if profile.id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID
        || std::env::var_os("CODEX_PLUS_MULTI_INSTANCE").as_deref() == Some(std::ffi::OsStr::new("1"))
    {
        crate::model_catalog::gateway_catalog_revision(&crate::codex_home::default_codex_home_dir())
            .hash(&mut hasher);
    }
    aggregate
        .as_ref()
        .and_then(|value| serde_json::to_string(value).ok())
        .hash(&mut hasher);
    if let Some(aggregate) = aggregate {
        for member in &aggregate.members {
            member.relay_id.hash(&mut hasher);
            let member_profile = settings
                .relay_profiles
                .iter()
                .find(|profile| profile.id == member.relay_id);
            member_profile.is_some().hash(&mut hasher);
            if let Some(member_profile) = member_profile {
                hash_profile(member_profile, &mut hasher);
            }
        }
    }
    format!("{:016x}", hasher.finish())
}

/// 只供内部载荷比较连接来源，不向第三方拓展暴露。
pub(crate) fn model_catalog_source_identity(settings: &BackendSettings) -> String {
    use sha2::{Digest, Sha256};

    let profile = settings.active_relay_profile();
    let base_url = crate::relay_config::relay_profile_base_url(&profile);
    let mut hasher = Sha256::new();
    hasher.update(b"codex-plus-model-catalog-source-v1\0");
    for value in [
        profile.id.as_str(),
        base_url.as_str(),
        match profile.protocol {
            crate::settings::RelayProtocol::Responses => "responses",
            crate::settings::RelayProtocol::ChatCompletions => "chatCompletions",
            crate::settings::RelayProtocol::AnthropicMessages => "anthropicMessages",
            crate::settings::RelayProtocol::Gemini => "gemini",
        },
        match profile.relay_mode {
            crate::settings::RelayMode::Official => "official",
            crate::settings::RelayMode::MixedApi => "mixedApi",
            crate::settings::RelayMode::PureApi => "pureApi",
            crate::settings::RelayMode::Aggregate => "aggregate",
        },
    ] {
        hasher.update(value.as_bytes());
        hasher.update([0]);
    }
    format!("{:x}", hasher.finalize())
}

/// `/settings/public`：拓展可读的设置子集。
fn public_settings_value(settings: &BackendSettings, codex_app_version: String) -> Value {
    json!({
        "status": "ok",
        "codexPlusVersion": crate::version::VERSION,
        "codexAppVersion": codex_app_version,
        "enhancementsEnabled": settings.enhancements_enabled,
        "uiLanguage": settings.ui_language,
        "relayProfilesEnabled": settings.relay_profiles_enabled,
        "activeProfile": public_active_relay_profile(settings),
        "modelCatalogFingerprint": model_catalog_fingerprint(settings),
    })
}

/// `/model-catalog/public` 保留的字段。`sources`（带供应商地址）、`path`（本机 config 路径）、`responses_api` 不给拓展。
const PUBLIC_MODEL_CATALOG_KEYS: &[&str] = &[
    "status",
    "message",
    "service_tier",
    "model",
    "model_provider",
    "codex_model_provider",
    "provider_name",
    "default_model",
    "models",
    "modelMetadata",
];

fn public_model_catalog_value(catalog: Value) -> Value {
    let mut public = serde_json::Map::new();
    if let Some(object) = catalog.as_object() {
        for key in PUBLIC_MODEL_CATALOG_KEYS {
            if let Some(value) = object.get(*key) {
                public.insert((*key).to_string(), value.clone());
            }
        }
    }
    Value::Object(public)
}

fn managed_session_connection(settings: &BackendSettings) -> Value {
    // 固定所有自定义会话聚合的本地传输，模型聚合与故障转移共用这一入口。
    // 不要把成员的真实认证信息下发给 renderer。
    let Some(aggregate) = settings.active_aggregate_relay_profile() else {
        return Value::Null;
    };
    if !settings.relay_profiles_enabled
        || aggregate.session_provider != crate::settings::RelaySessionProvider::Custom
        || aggregate.sync_default_member_login
    {
        return Value::Null;
    }
    json!({
        "profileId": settings.active_relay_id,
        "provider": "codex_plus_managed",
        "baseUrl": crate::protocol_proxy::local_responses_proxy_base_url(
            crate::protocol_proxy::protocol_proxy_port()
        ),
    })
}

#[cfg(test)]
mod dictation_privacy_tests {
    use super::*;

    #[test]
    fn managed_session_connection_uses_settings_and_local_proxy_only() {
        use crate::settings::{AggregateRelayProfile, RelayMode, RelayProfile, RelaySessionProvider};
        let mut settings = BackendSettings {
            relay_profiles_enabled: true,
            active_relay_id: "aggregate".to_string(),
            relay_profiles: vec![RelayProfile {
                id: "aggregate".to_string(),
                relay_mode: RelayMode::Aggregate,
                ..RelayProfile::default()
            }],
            aggregate_relay_profiles: vec![AggregateRelayProfile {
                id: "aggregate".to_string(),
                name: String::new(),
                session_provider: RelaySessionProvider::Custom,
                model_aggregation_enabled: true,
                strategy: Default::default(),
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
        let connection = managed_session_connection(&settings);
        assert_eq!(connection["profileId"], "aggregate");
        assert_eq!(connection["provider"], "codex_plus_managed");
        assert_eq!(
            connection["baseUrl"],
            crate::protocol_proxy::local_responses_proxy_base_url(
                crate::protocol_proxy::protocol_proxy_port()
            )
        );
        assert_eq!(connection.as_object().unwrap().len(), 3);
        // 模型聚合开关、故障转移策略及默认选择不改变本地会话连接地址。
        settings.aggregate_relay_profiles[0].model_aggregation_enabled = false;
        settings.aggregate_relay_profiles[0].strategy =
            crate::settings::AggregateRelayStrategy::Failover;
        settings.aggregate_relay_profiles[0].default_relay_id = "new-default".to_string();
        settings.relay_profiles[0].model = "new-model".to_string();
        assert_eq!(managed_session_connection(&settings), connection);
        settings.aggregate_relay_profiles[0].sync_default_member_login = true;
        assert!(managed_session_connection(&settings).is_null());
        settings.aggregate_relay_profiles[0].sync_default_member_login = false;
        settings.aggregate_relay_profiles[0].session_provider = RelaySessionProvider::Openai;
        assert!(managed_session_connection(&settings).is_null());
        settings.aggregate_relay_profiles[0].session_provider = RelaySessionProvider::Custom;
        settings.relay_profiles_enabled = false;
        assert!(managed_session_connection(&settings).is_null());
    }

    #[test]
    fn dictation_settings_bridge_removes_asr_key() {
        let mut settings = BackendSettings::default();
        settings.dictation.api_key = "fake-asr-private-key".to_string();
        let result = settings_payload_value(settings, String::new(), false).unwrap();
        assert!(result["dictation"].get("apiKey").is_none());
        assert_eq!(result["dictation"]["apiKeyConfigured"], true);
        assert!(!result.to_string().contains("fake-asr-private-key"));
    }

    #[test]
    fn stepwise_settings_bridge_reports_key_configured_without_the_key() {
        // Codex 设置页的「下一步建议服务」只拿到「已配置」，Key 本身不回页面。
        let mut settings = BackendSettings::default();
        settings.codex_app_stepwise_api_key = "fake-stepwise-private-key".to_string();
        let result = settings_payload_value(settings, String::new(), false).unwrap();
        assert!(result.get("codexAppStepwiseApiKey").is_none());
        assert_eq!(result["codexAppStepwiseApiKeyConfigured"], true);
        assert!(!result.to_string().contains("fake-stepwise-private-key"));
        let empty = settings_payload_value(BackendSettings::default(), String::new(), false).unwrap();
        assert_eq!(empty["codexAppStepwiseApiKeyConfigured"], false);
    }

    #[test]
    fn web_search_settings_bridge_removes_provider_keys_and_reports_status() {
        const EXA_SENTINEL: &str = "SENTINEL_EXA_KEY_DO_NOT_LEAK";
        const TAVILY_SENTINEL: &str = "SENTINEL_TAVILY_KEY_DO_NOT_LEAK";

        let mut settings = BackendSettings::default();
        settings.web_search.exa_api_key = EXA_SENTINEL.to_string();
        settings.web_search.tavily_api_key = TAVILY_SENTINEL.to_string();
        let result = settings_payload_value(settings, String::new(), false).unwrap();

        assert!(result["webSearch"].get("exaApiKey").is_none());
        assert!(result["webSearch"].get("tavilyApiKey").is_none());
        assert_eq!(result["webSearch"]["exaApiKeyConfigured"], true);
        assert_eq!(result["webSearch"]["tavilyApiKeyConfigured"], true);
        assert!(!result.to_string().contains(EXA_SENTINEL));
        assert!(!result.to_string().contains(TAVILY_SENTINEL));

        let empty = settings_payload_value(BackendSettings::default(), String::new(), false).unwrap();
        assert_eq!(empty["webSearch"]["exaApiKeyConfigured"], false);
        assert_eq!(empty["webSearch"]["tavilyApiKeyConfigured"], false);
    }

    #[test]
    fn global_hotkey_route_rejects_invalid_hotkeys_before_reaching_the_manager() {
        // 热键先在 core 里校验，非法值不会交给管理器去注册。
        let error = global_dictation_hotkey_set_value(&json!({ "enabled": true, "hotkey": "" }))
            .unwrap_err()
            .to_string();
        assert!(error.contains("更新全局听写热键失败"), "{error}");
    }

    #[test]
    fn settings_bridge_never_returns_named_key_lists() {
        let mut settings = BackendSettings::default();
        settings.relay_profiles[0].api_keys = vec![crate::settings::RelayApiKey {
            id: "backup".into(), name: "备用".into(), api_key: "fake-backup-secret".into(),
        }];
        let result = settings_payload_value(settings, String::new(), false).unwrap();
        assert!(result["relayProfiles"][0].get("apiKeys").is_none());
        assert!(!result.to_string().contains("fake-backup-secret"));
    }

    #[test]
    fn settings_bridge_reports_multi_instance_without_enabling_relay_switching() {
        let mut settings = BackendSettings::default();
        settings.relay_profiles_enabled = false;
        for is_multi_instance in [false, true] {
            let result =
                settings_payload_value(settings.clone(), String::new(), is_multi_instance).unwrap();
            assert_eq!(result["codexMultiInstance"], is_multi_instance);
            assert_eq!(result["relayProfilesEnabled"], false);
            assert!(result["managedSessionConnection"].is_null());
        }
    }

    #[test]
    fn gateway_catalog_change_advances_heartbeat_without_a_settings_save() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("model-catalogs/codex-plus-gateway.json");
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        std::fs::write(home.path().join("config.toml"),
            "model_catalog_json = 'model-catalogs/codex-plus-gateway.json'\n").unwrap();
        let mut settings = BackendSettings::default();
        settings.active_relay_id = "previous-direct-provider".into();
        settings.relay_profiles_enabled = false;
        settings.settings_revision = "worker-snapshot".into();
        let status = |is_multi_instance| {
            backend_status_value(Ok(json!({"status":"ok"})), Ok(settings.clone()), home.path(), is_multi_instance).unwrap()
        };
        std::fs::write(&path, r#"{"models":[{"slug":"old"}]}"#).unwrap();
        let before = status(true);
        assert_eq!(status(false)["settingsRevision"], "worker-snapshot");
        let metadata = std::fs::metadata(&path).unwrap();
        let modified = metadata.modified().unwrap();
        assert_eq!(status(true), before);
        std::fs::write(&path, r#"{"models":[{"slug":"new"}]}"#).unwrap();
        std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_modified(modified).unwrap();
        let updated = std::fs::metadata(&path).unwrap();
        assert_eq!(updated.modified().unwrap(), modified);
        assert_eq!(updated.len(), metadata.len());
        assert_ne!(status(true)["settingsRevision"], before["settingsRevision"]);
        assert_eq!(status(false)["settingsRevision"], "worker-snapshot");
    }

    #[test]
    fn dictation_settings_bridge_applies_enhancement_switch_without_mutating_settings() {
        let mut settings = BackendSettings::default();
        settings.enhancements_enabled = false;
        settings.dictation.enabled = true;
        settings.dictation.api_key = "fake-asr-private-key".to_string();
        let result = settings_payload_value(settings.clone(), String::new(), false).unwrap();
        assert_eq!(result["dictation"]["enabled"], false);
        assert_eq!(result["dictation"]["apiKeyConfigured"], true);
        assert!(settings.dictation.enabled);
        assert_eq!(settings.dictation.api_key, "fake-asr-private-key");
    }
}

async fn settings_value(
    ctx: &BridgeContext,
    result: anyhow::Result<BackendSettings>,
) -> anyhow::Result<Value> {
    let settings = result?;
    let codex_app_version = ctx.settings.codex_app_version().await.unwrap_or_default();
    settings_payload_value(
        settings,
        codex_app_version,
        std::env::var_os("CODEX_PLUS_MULTI_INSTANCE").as_deref() == Some(std::ffi::OsStr::new("1")),
    )
}

fn backend_status_value(
    status: anyhow::Result<Value>,
    settings: anyhow::Result<BackendSettings>,
    home: &std::path::Path,
    is_multi_instance: bool,
) -> anyhow::Result<Value> {
    let mut status = status?;
    if let Some(object) = status.as_object_mut() {
        let settings = settings.ok();
        let hide = settings
            .as_ref()
            .map(crate::assets::hide_official_usage_alert_config)
            .unwrap_or(false);
        object.insert("hideOfficialUsageAlert".to_string(), Value::Bool(hide));
        // 设置快照的版本。前端 5 秒一次的心跳靠它判断设置有没有变：没变就不用再拉一次整份
        // /settings/get（166 KB 的 JSON，编解码开销全落在渲染进程主线程上）。
        let revision = settings
            .as_ref()
            .map(|settings| {
                // 多开实例的设置独立保存，但 Agent 发布的网关目录仍可更新。
                if (settings.active_relay_id == crate::gateway::apply::CODEX_GATEWAY_RELAY_ID || is_multi_instance)
                    && let Some(catalog_revision) = crate::model_catalog::gateway_catalog_revision(home)
                {
                    return format!("{}:{catalog_revision:016x}", settings.settings_revision);
                }
                settings.settings_revision.clone()
            })
            .unwrap_or_default();
        object.insert("settingsRevision".to_string(), Value::from(revision));
        match crate::connect::desktop_sync::revision(home) {
            Ok(Some(revision)) => {
                object.insert("weixinDesktopSyncRevision".to_string(), Value::from(revision));
            }
            Ok(None) => {}
            Err(error) => {
                let _ = crate::diagnostic_log::append_diagnostic_log(
                    "weixin.desktop_sync_revision_failed",
                    json!({"error": error.to_string()}),
                );
            }
        }
    }
    Ok(status)
}

fn result_value<T>(result: anyhow::Result<T>) -> anyhow::Result<Value>
where
    T: serde::Serialize,
{
    Ok(serde_json::to_value(result?)?)
}

/// 在后台开始下载本地 SenseVoice 模型，立即返回当前状态（phase 记为 downloading）。
/// 结果（ready / failed 与原因）写进 `local_model_status()`，由页面轮询读取；
/// 已经在下载时后台那次会因为拿不到锁直接返回，不影响正在进行的下载。
fn start_local_dictation_model_download() -> Value {
    tokio::spawn(async {
        let _ = crate::dictation::prepare_local_model().await;
    });
    let mut status = crate::dictation::local_model_status();
    if status["phase"].as_str() != Some("downloading") {
        status["phase"] = json!("downloading");
        status["completedBytes"] = json!(0);
        if let Some(object) = status.as_object_mut() {
            object.remove("message");
        }
    }
    status["status"] = json!("ok");
    status
}

/// Codex 设置页保存全局听写热键：校验后交给管理器保存并重新注册。
fn global_dictation_hotkey_set_value(payload: &Value) -> anyhow::Result<Value> {
    let config = crate::global_dictation::GlobalDictationConfig {
        enabled: payload.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        hotkey: payload
            .get("hotkey")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string(),
    };
    crate::global_dictation::apply_config(&config)
        .map_err(|error| anyhow::anyhow!("更新全局听写热键失败：{error:#}"))?;
    let mut value = serde_json::to_value(&config)?;
    value["status"] = json!("ok");
    value["message"] = json!(if config.enabled { "全局听写热键已开启。" } else { "全局听写热键已关闭。" });
    Ok(value)
}

fn stepwise_settings_value(result: anyhow::Result<BackendSettings>) -> anyhow::Result<Value> {
    let settings = result?;
    Ok(json!({
        "status": "ok",
        "settings": crate::stepwise::public_settings(&settings),
    }))
}

async fn stepwise_generate_value(
    result: anyhow::Result<BackendSettings>,
    payload: Value,
) -> anyhow::Result<Value> {
    let settings = result?;
    let request = payload.get("request").cloned().unwrap_or(payload);
    let request =
        serde_json::from_value::<crate::stepwise::StepwiseRequest>(request).unwrap_or_default();
    crate::stepwise::generate(request, &settings).await
}

async fn stepwise_test_value(
    result: anyhow::Result<BackendSettings>,
    payload: Value,
) -> anyhow::Result<Value> {
    let settings = crate::stepwise::settings_with_payload(result?, &payload);
    crate::stepwise::test_connection(&settings).await
}

/// 轻量只读接口（#3232）：列出当前 `$CODEX_HOME/skills` 与 `~/.agents/skills` 下可用的 Skill 名称与说明，
/// 供 Codex 输入框 `/` 斜杠触发条使用。
fn quick_list_skills_value() -> Value {
    let mut roots = vec![crate::codex_home::default_codex_home_dir().join("skills")];
    if let Some(base) = crate::user_dirs::BaseDirs::new() {
        roots.push(base.home_dir().join(".agents").join("skills"));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut skills = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let id = entry.file_name().to_string_lossy().to_string();
            if id.starts_with('.') || !path.is_dir() || !seen.insert(id.clone()) {
                continue;
            }
            let manifest = path.join("SKILL.md");
            if !manifest.is_file() {
                continue;
            }
            let text = std::fs::read_to_string(&manifest).unwrap_or_default();
            let (name, description) = parse_skill_frontmatter_brief(&text, &id);
            skills.push(json!({
                "id": id,
                "name": name,
                "description": description,
            }));
        }
    }
    skills.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    json!({
        "status": "ok",
        "skills": skills,
    })
}

fn parse_skill_frontmatter_brief(text: &str, fallback_id: &str) -> (String, String) {
    let mut name = fallback_id.to_string();
    let mut description = String::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim) == Some("---") {
        for line in lines {
            let trimmed = line.trim();
            if trimmed == "---" {
                break;
            }
            if let Some(rest) = trimmed.strip_prefix("name:") {
                let v = rest.trim().trim_matches(|c| c == '"' || c == '\'').trim();
                if !v.is_empty() {
                    name = v.to_string();
                }
            } else if let Some(rest) = trimmed.strip_prefix("description:") {
                let v = rest.trim().trim_matches(|c| c == '"' || c == '\'').trim();
                if !v.is_empty() {
                    description = v.to_string();
                }
            }
        }
    }
    (name, description)
}

const MAX_LLM_PROXY_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

async fn read_capped_llm_proxy_body(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<Vec<u8>> {
    if let Some(length) = response.content_length()
        && length > max_bytes as u64
    {
        anyhow::bail!("LLM Bridge 响应体过大");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > max_bytes.saturating_sub(bytes.len()) {
            anyhow::bail!("LLM Bridge 响应体过大");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn llm_proxy_has_env_proxy() -> bool {
    ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
        .into_iter()
        .any(|name| {
            std::env::var(name)
                .ok()
                .is_some_and(|value| !value.trim().is_empty())
        })
}

async fn llm_proxy_value(payload: Value) -> anyhow::Result<Value> {
    let url = validate_llm_proxy_url(
        payload
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )?;
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("POST");
    if !method.eq_ignore_ascii_case("POST") {
        anyhow::bail!("LLM Bridge 仅支持 POST 请求");
    }

    let timeout_ms = payload
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(60_000)
        .clamp(1_000, 60_000);
    let body = payload
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if body.len() > 1_048_576 {
        anyhow::bail!("LLM Bridge 请求体过大");
    }

    let mut client_builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(timeout_ms))
        .redirect(reqwest::redirect::Policy::none());
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("Base URL 缺少主机名"))?;
    let trimmed_host = host.trim_start_matches('[').trim_end_matches(']');
    if std::net::IpAddr::from_str(trimmed_host).is_err() {
        let port = url.port_or_known_default().unwrap_or(443);
        let has_proxy_env = llm_proxy_has_env_proxy();
        match tokio::net::lookup_host((trimmed_host, port)).await {
            Ok(addrs) => {
                let resolved: Vec<std::net::SocketAddr> = addrs.collect();
                if resolved
                    .iter()
                    .any(|addr| is_blocked_llm_proxy_ip(addr.ip()))
                {
                    anyhow::bail!("Base URL 不得指向本机或私有网络");
                }
                if resolved.is_empty() && !has_proxy_env {
                    anyhow::bail!("Base URL 域名解析为空");
                }
                if !resolved.is_empty() && !has_proxy_env {
                    client_builder = client_builder.resolve_to_addrs(trimmed_host, &resolved);
                }
            }
            Err(err) => {
                if !has_proxy_env {
                    anyhow::bail!("Base URL 域名解析失败：{err}");
                }
            }
        }
    }

    let client = client_builder.build()?;
    let response = client
        .post(url)
        .headers(llm_proxy_headers(&payload)?)
        .body(body)
        .send()
        .await?;
    let http_status = response.status().as_u16();
    let ok = response.status().is_success();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let bytes = read_capped_llm_proxy_body(response, MAX_LLM_PROXY_RESPONSE_BYTES).await?;
    let body_text = String::from_utf8_lossy(&bytes).to_string();
    let body_json = if content_type
        .split(';')
        .next()
        .map(str::trim)
        .is_some_and(|value| value.eq_ignore_ascii_case("application/json"))
    {
        serde_json::from_slice::<Value>(&bytes).ok()
    } else {
        None
    };

    Ok(json!({
        "status": "ok",
        "http_status": http_status,
        "ok": ok,
        "body_text": body_text,
        "body_json": body_json,
    }))
}

fn validate_llm_proxy_url(raw: &str) -> anyhow::Result<reqwest::Url> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| anyhow::anyhow!("Base URL 格式无效"))?;
    if url.scheme() != "https" {
        anyhow::bail!("Base URL 必须使用 HTTPS");
    }
    if !url.username().is_empty() || url.password().is_some() {
        anyhow::bail!("Base URL 不得包含用户名或密码");
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("Base URL 缺少主机名"))?;
    if is_blocked_llm_proxy_host(host) {
        anyhow::bail!("Base URL 不得指向本机或私有网络");
    }
    Ok(url)
}

fn is_blocked_llm_proxy_ip(ip: std::net::IpAddr) -> bool {
    match ip.to_canonical() {
        std::net::IpAddr::V4(ip) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_unspecified()
                || ip.octets()[0] == 0
                || (ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]))
        }
        std::net::IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || (ip.segments()[0] & 0xfe00) == 0xfc00
                || (ip.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn is_blocked_llm_proxy_host(host: &str) -> bool {
    let host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return true;
    }
    if let Ok(ip) = std::net::IpAddr::from_str(&host) {
        return is_blocked_llm_proxy_ip(ip);
    }
    false
}

fn llm_proxy_headers(payload: &Value) -> anyhow::Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let Some(raw_headers) = payload.get("headers").and_then(Value::as_object) else {
        return Ok(headers);
    };
    for (name, value) in raw_headers {
        if !is_allowed_llm_proxy_header(name) {
            continue;
        }
        let Some(value) = value.as_str() else {
            continue;
        };
        let header_name = HeaderName::from_bytes(name.as_bytes())?;
        let header_value = HeaderValue::from_str(value)?;
        headers.insert(header_name, header_value);
    }
    Ok(headers)
}

fn is_allowed_llm_proxy_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "accept"
            | "api-key"
            | "anthropic-beta"
            | "anthropic-version"
            | "authorization"
            | "content-type"
            | "openai-organization"
            | "openai-project"
            | "x-api-key"
    )
}

fn diagnostic_log_value(payload: Value) -> anyhow::Result<Value> {
    let event = payload
        .get("event")
        .and_then(Value::as_str)
        .map(sanitize_diagnostic_event)
        .unwrap_or_else(|| "event".to_string());
    crate::diagnostic_log::append_diagnostic_log(&format!("renderer.{event}"), payload)?;
    Ok(json!({
        "status": "ok",
        "message": "日志已记录"
    }))
}

fn sanitize_diagnostic_event(event: &str) -> String {
    let sanitized = event
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    if sanitized.is_empty() {
        "event".to_string()
    } else {
        sanitized
    }
}

fn archived_thread_value(result: anyhow::Result<Option<SessionRef>>) -> anyhow::Result<Value> {
    Ok(match result? {
        Some(session) => json!({"session_id": session.session_id, "title": session.title}),
        None => json!({"session_id": "", "title": ""}),
    })
}

fn failed_from_error(payload: &Value, error: anyhow::Error) -> Value {
    json!({
        "status": "failed",
        "session_id": payload
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        "message": error.to_string()
    })
}

fn thread_goal_result_value(result: anyhow::Result<Value>) -> Value {
    match result {
        Ok(value) if value.get("status").and_then(Value::as_str) == Some("ok") => value,
        Ok(_) => crate::native_thread_goal::GoalForwardError::ForwardFailed.response(),
        Err(error) => crate::native_thread_goal::failed_response(&error),
    }
}

// 旧调用方不传主机。显式归属不明或远端的请求不能按同名 ID 查本机库。
fn local_session_scope(payload: &Value, session: &SessionRef) -> bool {
    session.host_id.as_deref() == Some("local")
        || (payload.get("host_id").is_none() && payload.get("hostId").is_none())
}

fn session_from_payload(payload: &Value) -> SessionRef {
    let parse_host = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(ToString::to_string)
    };
    // 双名称不一致同样属于未知来源，不能通过优先读取某个字段放宽归属。
    let host_id = match (payload.get("host_id"), payload.get("hostId")) {
        (Some(left), Some(right)) => {
            let left = parse_host(left);
            let right = parse_host(right);
            if left == right { left } else { None }
        }
        (Some(value), None) | (None, Some(value)) => parse_host(value),
        _ => None,
    };
    SessionRef {
        session_id: payload
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        title: payload
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        host_id,
    }
}

pub fn devtools_url(debug_port: u16, target_id: &str) -> String {
    format!(
        "http://127.0.0.1:{debug_port}/devtools/inspector.html?ws=127.0.0.1:{debug_port}/devtools/page/{target_id}"
    )
}

#[test]
fn unreadable_config_preserves_package_until_removal_can_clear_owned_hooks() {
    use std::fs;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let config = root.join("user_scripts.json");
    let manager = UserScriptManager::new(root.join("builtin"), root.join("user"), config.clone());
    let package = root.join("user/demo");
    fs::create_dir_all(package.join("hooks")).unwrap();
    fs::write(package.join("hooks/run.mjs"), "export default () => null").unwrap();
    fs::write(package.join("codexpp.json"), json!({
        "id":"demo", "name":"demo", "hooks":{"Stop":[{"script":"hooks/run.mjs"}]}
    }).to_string()).unwrap();
    let sync = |m: &UserScriptManager| {
        crate::extension_hooks::sync_codex_config(root, &root.join("manager"), m).unwrap()
    };
    let text = || fs::read_to_string(root.join("config.toml")).unwrap();
    sync(&manager);
    assert!(text().contains(crate::extension_hooks::HOOK_FLAG));
    fs::create_dir(&config).unwrap(); // 目录不能作为配置文件读写。
    let result = manager.delete_user_script_with_trash("user:demo", &root.join("trash"));
    assert!(package.join("codexpp.json").is_file());
    assert!(!root.join("trash/demo").exists());
    fs::remove_dir(&config).unwrap();
    let err = finish_script_change(&manager, result, sync).unwrap_err();
    assert!(err.to_string().contains("读取拓展配置"), "{err}");
    assert!(text().contains(crate::extension_hooks::HOOK_FLAG));

    let result = manager.delete_user_script_with_trash("user:demo", &root.join("trash"));
    finish_script_change(&manager, result, sync).unwrap();
    assert!(!package.exists());
    assert!(root.join("trash/demo/codexpp.json").is_file());
    assert!(!text().contains(crate::extension_hooks::HOOK_FLAG));
}

#[cfg(test)]
mod thread_provider_prepare_route_tests {
    use super::*;

    fn context() -> BridgeContext {
        BridgeContext::core(Arc::new(CoreRuntimeService::new(
            0,
            StatusStore::new(PathBuf::from("unused-thread-provider-status.json")),
        )))
    }

    #[tokio::test]
    async fn thread_provider_prepare_route_defaults_to_explicit_unavailable() {
        let response = handle_bridge_request(context(), "/thread-provider/prepare", json!({
            "host_id": "local", "thread_id": "thread-1",
            "source_provider": "openai", "target_provider": "custom",
        })).await;
        assert_eq!(response["status"], "unavailable");
        assert_eq!(response["changed"], false);
    }

    #[tokio::test]
    async fn thread_provider_prepare_route_rejects_unknown_or_conflicting_hosts() {
        for payload in [
            json!({}),
            json!({"host_id": "ssh"}),
            json!({"host_id": "local", "hostId": "ssh"}),
        ] {
            let response = handle_bridge_request(context(), "/thread-provider/prepare", payload).await;
            assert_eq!(response["status"], "failed");
            assert!(response["message"].as_str().unwrap().contains("local-only"));
        }
    }
}

#[cfg(test)]
mod thread_goal_route_tests {
    use super::*;
    use crate::native_thread_goal::GoalForwardError;

    #[test]
    fn goal_route_keeps_only_known_structured_error_codes() {
        for (error, expected_code) in [
            (GoalForwardError::OwnerChanged, "goal-owner-changed"),
            (GoalForwardError::RequestLimit, "goal-request-limit"),
            (GoalForwardError::RequestIdConflict, "goal-request-id-conflict"),
            (GoalForwardError::NativeGetterAmbiguous, "goal-native-getter-ambiguous"),
        ] {
            let response = thread_goal_result_value(Err(error.into()));
            assert_eq!(response, json!({
                "status": "failed", "code": expected_code,
                "message": "会话所在窗口暂不可用，请稍后重试设置目标"
            }));
        }
        let response = thread_goal_result_value(Err(anyhow::anyhow!(
            "Runtime.evaluate: secret-token at app://-/private.js"
        )));
        assert_eq!(response["code"], "goal-forward-failed");
        assert!(!response.to_string().contains("secret"));
        assert!(!response.to_string().contains("app://"));
    }
}

#[cfg(test)]
mod dictation_bridge_route_tests {
    use super::*;

    struct IsolatedSettings(BackendSettings);

    #[async_trait]
    impl BridgeSettingsService for IsolatedSettings {
        async fn get_settings(&self) -> anyhow::Result<BackendSettings> {
            Ok(self.0.clone())
        }
        async fn set_settings(&self, _payload: Value) -> anyhow::Result<BackendSettings> {
            anyhow::bail!("test settings are read-only")
        }
    }

    fn context() -> BridgeContext {
        BridgeContext::new(
            Arc::new(IsolatedSettings(BackendSettings::default())),
            Arc::new(CoreRuntimeService::new(
                0,
                StatusStore::new(PathBuf::from("unused-test-status.json")),
            )),
            Arc::new(UnavailableDataService),
        )
    }

    #[tokio::test]
    async fn dictation_bridge_routes_return_sanitized_failure_without_payload_echo() {
        for route in ["/dictation/transcribe", "/dictation/cancel"] {
            let result = handle_bridge_request(
                context(),
                route,
                json!({
                    "helperToken": "fake-secret-token",
                    "audioBase64": "fake-secret-audio",
                    "session_id": "fake-secret-session"
                }),
            )
            .await;
            assert_eq!(result["status"], "failed");
            assert_eq!(result["session_id"], "");
            assert!(!result.to_string().contains("fake-secret"));
            assert!(result["message"].as_str().unwrap().contains("未授权"));
        }
    }

    #[tokio::test]
    async fn switching_services_discards_old_credentials_and_rejects_in_flight_audio() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

        let dir = tempfile::tempdir().unwrap();
        let store = SettingsStore::new(dir.path().join("settings.json"));
        let first = MockServer::start().await;
        let next = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "text": "local" })))
            .mount(&next)
            .await;
        store
            .update(json!({
                "enhancementsEnabled": true,
                "dictation": { "enabled": true, "baseUrl": first.uri(), "apiKey": "fixture-voice" },
                "codexAppStepwiseEnabled": true,
                "codexAppStepwiseBaseUrl": first.uri(),
                "codexAppStepwiseModel": "fixture",
                "codexAppStepwiseApiKey": "fixture-suggestions"
            }))
            .unwrap();
        let ctx = BridgeContext::with_test_settings(store, dir.path().to_owned());
        let before = handle_bridge_request(ctx.clone(), "/dictation/status", json!({})).await;
        assert!(before["serviceRevision"].is_string());
        let settings = handle_bridge_request(
            ctx.clone(),
            "/settings/set",
            json!({ "dictation": { "provider": "api", "baseUrl": next.uri() } }),
        )
        .await;
        assert_eq!(settings["dictation"]["apiKeyConfigured"], false);
        let settings = handle_bridge_request(
            ctx.clone(),
            "/settings/set",
            json!({ "codexAppStepwiseBaseUrl": next.uri() }),
        )
        .await;
        assert_eq!(settings["codexAppStepwiseApiKeyConfigured"], false);
        assert_eq!(settings["codexAppStepwiseApiKeyEnv"], "");

        let payload = |status: &Value| {
            json!({
                "helperToken": status["helperToken"], "serviceRevision": status["serviceRevision"],
                "requestId": uuid::Uuid::new_v4().to_string(), "audioBase64": "AA==",
                "mimeType": "audio/webm"
            })
        };
        let stale =
            handle_bridge_request(ctx.clone(), "/dictation/transcribe", payload(&before)).await;
        assert_eq!(stale["status"], "failed");
        assert!(stale["message"].as_str().unwrap().contains("重录"));
        let test = handle_bridge_request(ctx.clone(), "/stepwise/test", json!({})).await;
        assert_eq!(test["status"], "failed");
        assert!(next.received_requests().await.unwrap().is_empty());
        let after = handle_bridge_request(ctx.clone(), "/dictation/status", json!({})).await;
        assert_ne!(before["serviceRevision"], after["serviceRevision"]);
        let result = handle_bridge_request(ctx, "/dictation/transcribe", payload(&after)).await;
        assert_eq!(result["text"], "local");
        let calls = next.received_requests().await.unwrap();
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].headers.contains_key("authorization"));
    }
}

#[cfg(test)]
mod dictation_disabled_route_tests {
    use super::*;
    struct DisabledSettings;
    #[async_trait]
    impl BridgeSettingsService for DisabledSettings {
        async fn get_settings(&self) -> anyhow::Result<BackendSettings> {
            Ok(BackendSettings {
                enhancements_enabled: false,
                dictation: crate::settings::DictationSettings {
                    enabled: true,
                    api_key: "fake-asr-key".into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
        async fn set_settings(&self, _payload: Value) -> anyhow::Result<BackendSettings> {
            anyhow::bail!("read-only test")
        }
    }
    #[tokio::test]
    async fn dictation_bridge_disables_status_and_transcribe_when_enhancements_are_off() {
        let ctx = BridgeContext::new(
            Arc::new(DisabledSettings),
            Arc::new(CoreRuntimeService::new(
                0,
                StatusStore::new(PathBuf::from("unused-test-status.json")),
            )),
            Arc::new(UnavailableDataService),
        );
        let status = handle_bridge_request(ctx.clone(), "/dictation/status", json!({})).await;
        assert_eq!(status["enabled"], false);
        assert!(status.get("helperToken").is_none());
        assert!(status.get("serviceRevision").is_none());
        let response = handle_bridge_request(ctx, "/dictation/transcribe", json!({
            "requestId": uuid::Uuid::new_v4().to_string(), "helperToken": crate::dictation::helper_token(), "audioBase64": "AA==", "mimeType": "audio/wav"
        })).await;
        assert_eq!(response["status"], "failed");
        assert!(response["message"].as_str().unwrap().contains("未启用"));
    }

    #[tokio::test]
    async fn proxy_status_uses_in_process_snapshot_when_port_matches_resident_helper() {
        // 端口 1 不会有本地 HTTP 服务；与 resident_port 一致时直接读取进程内快照并返回 ok。
        let snapshot = fetch_proxy_status(1, Some(1)).await.unwrap();
        assert_eq!(snapshot["status"], "ok");
        assert!(snapshot["requests"].is_array());
    }
}

#[cfg(test)]
mod chatgpt_compat_visibility_route_tests {
    use super::*;

    struct CompatSettings {
        settings: BackendSettings,
        active: bool,
        store_path: PathBuf,
    }

    #[async_trait]
    impl BridgeSettingsService for CompatSettings {
        async fn get_settings(&self) -> anyhow::Result<BackendSettings> {
            Ok(self.settings.clone())
        }
        async fn set_settings(&self, _payload: Value) -> anyhow::Result<BackendSettings> {
            anyhow::bail!("read-only test")
        }
        fn chatgpt_compat_active(&self) -> bool {
            self.active
        }
        fn chatgpt_account_settings_store(
            &self,
        ) -> crate::chatgpt_compat::account_settings::AccountSettingsStore {
            crate::chatgpt_compat::account_settings::AccountSettingsStore::at(&self.store_path)
        }
    }

    fn make_ctx(enabled: bool, active: bool, store_path: PathBuf) -> BridgeContext {
        BridgeContext::new(
            Arc::new(CompatSettings {
                settings: BackendSettings {
                    chatgpt_compat_enabled: enabled,
                    ..Default::default()
                },
                active,
                store_path,
            }),
            Arc::new(CoreRuntimeService::new(
                0,
                StatusStore::new(PathBuf::from("unused-test-status.json")),
            )),
            Arc::new(UnavailableDataService),
        )
    }

    #[tokio::test]
    async fn virtual_account_reasoning_effort_visibility_routes_read_patch_and_reset() {
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("account-settings.json");
        let ctx = make_ctx(true, true, store_path.clone());

        let initial = handle_bridge_request(
            ctx.clone(),
            "/chatgpt-compat/reasoning-effort-visibility/get",
            json!({}),
        )
        .await;
        assert_eq!(initial["status"], "ok");
        assert_eq!(initial["active"], true);
        let initial_enabled = initial["visibility"]["enabled"].as_array().unwrap();
        assert!(!initial_enabled.iter().any(|v| v == "persistent"));

        let patched = handle_bridge_request(
            ctx.clone(),
            "/chatgpt-compat/reasoning-effort-visibility/set",
            json!({ "patch": { "persistent": true } }),
        )
        .await;
        assert_eq!(patched["status"], "ok");
        assert_eq!(patched["visibility"]["source"], "user");
        assert!(patched["visibility"]["enabled"].as_array().unwrap().iter().any(|v| v == "persistent"));

        // 同步验证 GET /backend-api/settings/user 回放读到同一份持久化结果。
        let store = crate::chatgpt_compat::account_settings::AccountSettingsStore::at(&store_path);
        let settings_user: Value = serde_json::from_str(
            &crate::chatgpt_compat::account_settings::with_saved_settings(
                crate::chatgpt_compat::settings_user_baseline_body(),
                &store,
            ),
        )
        .unwrap();
        assert!(settings_user["settings"]["model_picker_reasoning_effort_visibility"]["enabled"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "persistent"));

        let reset = handle_bridge_request(
            ctx,
            "/chatgpt-compat/reasoning-effort-visibility/set",
            json!({ "reset": true }),
        )
        .await;
        assert_eq!(reset["status"], "ok");
        assert_eq!(reset["visibility"]["source"], "default");
        assert!(!reset["visibility"]["enabled"].as_array().unwrap().iter().any(|v| v == "persistent"));
    }

    #[tokio::test]
    async fn virtual_account_visibility_set_rejects_when_compat_inactive() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_ctx(false, false, dir.path().join("account-settings.json"));
        let res = handle_bridge_request(
            ctx,
            "/chatgpt-compat/reasoning-effort-visibility/set",
            json!({ "patch": { "persistent": true } }),
        )
        .await;
        assert_eq!(res["status"], "failed");
        assert!(res["message"].as_str().unwrap().contains("解锁更多入口"));
        assert!(!res["message"].as_str().unwrap().contains("虚拟账号"));
    }
}

#[cfg(test)]
mod llm_proxy_hardening_tests {
    use super::*;

    #[test]
    fn llm_proxy_blocks_ipv4_mapped_cgnat_private_link_local_and_ula() {
        for blocked in [
            "https://[::ffff:127.0.0.1]/v1/chat/completions",
            "https://[::ffff:169.254.169.254]/latest/meta-data",
            "https://[::ffff:10.0.0.1]/v1",
            "https://[::ffff:100.64.0.1]/v1",
            "https://100.64.0.1/v1",
            "https://169.254.169.254/v1",
            "https://[fe80::1]/v1",
            "https://[fc00::1]/v1",
            "https://localhost./v1",
            "https://metadata.google.internal/v1",
        ] {
            assert!(
                validate_llm_proxy_url(blocked).is_err(),
                "expected blocked URL: {blocked}"
            );
        }
        assert!(validate_llm_proxy_url("https://api.openai.com/v1/chat/completions").is_ok());
    }

    #[tokio::test]
    async fn llm_proxy_streaming_body_read_enforces_byte_cap_on_chunked_responses() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 512];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /ok ") {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\ntest\r\n0\r\n\r\n",
                        )
                        .await
                        .unwrap();
                } else {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\n0123456789abcdef\r\n0\r\n\r\n",
                        )
                        .await
                        .unwrap();
                }
            }
        });
        let client = reqwest::Client::new();
        let ok_resp = client.get(format!("http://{addr}/ok")).send().await.unwrap();
        assert_eq!(read_capped_llm_proxy_body(ok_resp, 8).await.unwrap(), b"test");

        let big_resp = client.get(format!("http://{addr}/big")).send().await.unwrap();
        let err = read_capped_llm_proxy_body(big_resp, 8).await.unwrap_err();
        assert!(err.to_string().contains("响应体过大"), "{err}");

        server.await.unwrap();
    }
}
